//! Claude Pro/Max OAuth: PKCE login against `claude.ai`, a localhost callback
//! on port 53692 (with a paste fallback), and token refresh.
//!
//! Ported from badlogic/pi-mono `packages/ai/src/auth/oauth/anthropic.ts`
//! (MIT, Copyright (c) 2026 Earendil Inc.). Tokens live in `~/.prometheus/auth.json`
//! under the `claude-oauth` provider, which `AuthStore` already writes atomically
//! and `0600`.
//!
//! Note: `CLIENT_ID` is Claude Code's own OAuth client. Anthropic's terms
//! restrict consumer-plan tokens to Claude Code and Claude.ai, and Anthropic
//! blocks harnesses that use this client. Use at your own risk.

use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

use crate::auth::{AuthStore, now_unix};

pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
pub const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const CALLBACK_PORT: u16 = 53692;
pub const REDIRECT_URI: &str = "http://localhost:53692/callback";
pub const SCOPES: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code \
user:mcp_servers user:file_upload";

/// Provider key in `auth.json`.
const STORE_KEY: &str = "claude-oauth";
/// Refresh this long before the token actually expires.
const EXPIRY_SLACK_SECS: i64 = 5 * 60;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaudeCredential {
    pub access: String,
    pub refresh: String,
    /// Unix seconds, already minus [`EXPIRY_SLACK_SECS`].
    pub expires: i64,
}

/// The stored credential, if the user has signed in.
pub fn load() -> Option<ClaudeCredential> {
    let file = AuthStore::open_default().ok()?.load().ok()?;
    let extra = Value::Object(file.providers.get(STORE_KEY)?.extra.clone());
    serde_json::from_value(extra).ok()
}

pub fn store(cred: &ClaudeCredential) -> anyhow::Result<()> {
    let store = AuthStore::open_default()?;
    let mut file = store.load()?;
    let entry = file.providers.entry(STORE_KEY.to_string()).or_default();
    if let Value::Object(fields) = serde_json::to_value(cred)? {
        for (k, v) in fields {
            entry.extra.insert(k, v);
        }
    }
    store.save(&file)
}

fn b64url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn challenge_for(verifier: &str) -> String {
    b64url(&Sha256::digest(verifier.as_bytes()))
}

/// `(verifier, challenge)`. The verifier doubles as the OAuth `state`.
fn pkce() -> (String, String) {
    // 32 bytes of entropy from the v4 UUIDs already in the tree; a PKCE
    // verifier only has to be 43-128 unreserved characters.
    let verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let challenge = challenge_for(&verifier);
    (verifier, challenge)
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    pub code: Option<String>,
    pub state: Option<String>,
}

/// Reads `code` and `state` out of a pasted redirect URL, a `code=..&state=..`
/// query string, a `code#state` pair, or a bare code.
pub fn parse_pasted(input: &str) -> Parsed {
    let v = input.trim();
    let (before_frag, frag) = match v.split_once('#') {
        Some((a, b)) => (a, Some(b)),
        None => (v, None),
    };
    let query = before_frag
        .split_once('?')
        .map_or(before_frag, |(_, q)| q);
    let mut out = Parsed::default();
    for pair in query.split('&') {
        let Some((k, val)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "code" => out.code = Some(percent_decode(val)),
            "state" => out.state = Some(percent_decode(val)),
            _ => {}
        }
    }
    if out.code.is_none() && !v.contains('=') {
        out.code = Some(before_frag.to_string());
        out.state = frag.map(str::to_string);
    }
    out
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    expires_in: i64,
}

async fn token_request(body: Value) -> anyhow::Result<ClaudeCredential> {
    let res = reqwest::Client::new()
        .post(TOKEN_URL)
        .timeout(Duration::from_secs(30))
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .json(&body)
        .send()
        .await
        .context("token request")?;
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    anyhow::ensure!(status.is_success(), "Token request failed ({status}): {text}");
    let d: TokenResponse = serde_json::from_str(&text).context("parsing token response")?;
    Ok(ClaudeCredential {
        access: d.access_token,
        refresh: d.refresh_token,
        expires: now_unix() + d.expires_in - EXPIRY_SLACK_SECS,
    })
}

