//! End-to-end tests against a local HTTP server (no real network).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

#[derive(Debug, Clone)]
struct Req {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Req {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct Resp {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
    delay: Duration,
}

fn resp(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Resp {
    Resp {
        status,
        headers: vec![("Content-Type", content_type.to_owned())],
        body: body.into(),
        delay: Duration::ZERO,
    }
}

type Handler = Arc<dyn Fn(&Req) -> Resp + Send + Sync>;

/// A one-route-table HTTP/1.1 server on 127.0.0.1 that records requests.
struct Server {
    base: String,
    seen: Arc<Mutex<Vec<Req>>>,
}

async fn serve(handler: impl Fn(&Req) -> Resp + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let handler: Handler = Arc::new(handler);
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let handler = handler.clone();
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                let mut lines = head.lines();
                let mut first = lines.next().unwrap_or("").split_whitespace();
                let method = first.next().unwrap_or("").to_owned();
                let target = first.next().unwrap_or("").to_owned();
                let headers: Vec<(String, String)> = lines
                    .filter_map(|l| {
                        l.split_once(':')
                            .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
                    })
                    .collect();
                let len: usize = headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.parse().ok())
                    .unwrap_or(0);
                let mut body = buf[head_end + 4..].to_vec();
                while body.len() < len {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..n]);
                }
                let req = Req {
                    method,
                    target,
                    headers,
                    body: String::from_utf8_lossy(&body).into_owned(),
                };
                log.lock().unwrap().push(req.clone());
                let r = handler(&req);
                tokio::time::sleep(r.delay).await;
                let mut out = format!(
                    "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    r.status,
                    r.body.len()
                );
                for (k, v) in &r.headers {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str("\r\n");
                let _ = sock.write_all(out.as_bytes()).await;
                let _ = sock.write_all(&r.body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    Server { base, seen }
}

fn args(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

fn ext(cfg: WebConfig) -> WebExtension {
    WebExtension::new(cfg).unwrap()
}

#[tokio::test]
async fn fetch_converts_html_and_saves_the_whole_text() {
    let page = r#"<html><head><title>Guide</title><script>evil()</script></head><body>
        <nav><a href="/">Home</a></nav><main><h1>Install</h1><p>See <a href="/api">the API</a>.</p></main></body></html>"#;
    let srv = serve(move |_| resp(200, "text/html; charset=utf-8", page)).await;
    let ws = tempfile::tempdir().unwrap();
    let out = ext(WebConfig::default())
        .run_tool(
            FETCH,
            &args(json!({"url": format!("{}/guide", srv.base)})),
            ws.path(),
        )
        .await
        .unwrap();
    let saved = out
        .output
        .lines()
        .nth(2)
        .unwrap()
        .strip_prefix("saved: ")
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(
        out.output,
        format!(
            "fetched {b}/guide (200 text/html as markdown, {n} bytes)\ntitle: Guide\nsaved: {saved} (3 lines)\n\n\
             # Install\n\nSee [the API]({b}/api).",
            b = srv.base,
            n = page.len()
        )
    );
    assert!(
        saved.starts_with(".prometheus/logs/web/127.0.0.1-") && saved.ends_with(".md"),
        "{saved}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join(&saved)).unwrap(),
        format!("# Install\n\nSee [the API]({}/api).", srv.base)
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join(".prometheus/logs/.gitignore")).unwrap(),
        "*\n"
    );
    assert_eq!(out.exit_code, None);
}

#[tokio::test]
async fn fetch_follows_redirects_and_reports_them() {
    let srv = serve(|r| match r.target.as_str() {
        "/old" => Resp {
            headers: vec![("Location", "/new".into())],
            ..resp(301, "text/plain", "")
        },
        "/new" => resp(200, "text/plain", "moved here\n"),
        _ => resp(404, "text/plain", "nope"),
    })
    .await;
    let ws = tempfile::tempdir().unwrap();
    let out = ext(WebConfig::default())
        .run_tool(
            FETCH,
            &args(json!({"url": format!("{}/old", srv.base)})),
            ws.path(),
        )
        .await
        .unwrap();
    let first = out.output.lines().next().unwrap();
    assert_eq!(
        first,
        format!(
            "fetched {b}/new (200 text/plain, 11 bytes, redirected from {b}/old)",
            b = srv.base
        )
    );
    assert!(out.output.ends_with("\n\nmoved here"), "{}", out.output);
    assert_eq!(
        srv.seen
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.target.clone())
            .collect::<Vec<_>>(),
        ["/old", "/new"]
    );
}

#[tokio::test]
async fn fetch_caps_the_body_and_the_window() {
    let body: String = (1..=2000).map(|i| format!("line {i}\n")).collect();
    let srv = serve(move |_| resp(200, "text/plain", body.clone())).await;
    let ws = tempfile::tempdir().unwrap();
    let cfg = WebConfig {
        max_bytes: 4000,
        window_lines: 100,
        ..WebConfig::default()
    };
    let web = ext(cfg);
    let url = format!("{}/big", srv.base);
    let out = web
        .run_tool(FETCH, &args(json!({"url": url})), ws.path())
        .await
        .unwrap();
    let mut lines = out.output.lines();
    assert_eq!(
        lines.next().unwrap(),
        format!("fetched {url} (200 text/plain, 3 KB, body cut at 3 KB)")
    );
    let note = lines.next().unwrap();
    assert!(
        note.starts_with("showing lines 1-100 of 457; the whole text is in .prometheus/logs/web/"),
        "{note}"
    );
    assert!(out.output.ends_with("\nline 100"), "{}", out.output);
    let saved = note
        .split("the whole text is in ")
        .nth(1)
        .unwrap()
        .split(':')
        .next()
        .unwrap();
    assert_eq!(
        std::fs::metadata(ws.path().join(saved)).unwrap().len(),
        4000
    );

    // An explicit range, past the end.
    let out = web
        .run_tool(
            FETCH,
            &args(json!({"url": url, "lines": "452-600"})),
            ws.path(),
        )
        .await
        .unwrap();
    assert!(
        out.output.contains("\nshowing lines 452-457 of 457;"),
        "{}",
        out.output
    );
    // The last line was cut with the body.
    assert!(
        out.output
            .ends_with("\n\nline 452\nline 453\nline 454\nline 455\nline 456\nline"),
        "{}",
        out.output
    );
    let out = web
        .run_tool(
            FETCH,
            &args(json!({"url": url, "lines": "900-950"})),
            ws.path(),
        )
        .await
        .unwrap();
    assert!(
        out.output
            .ends_with("(the text has 457 lines; nothing at line 900)"),
        "{}",
        out.output
    );
}

#[tokio::test]
async fn fetch_passes_json_through_and_errors_on_http_failures() {
    let srv = serve(|r| match r.target.as_str() {
        "/api" => resp(200, "application/json", r#"{"name":"x","tags":["a","b"]}"#),
        "/img" => resp(200, "image/png", vec![0x89, b'P', b'N', b'G']),
        _ => resp(404, "text/html", "<h1>Not here</h1>"),
    })
    .await;
    let ws = tempfile::tempdir().unwrap();
    let web = ext(WebConfig::default());
    let out = web
        .run_tool(
            FETCH,
            &args(json!({"url": format!("{}/api", srv.base)})),
            ws.path(),
        )
        .await
        .unwrap();
    assert!(out.output.starts_with(&format!(
        "fetched {}/api (200 application/json, 29 bytes)\nsaved: ",
        srv.base
    )));
    assert!(out.output.contains(".json (4 lines)"), "{}", out.output);
    assert!(
        out.output
            .ends_with("\n\n{\n  \"name\": \"x\",\n  \"tags\": [\"a\", \"b\"]\n}")
    );
    let e = web
        .run_tool(
            FETCH,
            &args(json!({"url": format!("{}/missing", srv.base)})),
            ws.path(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        format!("HTTP 404 Not Found from {}/missing:\n# Not here", srv.base)
    );
    let e = web
        .run_tool(
            FETCH,
            &args(json!({"url": format!("{}/img", srv.base)})),
            ws.path(),
        )
        .await
        .unwrap_err();
    assert!(
        e.to_string()
            .ends_with("is image/png (4 bytes), not text; fetch reads HTML, JSON and text"),
        "{e}"
    );
    let e = web
        .run_tool(FETCH, &args(json!({"url": "ftp://x/y"})), ws.path())
        .await
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        "only http and https URLs can be fetched, not `ftp:`"
    );
    let e = web
        .run_tool(FETCH, &args(json!({})), ws.path())
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), "`fetch` needs a string `url`");
}

