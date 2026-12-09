//! Credentials: stored API keys (`~/.prometheus/auth.json`), API-key
//! resolution for the HTTP providers, and the Claude Code CLI status/login
//! helpers (`claude auth ...`). Prometheus's own Claude OAuth tokens live in
//! the same store, under the `claude-oauth` provider; see [`crate::claude_oauth`].

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::Context;
use prometheus_protocol::ModelError;
use prometheus_protocol::config::ProviderConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Overrides `~/.prometheus` (useful for tests and portable installs).
pub const HOME_ENV: &str = "PROMETHEUS_HOME";

/// `~/.prometheus`, or `$PROMETHEUS_HOME` when set.
pub fn prometheus_home() -> anyhow::Result<PathBuf> {
    if let Some(h) = std::env::var_os(HOME_ENV).filter(|h| !h.is_empty()) {
        return Ok(PathBuf::from(h));
    }
    let home = dirs::home_dir().context("cannot find the home directory")?;
    Ok(home.join(".prometheus"))
}

/// One provider's stored credentials. Unknown fields survive a round trip.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderAuth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Contents of `auth.json`: `{"providers": {"anthropic": {"api_key": "..."}}}`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AuthFile {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderAuth>,
}

/// Reads and writes `auth.json`. Writes are atomic (temp file + rename) and,
/// on unix, the file is created `0600` inside a `0700` directory.
#[derive(Debug, Clone)]
pub struct AuthStore {
    path: PathBuf,
}