/// A usable access token: the stored one, refreshed and re-stored when expired.
pub async fn access_token() -> anyhow::Result<String> {
    let cred = load().context("run `prometheus login claude-oauth` to sign in")?;
    if cred.expires > now_unix() {
        return Ok(cred.access);
    }
    let fresh = refresh(&cred.refresh).await?;
    store(&fresh)?;
    Ok(fresh.access)
}

/// Exchanges a refresh token for a new credential.
pub async fn refresh(refresh_token: &str) -> anyhow::Result<ClaudeCredential> {
    token_request(json!({
        "grant_type": "refresh_token",
        "client_id": CLIENT_ID,
        "refresh_token": refresh_token,
    }))
    .await
}

async fn respond(sock: &mut tokio::net::TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.flush().await;
}

/// Answers browser requests until one carries the expected `code` and `state`.
async fn serve_callback(listener: TcpListener, expected_state: &str) -> anyhow::Result<String> {
    loop {
        let (mut sock, _) = listener.accept().await.context("accepting callback")?;
        let mut buf = [0u8; 8192];
        let n = sock.read(&mut buf).await.unwrap_or(0);
        let head = String::from_utf8_lossy(&buf[..n]).into_owned();
        let target = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/")
            .to_string();
        if !target.starts_with("/callback") {
            respond(&mut sock, "404 Not Found", "").await;
            continue;
        }
        let parsed = parse_pasted(&target);
        if parsed.state.as_deref() != Some(expected_state) || parsed.code.is_none() {
            // Do not end the login: the user can still paste the URL.
            respond(
                &mut sock,
                "400 Bad Request",
                "Login failed: missing code or state mismatch.",
            )
            .await;
            continue;
        }
        respond(&mut sock, "200 OK", "Signed in. You can close this tab.").await;
        return Ok(parsed.code.unwrap_or_default());
    }
}