#[tokio::test]
async fn fetch_times_out() {
    let srv = serve(|_| Resp {
        delay: Duration::from_secs(5),
        ..resp(200, "text/plain", "late")
    })
    .await;
    let ws = tempfile::tempdir().unwrap();
    let web = ext(WebConfig {
        timeout: Duration::from_millis(300),
        ..WebConfig::default()
    });
    let e = web
        .run_tool(
            FETCH,
            &args(json!({"url": format!("{}/slow", srv.base)})),
            ws.path(),
        )
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), format!("{}/slow timed out", srv.base));
}

#[tokio::test]
async fn search_without_a_backend_fails_with_how_to_enable_it() {
    let web = ext(WebConfig::default());
    let spec = web.tools().into_iter().find(|t| t.name == SEARCH).unwrap();
    assert!(
        spec.description.starts_with("Web search is not configured"),
        "{}",
        spec.description
    );
    let ws = tempfile::tempdir().unwrap();
    let e = web
        .run_tool(SEARCH, &args(json!({"query": "serde derive"})), ws.path())
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), search::HOW_TO_ENABLE);
    let e = web
        .run_tool(SEARCH, &args(json!({"query": " "})), ws.path())
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), "`search` needs a non-empty string `query`");
}

fn backend(provider: Provider, base: &str, key: Option<&str>) -> Backend {
    Backend {
        provider,
        key: key.map(str::to_owned),
        base_url: reqwest::Url::parse(&format!("{base}/")).unwrap(),
        key_env: key.map(|_| "TEST_KEY".to_owned()),
    }
}