impl AuthStore {
    /// The store at `~/.prometheus/auth.json`.
    pub fn open_default() -> anyhow::Result<Self> {
        Ok(Self::at(prometheus_home()?.join("auth.json")))
    }

    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The parsed file; an absent file is an empty store.
    pub fn load(&self) -> anyhow::Result<AuthFile> {
        match std::fs::read_to_string(&self.path) {
            Ok(s) if s.trim().is_empty() => Ok(AuthFile::default()),
            Ok(s) => {
                serde_json::from_str(&s).with_context(|| format!("parsing {}", self.path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AuthFile::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    pub fn api_key(&self, provider: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .load()?
            .providers
            .get(provider)
            .and_then(|p| p.api_key.clone())
            .filter(|k| !k.is_empty()))
    }

    pub fn set_api_key(&self, provider: &str, key: &str) -> anyhow::Result<()> {
        let key = key.trim();
        anyhow::ensure!(!key.is_empty(), "refusing to store an empty API key");
        let mut file = self.load()?;
        file.providers
            .entry(provider.to_string())
            .or_default()
            .api_key = Some(key.to_string());
        self.save(&file)
    }

    /// Removes a provider's entry. Returns whether there was one.
    pub fn remove(&self, provider: &str) -> anyhow::Result<bool> {
        let mut file = self.load()?;
        let had = file.providers.remove(provider).is_some();
        if had {
            self.save(&file)?;
        }
        Ok(had)
    }

    pub fn save(&self, file: &AuthFile) -> anyhow::Result<()> {
        let dir = self
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        create_private_dir(&dir)?;
        let body = serde_json::to_vec_pretty(file)?;
        let name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("auth.json");
        let tmp = dir.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
        let res = (|| -> anyhow::Result<()> {
            let mut f = create_private_file(&tmp)?;
            f.write_all(&body)?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            drop(f);
            // `rename` replaces the destination atomically on unix and on Windows.
            std::fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res.with_context(|| format!("writing {}", self.path.display()))
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    } else if dir.file_name().is_some_and(|n| n == ".prometheus") {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    Ok(())
}

#[cfg(unix)]
fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    // The file lives under the user's profile, whose ACL already limits it
    // to the owner on Windows.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// Stores `key` for `provider` in `~/.prometheus/auth.json`.
pub fn store_api_key(provider: &str, key: &str) -> anyhow::Result<()> {
    AuthStore::open_default()?.set_api_key(provider, key)
}

/// Env vars conventionally holding a provider's key, most specific first.
/// Custom names of the OpenAI-compatible kind get no conventional variable
/// besides `<NAME>_API_KEY`, so a local vLLM server never receives
/// `OPENAI_API_KEY` by accident.
pub fn well_known_env_vars(provider: &str, kind: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = match provider {
        "anthropic" => vec!["ANTHROPIC_API_KEY".into()],
        "openai" => vec!["OPENAI_API_KEY".into()],
        "openrouter" => vec!["OPENROUTER_API_KEY".into()],
        "gemini" | "google" => vec!["GEMINI_API_KEY".into(), "GOOGLE_API_KEY".into()],
        _ => Vec::new(),
    };
    if out.is_empty() {
        let generic: String = provider
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        if !generic.is_empty() {
            out.push(format!("{generic}_API_KEY"));
        }
        match kind {
            Some("anthropic") => out.push("ANTHROPIC_API_KEY".into()),
            Some("gemini") => out.extend(["GEMINI_API_KEY".into(), "GOOGLE_API_KEY".into()]),
            _ => {}
        }
    }
    out
}

/// The API key for `provider` (the config table key, e.g. `anthropic`,
/// `openrouter`). Checked in order: the env var named by `api_key_env`, the
/// well-known env vars, then `auth.json`.
pub fn resolve_api_key(provider: &str, cfg: &ProviderConfig) -> Option<String> {
    let store = AuthStore::open_default().ok();
    resolve_api_key_with(provider, cfg, |k| std::env::var(k).ok(), store.as_ref())
}

pub(crate) fn resolve_api_key_with(
    provider: &str,
    cfg: &ProviderConfig,
    env: impl Fn(&str) -> Option<String>,
    store: Option<&AuthStore>,
) -> Option<String> {
    let nonempty = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(v) = cfg
        .api_key_env
        .as_deref()
        .filter(|n| !n.is_empty())
        .and_then(|name| nonempty(env(name)))
    {
        return Some(v);
    }
    for name in well_known_env_vars(provider, cfg.kind.as_deref()) {
        if let Some(v) = nonempty(env(&name)) {
            return Some(v);
        }
    }
    match store?.api_key(provider) {
        Ok(v) => nonempty(v),
        Err(e) => {
            tracing::warn!("ignoring unreadable auth store: {e:#}");
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Claude subscription via the Claude Code CLI
// ---------------------------------------------------------------------------

/// Install instructions shown when the `claude` binary is missing.
pub const CLAUDE_INSTALL_HINT: &str = "Install Claude Code (https://code.claude.com/docs): \
`curl -fsSL https://claude.ai/install.sh | bash` on macOS/Linux, \
`irm https://claude.ai/install.ps1 | iex` in PowerShell, or `npm install -g @anthropic-ai/claude-code`; \
then run `prometheus login`. If it is installed somewhere unusual, set `command` under [providers.claude-code].";

/// Shown when the CLI's own login has run out (it may still claim `loggedIn`).
pub const CLAUDE_LOGIN_EXPIRED_HINT: &str =
    "Claude Code login expired: run `claude auth login` (or `prometheus login`)";

pub const CLAUDE_LOGIN_HINT: &str =
    "run `claude auth login` to sign in to Claude Code (or `prometheus login claude-oauth` for Prometheus's own OAuth tokens)";

/// The `claude` executable to run: `cfg.command` or `claude` on PATH. On
/// Windows a bare name is looked up as `.exe`, then `.cmd` (npm shims).
pub fn claude_command(command: Option<&str>) -> PathBuf {
    let cmd = command
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .unwrap_or("claude");
    resolve_program(cmd)
}

pub(crate) fn resolve_program(cmd: &str) -> PathBuf {
    let p = Path::new(cmd);
    if !cfg!(windows) || p.extension().is_some() || p.components().count() > 1 {
        return p.to_path_buf();
    }
    let Some(path) = std::env::var_os("PATH") else {
        return p.to_path_buf();
    };
    for ext in ["exe", "cmd", "bat"] {
        for dir in std::env::split_paths(&path) {
            let cand = dir.join(format!("{cmd}.{ext}"));
            if cand.is_file() {
                return cand;
            }
        }
    }
    p.to_path_buf()
}

/// Parsed `claude auth status`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaudeCodeStatus {
    /// The CLI could be run.
    pub installed: bool,
    /// `claude --version`, e.g. `2.1.332 (Claude Code)`.
    pub version: Option<String>,
    pub logged_in: bool,
    /// `claude.ai` for a subscription, otherwise e.g. an API key source.
    pub auth_method: Option<String>,
    pub api_provider: Option<String>,
    /// `pro`, `max`, `team`, ...
    pub subscription_type: Option<String>,
    pub email: Option<String>,
    pub login_expires_at: Option<String>,
    /// The login no longer works although `claude auth status` may say
    /// `loggedIn: true`: `login_expires_at` is in the past, or the login
    /// probe failed to authenticate ("this login reached its time limit").
    pub login_expired: bool,
    /// What the zero-token login probe reported, if it ran and failed.
    #[serde(default)]
    pub probe_error: Option<String>,
    /// Why the status could not be read, if it could not.
    pub error: Option<String>,
    #[serde(default)]
    pub raw: Value,
}

impl ClaudeCodeStatus {
    /// True if `claude auth login` should be run before using the provider.
    pub fn needs_login(&self) -> bool {
        self.installed && (!self.logged_in || self.login_expired)
    }

    /// True when the CLI is signed in with a Claude subscription (as opposed
    /// to an API key or a cloud provider).
    pub fn is_subscription(&self) -> bool {
        self.auth_method.as_deref() == Some("claude.ai")
    }

    /// One line for the UI.
    pub fn summary(&self) -> String {
        if !self.installed {
            return format!("Claude Code CLI not found. {CLAUDE_INSTALL_HINT}");
        }
        if let Some(e) = &self.error {
            return format!("could not read `claude auth status`: {e}");
        }
        if !self.logged_in {
            return format!("Claude Code is not signed in; {CLAUDE_LOGIN_HINT}");
        }
        if self.login_expired {
            return CLAUDE_LOGIN_EXPIRED_HINT.to_string();
        }
        let plan = self
            .subscription_type
            .as_deref()
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        let method = self.auth_method.as_deref().unwrap_or("unknown method");
        let who = self
            .email
            .as_deref()
            .map(|e| format!(" as {e}"))
            .unwrap_or_default();
        format!("Claude Code signed in via {method}{plan}{who}")
    }

    pub(crate) fn from_json(v: Value, now_unix: i64) -> Self {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let login_expires_at = s("loginExpiresAt");
        let login_expired = login_expires_at
            .as_deref()
            .and_then(parse_rfc3339_utc)
            .is_some_and(|t| t <= now_unix);
        Self {
            installed: true,
            version: None,
            logged_in: v.get("loggedIn").and_then(Value::as_bool).unwrap_or(false),
            auth_method: s("authMethod"),
            api_provider: s("apiProvider"),
            subscription_type: s("subscriptionType"),
            email: s("email"),
            login_expires_at,
            login_expired,
            probe_error: None,
            error: None,
            raw: v,
        }
    }
}

/// Runs `claude --version` and `claude auth status`, and, when that claims a
/// working login, confirms it with [`crate::claude_code::probe_login`] (no
/// tokens, about 1.5 s), because `auth status` keeps saying `loggedIn` after
/// a login has run out. Never fails: problems are reported in the struct.
pub async fn claude_code_status(command: Option<&str>) -> ClaudeCodeStatus {
    let mut status = claude_code_status_fast(command).await;
    if status.installed && status.error.is_none() && status.logged_in && !status.login_expired {
        match crate::claude_code::probe_login(command).await {
            Ok(()) => {}
            Err(ModelError::Auth(msg)) => {
                status.login_expired = true;
                status.probe_error = Some(msg);
            }
            Err(other) => status.probe_error = Some(other.to_string()),
        }
    }
    status
}

/// [`claude_code_status`] without the login probe. It trusts `claude auth
/// status`, which can be wrong about an expired login.
pub async fn claude_code_status_fast(command: Option<&str>) -> ClaudeCodeStatus {
    let program = claude_command(command);
    let version = match run_capture(&program, &["--version"]).await {
        Ok((_, out, _)) => Some(out.trim().to_string()).filter(|s| !s.is_empty()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return ClaudeCodeStatus {
                error: Some(format!("`{}` not found", program.display())),
                ..Default::default()
            };
        }
        Err(e) => {
            return ClaudeCodeStatus {
                error: Some(e.to_string()),
                ..Default::default()
            };
        }
    };
    let mut status = match run_capture(&program, &["auth", "status", "--json"]).await {
        Ok((_, out, err)) => match serde_json::from_str::<Value>(out.trim()) {
            Ok(v) => ClaudeCodeStatus::from_json(v, now_unix()),
            Err(_) => ClaudeCodeStatus {
                installed: true,
                error: Some(
                    first_line(if err.trim().is_empty() { &out } else { &err }).to_string(),
                ),
                ..Default::default()
            },
        },
        Err(e) => ClaudeCodeStatus {
            installed: true,
            error: Some(e.to_string()),
            ..Default::default()
        },
    };
    status.version = version;
    status
}

/// Runs `claude auth login` attached to the user's terminal and waits for it.
/// Returns whether it exited successfully.
pub async fn claude_code_login(command: Option<&str>) -> anyhow::Result<bool> {
    let program = claude_command(command);
    let mut cmd = tokio::process::Command::new(&program);
    for v in crate::claude_code::HOST_SESSION_ENV {
        cmd.env_remove(v);
    }
    let mut child = cmd
        .args(["auth", "login"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!("`{}` not found. {CLAUDE_INSTALL_HINT}", program.display())
            } else {
                anyhow::anyhow!("running `{} auth login`: {e}", program.display())
            }
        })?;
    Ok(child.wait().await?.success())
}

async fn run_capture(program: &Path, args: &[&str]) -> std::io::Result<(bool, String, String)> {
    let mut cmd = tokio::process::Command::new(program);
    for v in crate::claude_code::HOST_SESSION_ENV {
        cmd.env_remove(v);
    }
    let out = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn first_line(s: &str) -> &str {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no output")
}

pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parses `YYYY-MM-DDTHH:MM:SS[.fff](Z|±HH:MM)` to unix seconds.
pub(crate) fn parse_rfc3339_utc(s: &str) -> Option<i64> {
    let s = s.trim();
    let num = |a: usize, b: usize| -> Option<i64> { s.get(a..b)?.parse().ok() };
    if s.len() < 19
        || s.as_bytes()
            .get(10)
            .is_none_or(|c| *c != b'T' && *c != b't' && *c != b' ')
    {
        return None;
    }
    let (y, mo, d, h, mi, sec) = (
        num(0, 4)?,
        num(5, 7)?,
        num(8, 10)?,
        num(11, 13)?,
        num(14, 16)?,
        num(17, 19)?,
    );
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(r) = rest.strip_prefix('.') {
        rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest {
        "" | "Z" | "z" => 0,
        r if (r.starts_with('+') || r.starts_with('-')) && r.len() == 6 => {
            let sign = if r.starts_with('-') { -1 } else { 1 };
            let oh: i64 = r.get(1..3)?.parse().ok()?;
            let om: i64 = r.get(4..6)?.parse().ok()?;
            sign * (oh * 3600 + om * 60)
        }
        _ => return None,
    };
    // Days from civil (Howard Hinnant).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + sec - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (AuthStore, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("pm-auth-test-{}", uuid::Uuid::new_v4().simple()));
        (AuthStore::at(dir.join("nested").join("auth.json")), dir)
    }

    #[test]
    fn store_round_trip_and_atomic_files() {
        let (store, dir) = temp_store();
        assert_eq!(store.api_key("anthropic").unwrap(), None);
        store.set_api_key("anthropic", "  sk-ant-1 ").unwrap();
        store.set_api_key("openrouter", "or-2").unwrap();
        assert_eq!(
            store.api_key("anthropic").unwrap().as_deref(),
            Some("sk-ant-1")
        );
        store.set_api_key("anthropic", "sk-ant-3").unwrap();
        assert_eq!(
            store.api_key("anthropic").unwrap().as_deref(),
            Some("sk-ant-3")
        );
        assert!(store.remove("openrouter").unwrap());
        assert!(!store.remove("openrouter").unwrap());
        assert!(store.set_api_key("x", "  ").is_err());
        // No temp files left behind.
        let names: Vec<_> = std::fs::read_dir(store.path().parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["auth.json".to_string()]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unknown_fields_survive() {
        let (store, dir) = temp_store();
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        std::fs::write(
            store.path(),
            r#"{"providers":{"gemini":{"api_key":"g","note":"keep"}}}"#,
        )
        .unwrap();
        store.set_api_key("anthropic", "a").unwrap();
        let f = store.load().unwrap();
        assert_eq!(f.providers["gemini"].extra["note"], "keep");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolution_order() {
        let (store, dir) = temp_store();
        store.set_api_key("anthropic", "from-file").unwrap();
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let cfg = ProviderConfig {
            api_key_env: Some("MY_KEY".into()),
            ..Default::default()
        };
        let r = |e: &'static [(&'static str, &'static str)], c: &ProviderConfig| {
            resolve_api_key_with("anthropic", c, env(e), Some(&store))
        };
        assert_eq!(
            r(&[("MY_KEY", "named"), ("ANTHROPIC_API_KEY", "wk")], &cfg).as_deref(),
            Some("named")
        );
        assert_eq!(
            r(&[("MY_KEY", " "), ("ANTHROPIC_API_KEY", "wk")], &cfg).as_deref(),
            Some("wk")
        );
        assert_eq!(r(&[], &cfg).as_deref(), Some("from-file"));
        assert_eq!(
            resolve_api_key_with("anthropic", &cfg, env(&[]), None),
            None
        );
        // Gemini falls back to GOOGLE_API_KEY.
        let g = resolve_api_key_with(
            "gemini",
            &ProviderConfig::default(),
            env(&[("GOOGLE_API_KEY", "gk")]),
            None,
        );
        assert_eq!(g.as_deref(), Some("gk"));
        // A custom OpenAI-compatible provider never picks up OPENAI_API_KEY.
        let v = ProviderConfig {
            kind: Some("openai".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_api_key_with("vllm", &v, env(&[("OPENAI_API_KEY", "o")]), None),
            None
        );
        assert_eq!(
            resolve_api_key_with("my-groq", &v, env(&[("MY_GROQ_API_KEY", "q")]), None).as_deref(),
            Some("q")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_auth_status() {
        let v: Value = serde_json::from_str(
            r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty",
                "loginExpiresAt":"2026-12-08T05:54:37.691Z","email":"a@b.c","subscriptionType":"max"}"#,
        )
        .unwrap();
        let t = parse_rfc3339_utc("2026-12-08T05:54:37.691Z").unwrap();
        let before = ClaudeCodeStatus::from_json(v.clone(), t - 10);
        assert!(
            before.logged_in
                && before.is_subscription()
                && !before.login_expired
                && !before.needs_login()
        );
        assert!(before.summary().contains("claude.ai (max)"));
        let after = ClaudeCodeStatus::from_json(v, t + 10);
        assert!(after.login_expired && after.needs_login());
        let out = ClaudeCodeStatus::from_json(serde_json::json!({"loggedIn": false}), 0);
        assert!(out.needs_login() && out.summary().contains("prometheus login"));
        let probed = ClaudeCodeStatus {
            login_expired: true,
            ..before
        };
        assert_eq!(probed.summary(), CLAUDE_LOGIN_EXPIRED_HINT);
    }

    #[test]
    fn rfc3339() {
        assert_eq!(parse_rfc3339_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_utc("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(
            parse_rfc3339_utc("2000-03-01T01:00:00+01:00"),
            Some(951_868_800)
        );
        assert_eq!(
            parse_rfc3339_utc("2026-12-08T05:54:37.691Z"),
            Some(1_796_709_277)
        );
        assert_eq!(parse_rfc3339_utc("nope"), None);
    }
}