fn open_browser(url: &str) {
    let program = if cfg!(windows) {
        "cmd"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(windows)]
    {
        // `cmd` splits its command line on `&`, which every authorize URL has:
        // the URL has to reach it quoted, and unescaped by the arg builder.
        cmd.raw_arg(format!("/C start \"\" \"{url}\""));
    }
    #[cfg(not(windows))]
    {
        cmd.arg(url);
    }
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

async fn read_pasted_line() -> String {
    let mut line = String::new();
    let _ = tokio::io::BufReader::new(tokio::io::stdin())
        .read_line(&mut line)
        .await;
    line
}

fn authorize_url(verifier: &str, challenge: &str) -> String {
    let params = [
        ("code", "true"),
        ("client_id", CLIENT_ID),
        ("response_type", "code"),
        ("redirect_uri", REDIRECT_URI),
        ("scope", SCOPES),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", verifier),
    ];
    let query = params
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{AUTHORIZE_URL}?{query}")
}

async fn exchange(code: &str, state: &str, verifier: &str) -> anyhow::Result<ClaudeCredential> {
    token_request(json!({
        "grant_type": "authorization_code",
        "client_id": CLIENT_ID,
        "code": code,
        "state": state,
        "redirect_uri": REDIRECT_URI,
        "code_verifier": verifier,
    }))
    .await
}

/// Browser-only login, for UIs that own stdin (no paste fallback): opens the
/// browser, waits up to five minutes for the localhost callback, exchanges the
/// code. `show_url` gets the authorize URL so the UI can display it.
pub async fn login_browser(show_url: impl FnOnce(&str)) -> anyhow::Result<ClaudeCredential> {
    let (verifier, challenge) = pkce();
    let url = authorize_url(&verifier, &challenge);
    let listener = TcpListener::bind(("127.0.0.1", CALLBACK_PORT))
        .await
        .with_context(|| format!("port {CALLBACK_PORT} is busy; run `prometheus login claude-oauth` in a terminal instead"))?;
    open_browser(&url);
    show_url(&url);
    let code = tokio::time::timeout(
        Duration::from_secs(300),
        serve_callback(listener, &verifier),
    )
    .await
    .context("timed out waiting for the browser sign-in")??;
    exchange(&code, &verifier, &verifier).await
}

/// The full interactive login: opens the browser, waits for the localhost
/// callback or a pasted redirect URL, then exchanges the code for tokens.
pub async fn login() -> anyhow::Result<ClaudeCredential> {
    let (verifier, challenge) = pkce();
    let url = authorize_url(&verifier, &challenge);
    println!("Sign in here:\n\n{url}\n");
    open_browser(&url);

    let listener = match TcpListener::bind(("127.0.0.1", CALLBACK_PORT)).await {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("Could not listen on port {CALLBACK_PORT} ({e}); paste the redirect URL instead.");
            None
        }
    };
    print!("...or paste the final redirect URL / code here: ");
    let _ = std::io::stdout().flush();

    let parsed = match listener {
        Some(l) => tokio::select! {
            code = serve_callback(l, &verifier) => Parsed { code: Some(code?), state: Some(verifier.clone()) },
            line = read_pasted_line() => parse_pasted(&line),
        },
        None => parse_pasted(&read_pasted_line().await),
    };
    println!();
    if let Some(state) = &parsed.state {
        anyhow::ensure!(state == &verifier, "OAuth state mismatch");
    }
    let code = parsed.code.context("Missing authorization code")?;
    exchange(&code, parsed.state.as_deref().unwrap_or(&verifier), &verifier).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_inputs() {
        let url = "http://localhost:53692/callback?code=abc%2Fdef&state=xyz";
        assert_eq!(
            parse_pasted(url),
            Parsed { code: Some("abc/def".into()), state: Some("xyz".into()) }
        );
        assert_eq!(
            parse_pasted(" code=abc&state=xyz\n"),
            Parsed { code: Some("abc".into()), state: Some("xyz".into()) }
        );
        assert_eq!(
            parse_pasted("abc#xyz"),
            Parsed { code: Some("abc".into()), state: Some("xyz".into()) }
        );
        assert_eq!(parse_pasted("abc"), Parsed { code: Some("abc".into()), state: None });
        // The callback path itself yields nothing.
        assert_eq!(parse_pasted("/callback"), Parsed { code: Some("/callback".into()), state: None });
    }

    #[test]
    fn pkce_challenge_is_s256_base64url() {
        // sha256("abc") in base64url without padding.
        assert_eq!(challenge_for("abc"), "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0");
        let (verifier, challenge) = pkce();
        assert!((43..=128).contains(&verifier.len()));
        assert_eq!(challenge, challenge_for(&verifier));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_browser_command_keeps_the_whole_url() {
        // `cmd` cuts an unquoted command line at the first `&`, which used to
        // leave the browser with `?code=true` and no client_id.
        let url = "https://claude.ai/oauth/authorize?code=true&client_id=9d1c";
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.raw_arg(format!("/C echo start \"\" \"{url}\""));
        let out = cmd.output().await.unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(url), "cmd got: {text}");
    }

    #[test]
    fn percent_coding_round_trips() {
        assert_eq!(percent_encode("a b/c:d~"), "a%20b%2Fc%3Ad~");
        assert_eq!(percent_decode("a%20b%2Fc%3Ad~"), "a b/c:d~");
    }

    #[tokio::test]
    async fn callback_serves_the_code() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { serve_callback(listener, "st").await });
        let get = |path: String| async move {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).await.unwrap();
            resp
        };
        // A stray request and a wrong state do not end the login.
        assert!(get("/favicon.ico".into()).await.contains("404"));
        assert!(get("/callback?code=c&state=wrong".into()).await.contains("400"));
        assert!(get("/callback?code=c&state=st".into()).await.contains("Signed in"));
        assert_eq!(server.await.unwrap().unwrap(), "c");
    }
}