#[tokio::test]
async fn search_calls_brave_and_renders_results() {
    let srv = serve(|_| {
        resp(
            200,
            "application/json",
            r#"{"web":{"results":[{"title":"Serde","url":"https://serde.rs/","description":"A <strong>framework</strong>"},
                {"title":"docs","url":"https://docs.rs/serde"}]}}"#,
        )
    })
    .await;
    let web = ext(WebConfig {
        search: Ok(backend(Provider::Brave, &srv.base, Some("k-123"))),
        ..WebConfig::default()
    });
    let spec = web.tools().into_iter().find(|t| t.name == SEARCH).unwrap();
    assert!(
        spec.description
            .starts_with("Search the web (Brave Search)"),
        "{}",
        spec.description
    );
    let ws = tempfile::tempdir().unwrap();
    let out = web
        .run_tool(
            SEARCH,
            &args(json!({"query": "rust serde", "count": 1})),
            ws.path(),
        )
        .await
        .unwrap();
    assert_eq!(
        out.output,
        "search \"rust serde\" (Brave Search): 1 results\n\n1. Serde\n   https://serde.rs/\n   A framework"
    );
    let req = srv.seen.lock().unwrap()[0].clone();
    assert_eq!(
        (req.method.as_str(), req.target.as_str()),
        ("GET", "/res/v1/web/search?q=rust+serde&count=1")
    );
    assert_eq!(req.header("x-subscription-token"), Some("k-123"));
}

#[tokio::test]
async fn search_calls_tavily_and_searxng() {
    let srv = serve(|r| match r.target.as_str() {
        "/search" => resp(
            200,
            "application/json",
            r#"{"results":[{"title":"T","url":"https://t.dev","content":"tavily says"}]}"#,
        ),
        _ => resp(
            200,
            "application/json",
            r#"{"results":[{"title":"S","url":"https://s.org","content":"searx says"}]}"#,
        ),
    })
    .await;
    let ws = tempfile::tempdir().unwrap();
    let web = ext(WebConfig {
        search: Ok(backend(Provider::Tavily, &srv.base, Some("tvly-1"))),
        ..WebConfig::default()
    });
    let out = web
        .run_tool(SEARCH, &args(json!({"query": "q"})), ws.path())
        .await
        .unwrap();
    assert!(
        out.output
            .ends_with("1. T\n   https://t.dev\n   tavily says"),
        "{}",
        out.output
    );
    let req = srv.seen.lock().unwrap()[0].clone();
    assert_eq!(
        (req.method.as_str(), req.header("authorization")),
        ("POST", Some("Bearer tvly-1"))
    );
    let body: Value = serde_json::from_str(&req.body).unwrap();
    assert_eq!(
        (body["query"].as_str(), body["max_results"].as_u64()),
        (Some("q"), Some(5))
    );

    let web = ext(WebConfig {
        search: Ok(backend(
            Provider::Searxng,
            &format!("{}/searx", srv.base),
            None,
        )),
        ..WebConfig::default()
    });
    let out = web
        .run_tool(SEARCH, &args(json!({"query": "a b"})), ws.path())
        .await
        .unwrap();
    assert!(
        out.output
            .starts_with("search \"a b\" (SearXNG): 1 results"),
        "{}",
        out.output
    );
    assert_eq!(
        srv.seen.lock().unwrap()[1].target,
        "/searx/search?q=a+b&format=json"
    );
}

#[tokio::test]
async fn search_reports_a_rejected_key() {
    let srv = serve(|_| resp(401, "application/json", r#"{"error":"bad key"}"#)).await;
    let web = ext(WebConfig {
        search: Ok(backend(Provider::Brave, &srv.base, Some("bad"))),
        ..WebConfig::default()
    });
    let ws = tempfile::tempdir().unwrap();
    let e = web
        .run_tool(SEARCH, &args(json!({"query": "q"})), ws.path())
        .await
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        "Brave Search returned HTTP 401 Unauthorized (check TEST_KEY): {\"error\":\"bad key\"}"
    );
}

#[test]
fn tools_are_read_only_observe_steps_that_never_rewrite_chains() {
    let web = ext(WebConfig::default());
    let specs = web.tools();
    assert_eq!(
        specs.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        [FETCH, SEARCH]
    );
    assert!(
        specs
            .iter()
            .all(|t| t.side_effect == SideEffect::ReadOnly && t.observe)
    );
    assert!(!web.rewrites_chains());
    let only_fetch = ext(WebConfig::default()).without(SEARCH);
    assert_eq!(only_fetch.tools().len(), 1);
    assert!(!only_fetch.is_empty());
    assert!(
        ext(WebConfig::default())
            .without(SEARCH)
            .without(FETCH)
            .is_empty()
    );
}
