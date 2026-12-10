//! A small Chrome DevTools Protocol client, just enough to load one page in
//! a fresh headless browser, wait for it to settle, collect its console
//! errors and failed requests, and capture it.
//!
//! One browser process per screenshot, with a throwaway profile: slower than
//! keeping one alive (about a second), but nothing leaks between shots and
//! nothing is left running when the step ends.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// Images for the model are at most this wide...
pub const MODEL_MAX_WIDTH: u32 = 1280;
/// ...and this tall (the size vision models work at without shrinking).
pub const MODEL_MAX_HEIGHT: u32 = 1568;
/// A full-page shot sends at most this many viewport-sized images.
pub const MAX_TILES: usize = 4;
/// Tallest full-page PNG saved to disk.
pub const MAX_FULL_HEIGHT: u32 = 16_000;
/// JPEG quality of the images sent to the model.
const JPEG_QUALITY: u32 = 75;
/// Kept per list (console errors, failed requests).
const MAX_DIAG: usize = 20;

#[derive(Debug, Clone)]
pub struct ShotRequest {
    pub url: String,
    pub width: u32,
    pub height: u32,
    pub full_page: bool,
    /// Extra wait after the page settles, for animations.
    pub wait_ms: u64,
    /// The whole capture, browser start to close.
    pub timeout: Duration,
}

/// An image for the model: base64 JPEG and its pixel size.
#[derive(Debug, Clone)]
pub struct Tile {
    pub data: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Shot {
    /// The PNG to save: the viewport, or the page down to `MAX_FULL_HEIGHT`.
    pub png: Vec<u8>,
    pub png_width: u32,
    pub png_height: u32,
    pub tiles: Vec<Tile>,
    /// Viewport-sized screens the whole page spans.
    pub screens: usize,
    pub page_height: u32,
    pub title: String,
    pub final_url: String,
    /// Characters of visible text in the body.
    pub text_chars: u64,
    pub load_fired: bool,
    pub console_errors: Vec<String>,
    pub failed_requests: Vec<String>,
}

/// Start `browser` headless, load the page, capture it, close the browser.
pub async fn capture(browser: &Path, req: &ShotRequest) -> Result<Shot> {
    let profile = tempfile::Builder::new()
        .prefix("prometheus-browser-")
        .tempdir()
        .context("creating a browser profile directory")?;
    let mut child = launch(browser, profile.path(), req)?;
    let result = timeout(req.timeout, drive(&mut child, browser, req)).await;
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(5), child.wait()).await;
    drop(profile);
    match result {
        Ok(r) => r,
        Err(_) => bail!(
            "the screenshot timed out after {}s (raise `timeout_secs` for slow pages)",
            req.timeout.as_secs()
        ),
    }
}

fn launch(browser: &Path, profile: &Path, req: &ShotRequest) -> Result<Child> {
    let mut cmd = Command::new(browser);
    cmd.args([
        "--headless=new",
        "--remote-debugging-port=0",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-extensions",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-sync",
        "--disable-gpu",
        "--hide-scrollbars",
        "--mute-audio",
    ])
    .arg(format!("--user-data-dir={}", profile.display()))
    .arg(format!("--window-size={},{}", req.width, req.height));
    if running_as_root() {
        cmd.arg("--no-sandbox");
    }
    cmd.arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd.spawn()
        .with_context(|| format!("could not start the browser {}", browser.display()))
}

/// Chrome refuses to run as root without `--no-sandbox` (containers, CI).
fn running_as_root() -> bool {
    cfg!(target_os = "linux")
        && std::fs::read_to_string("/proc/self/status").is_ok_and(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                == Some("0")
        })
}

/// The browser's DevTools WebSocket URL, read from its stderr. Keeps
/// draining stderr afterwards so the browser never blocks on a full pipe.
async fn devtools_url(child: &mut Child, browser: &Path) -> Result<String> {
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("browser stderr not captured"))?;
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut tx = Some(tx);
        let mut tail: Vec<String> = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(url) = line
                .split_once("DevTools listening on ")
                .map(|(_, u)| u.trim().to_owned())
                && let Some(tx) = tx.take()
            {
                let _ = tx.send(Ok(url));
            } else if tx.is_some() {
                tail.push(line);
                if tail.len() > 8 {
                    tail.remove(0);
                }
            }
        }
        if let Some(tx) = tx {
            let _ = tx.send(Err(tail.join("\n")));
        }
    });
    match timeout(Duration::from_secs(20), rx).await {
        Ok(Ok(Ok(url))) => Ok(url),
        Ok(Ok(Err(tail))) => bail!(
            "the browser {} exited before it was ready{}",
            browser.display(),
            if tail.trim().is_empty() {
                String::new()
            } else {
                format!(":\n{}", tail.trim())
            }
        ),
        Ok(Err(_)) => bail!(
            "the browser {} exited before it was ready",
            browser.display()
        ),
        Err(_) => bail!(
            "the browser {} did not open its DevTools port within 20s",
            browser.display()
        ),
    }
}

async fn drive(child: &mut Child, browser: &Path, req: &ShotRequest) -> Result<Shot> {
    let ws_url = devtools_url(child, browser).await?;
    let mut config = WebSocketConfig::default();
    // Full-page PNGs arrive base64 in one message.
    config.max_message_size = Some(512 << 20);
    config.max_frame_size = Some(512 << 20);
    let (ws, _) = tokio_tungstenite::connect_async_with_config(ws_url.as_str(), Some(config), true)
        .await
        .context("connecting to the browser's DevTools port")?;
    let mut cdp = Cdp::new(ws);
    let shot = cdp.shoot(req).await;
    let _ = timeout(
        Duration::from_secs(2),
        cdp.browser_call("Browser.close", json!({})),
    )
    .await;
    shot
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Cdp {
    ws: Ws,
    next_id: u64,
    session: Option<String>,
    loaded: bool,
    /// requestId -> "METHOD url"
    requests: HashMap<String, String>,
    inflight: HashSet<String>,
    last_network: Instant,
    console_errors: Vec<String>,
    failed_requests: Vec<String>,
}

impl Cdp {
    fn new(ws: Ws) -> Self {
        Self {
            ws,
            next_id: 0,
            session: None,
            loaded: false,
            requests: HashMap::new(),
            inflight: HashSet::new(),
            last_network: Instant::now(),
            console_errors: Vec::new(),
            failed_requests: Vec::new(),
        }
    }

    async fn shoot(&mut self, req: &ShotRequest) -> Result<Shot> {
        let target = self
            .browser_call("Target.createTarget", json!({"url": "about:blank"}))
            .await?;
        let target_id = target["targetId"]
            .as_str()
            .ok_or_else(|| anyhow!("Target.createTarget returned no targetId"))?
            .to_owned();
        let attached = self
            .browser_call(
                "Target.attachToTarget",
                json!({"targetId": target_id, "flatten": true}),
            )
            .await?;
        self.session = Some(
            attached["sessionId"]
                .as_str()
                .ok_or_else(|| anyhow!("Target.attachToTarget returned no sessionId"))?
                .to_owned(),
        );
        for domain in [
            "Page.enable",
            "Runtime.enable",
            "Network.enable",
            "Log.enable",
        ] {
            self.call(domain, json!({})).await?;
        }
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({"width": req.width, "height": req.height, "deviceScaleFactor": 1, "mobile": false}),
        )
        .await?;

        let nav = self.call("Page.navigate", json!({"url": req.url})).await?;
        if let Some(err) = nav["errorText"].as_str().filter(|e| !e.is_empty()) {
            let hint = if err.contains("CONNECTION_REFUSED") {
                " (is the server running?)"
            } else {
                ""
            };
            bail!("could not load {}: {err}{hint}", req.url);
        }

        // Settle: the load event, then a quiet network, then fonts.
        let start = Instant::now();
        let load_deadline = start + Duration::from_secs(15).min(req.timeout / 2);
        while !self.loaded && self.pump_until(load_deadline).await? {}
        let idle_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let quiet = self.last_network.elapsed() >= Duration::from_millis(500);
            if (self.inflight.is_empty() && quiet) || Instant::now() >= idle_deadline {
                break;
            }
            let step = (Instant::now() + Duration::from_millis(100)).min(idle_deadline);
            self.pump_until(step).await?;
        }
        let _ = timeout(
            Duration::from_secs(3),
            self.call(
                "Runtime.evaluate",
                json!({"expression": "document.fonts ? document.fonts.ready.then(() => true) : true", "awaitPromise": true}),
            ),
        )
        .await;
        if req.wait_ms > 0 {
            let until = Instant::now() + Duration::from_millis(req.wait_ms);
            while self.pump_until(until).await? {}
        }

        let mut shot = Shot {
            load_fired: self.loaded,
            ..Shot::default()
        };
        let info = self
            .call(
                "Runtime.evaluate",
                json!({"expression": PAGE_INFO_JS, "returnByValue": true}),
            )
            .await?;
        if let Some(s) = info["result"]["value"].as_str()
            && let Ok(v) = serde_json::from_str::<Value>(s)
        {
            shot.title = v["title"].as_str().unwrap_or_default().to_owned();
            shot.final_url = v["url"].as_str().unwrap_or_default().to_owned();
            shot.text_chars = v["text"].as_u64().unwrap_or(0);
        }

        let metrics = self.call("Page.getLayoutMetrics", json!({})).await?;
        let content = if metrics["cssContentSize"].is_object() {
            &metrics["cssContentSize"]
        } else {
            &metrics["contentSize"]
        };
        let page_height = (content["height"].as_f64().unwrap_or(0.0).ceil() as u32).max(req.height);
        shot.page_height = page_height;
        shot.screens = page_height.div_ceil(req.height) as usize;

        let (vw, vh) = (req.width, req.height);
        let full_h = page_height.min(MAX_FULL_HEIGHT);
        let png = if req.full_page {
            self.screenshot(json!({
                "format": "png",
                "captureBeyondViewport": true,
                "clip": {"x": 0, "y": 0, "width": vw, "height": full_h, "scale": 1},
            }))
            .await?
        } else {
            self.screenshot(json!({"format": "png"})).await?
        };
        shot.png = base64::engine::general_purpose::STANDARD
            .decode(png)
            .context("decoding the screenshot")?;
        (shot.png_width, shot.png_height) = (vw, if req.full_page { full_h } else { vh });

        let scale = model_scale(vw, vh);
        let tiles = if req.full_page {
            shot.screens.min(MAX_TILES)
        } else {
            1
        };
        for i in 0..tiles {
            let y = i as u32 * vh;
            let h = vh.min(page_height.saturating_sub(y)).max(1);
            let data = self
                .screenshot(json!({
                    "format": "jpeg",
                    "quality": JPEG_QUALITY,
                    "captureBeyondViewport": req.full_page,
                    "clip": {"x": 0, "y": y, "width": vw, "height": h, "scale": scale},
                }))
                .await?;
            shot.tiles.push(Tile {
                data,
                width: ((f64::from(vw) * scale).round() as u32).max(1),
                height: ((f64::from(h) * scale).round() as u32).max(1),
            });
        }
        shot.console_errors = std::mem::take(&mut self.console_errors);
        shot.failed_requests = std::mem::take(&mut self.failed_requests);
        Ok(shot)
    }

    async fn screenshot(&mut self, params: Value) -> Result<String> {
        let r = self.call("Page.captureScreenshot", params).await?;
        r["data"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("Page.captureScreenshot returned no data"))
    }

    /// A command to the attached page.
    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let session = self.session.clone();
        self.send(method, params, session).await
    }

    /// A command to the browser itself.
    async fn browser_call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.send(method, params, None).await
    }

    async fn send(
        &mut self,
        method: &str,
        params: Value,
        session: Option<String>,
    ) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.ws
            .send(Message::text(msg.to_string()))
            .await
            .with_context(|| format!("sending {method} to the browser"))?;
        loop {
            let v = self.recv().await?;
            if v["id"].as_u64() == Some(id) {
                if let Some(e) = v.get("error") {
                    bail!(
                        "{method} failed: {}",
                        e["message"].as_str().unwrap_or("unknown error")
                    );
                }
                return Ok(v["result"].clone());
            }
            self.on_message(&v);
        }
    }

    async fn recv(&mut self) -> Result<Value> {
        loop {
            match self.ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    return serde_json::from_str(t.as_str()).context("bad DevTools message");
                }
                Some(Ok(Message::Binary(b))) => {
                    return serde_json::from_slice(&b).context("bad DevTools message");
                }
                Some(Ok(Message::Close(_))) | None => {
                    bail!("the browser closed the DevTools connection")
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(anyhow!(e).context("reading from the browser")),
            }
        }
    }

    /// Handle messages until `deadline`. False once it has passed.
    async fn pump_until(&mut self, deadline: Instant) -> Result<bool> {
        match timeout_at(deadline, self.recv()).await {
            Ok(v) => {
                self.on_message(&v?);
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    fn on_message(&mut self, v: &Value) {
        let Some(method) = v["method"].as_str() else {
            return;
        };
        let p = &v["params"];
        let id = || p["requestId"].as_str().unwrap_or_default().to_owned();
        match method {
            "Page.loadEventFired" => self.loaded = true,
            "Network.requestWillBeSent" => {
                self.last_network = Instant::now();
                let url = p["request"]["url"].as_str().unwrap_or_default();
                if !url.starts_with("data:") {
                    let m = p["request"]["method"].as_str().unwrap_or("GET");
                    self.requests
                        .insert(id(), format!("{m} {}", clip(url, 200)));
                    self.inflight.insert(id());
                }
            }
            "Network.responseReceived" => {
                self.last_network = Instant::now();
                let status = p["response"]["status"].as_u64().unwrap_or(0);
                if status >= 400 && !is_default_favicon(status, p["response"]["url"].as_str()) {
                    let what = self.request_name(&id(), p["response"]["url"].as_str());
                    self.failed(format!("{status} {what}"));
                }
            }
            "Network.loadingFinished" => {
                self.last_network = Instant::now();
                self.inflight.remove(&id());
            }
            "Network.loadingFailed" => {
                self.last_network = Instant::now();
                self.inflight.remove(&id());
                if p["canceled"].as_bool() != Some(true) {
                    let what = self.request_name(&id(), None);
                    let why = p["blockedReason"]
                        .as_str()
                        .map(|b| format!("blocked ({b})"))
                        .or_else(|| p["errorText"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| "failed".into());
                    self.failed(format!("{why} {what}"));
                }
            }
            "Runtime.exceptionThrown" => {
                let d = &p["exceptionDetails"];
                let text = d["exception"]["description"]
                    .as_str()
                    .or_else(|| d["text"].as_str())
                    .unwrap_or("exception");
                let first = text.lines().next().unwrap_or(text);
                self.console(format!("uncaught {first}{}", location(d)));
            }
            "Runtime.consoleAPICalled" => {
                let kind = p["type"].as_str().unwrap_or_default();
                if matches!(kind, "error" | "assert") {
                    let args: Vec<String> = p["args"]
                        .as_array()
                        .map(|a| a.iter().map(remote_text).collect())
                        .unwrap_or_default();
                    let at = p["stackTrace"]["callFrames"][0].clone();
                    self.console(format!(
                        "console.{kind}: {}{}",
                        args.join(" "),
                        location(&at)
                    ));
                }
            }
            "Log.entryAdded" => {
                let e = &p["entry"];
                // Network errors are already listed as failed requests.
                if e["level"] == "error" && e["source"] != "network" {
                    let text = e["text"].as_str().unwrap_or_default();
                    self.console(format!("{}: {text}", e["source"].as_str().unwrap_or("log")));
                }
            }
            _ => {}
        }
    }

    fn request_name(&self, id: &str, url: Option<&str>) -> String {
        self.requests
            .get(id)
            .cloned()
            .or_else(|| url.map(|u| format!("GET {}", clip(u, 200))))
            .unwrap_or_else(|| "request".into())
    }

    fn console(&mut self, line: String) {
        push_capped(&mut self.console_errors, clip(&line, 300));
    }

    fn failed(&mut self, line: String) {
        push_capped(&mut self.failed_requests, line);
    }
}

/// The browser asks for `/favicon.ico` on its own when a page sets no icon;
/// a 404 there is not the page's failure.
fn is_default_favicon(status: u64, url: Option<&str>) -> bool {
    status == 404
        && url.is_some_and(|u| {
            let path = u.split(['?', '#']).next().unwrap_or(u);
            path.ends_with("/favicon.ico")
        })
}

/// Collects title, URL and the amount of visible text.
const PAGE_INFO_JS: &str = "JSON.stringify({title: document.title, url: location.href, \
    text: document.body ? (document.body.innerText || '').trim().length : 0})";

/// Scale for images sent to the model: fits `MODEL_MAX_WIDTH` x `MODEL_MAX_HEIGHT`, never up.
pub fn model_scale(width: u32, height: u32) -> f64 {
    let sw = f64::from(MODEL_MAX_WIDTH) / f64::from(width.max(1));
    let sh = f64::from(MODEL_MAX_HEIGHT) / f64::from(height.max(1));
    sw.min(sh).min(1.0)
}

fn push_capped(list: &mut Vec<String>, line: String) {
    if list.len() < MAX_DIAG && !list.contains(&line) {
        list.push(line);
    } else if list.len() == MAX_DIAG {
        list.push("...".into());
    }
}

fn location(d: &Value) -> String {
    let url = d["url"].as_str().unwrap_or_default();
    if url.is_empty() {
        return String::new();
    }
    let file = url.rsplit('/').next().unwrap_or(url);
    match d["lineNumber"].as_u64() {
        Some(l) => format!(" ({file}:{})", l + 1),
        None => format!(" ({file})"),
    }
}

/// A console argument as text.
fn remote_text(v: &Value) -> String {
    match &v["value"] {
        Value::String(s) => s.clone(),
        Value::Null => v["description"]
            .as_str()
            .or_else(|| v["type"].as_str())
            .unwrap_or_default()
            .to_owned(),
        other => other.to_string(),
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_browsers_own_favicon_lookup_is_not_a_failure() {
        assert!(is_default_favicon(404, Some("http://localhost:3123/favicon.ico")));
        assert!(is_default_favicon(404, Some("http://localhost:3123/favicon.ico?v=2")));
        assert!(!is_default_favicon(500, Some("http://localhost:3123/favicon.ico")), "a server error still counts");
        assert!(!is_default_favicon(404, Some("http://localhost:3123/app.js")));
        assert!(!is_default_favicon(404, None));
    }

    #[test]
    fn model_images_fit_the_vision_size() {
        assert_eq!(model_scale(1440, 900), 1280.0 / 1440.0);
        assert_eq!(model_scale(800, 600), 1.0);
        assert!((f64::from(4000) * model_scale(1000, 4000)).round() <= f64::from(MODEL_MAX_HEIGHT));
    }

    #[test]
    fn diagnostics_lists_are_capped_and_deduplicated() {
        let mut v = Vec::new();
        for i in 0..30 {
            push_capped(&mut v, format!("e{}", i % 25));
            push_capped(&mut v, "dup".into());
        }
        assert_eq!(v.len(), MAX_DIAG + 1);
        assert_eq!(v.last().unwrap(), "...");
        assert_eq!(v.iter().filter(|l| *l == "dup").count(), 1);
    }

    #[test]
    fn console_text_and_locations() {
        assert_eq!(
            remote_text(&json!({"type": "string", "value": "boom"})),
            "boom"
        );
        assert_eq!(
            remote_text(&json!({"type": "object", "description": "TypeError: x"})),
            "TypeError: x"
        );
        assert_eq!(remote_text(&json!({"type": "number", "value": 3})), "3");
        assert_eq!(
            location(&json!({"url": "file:///D:/site/app.js", "lineNumber": 11})),
            " (app.js:12)"
        );
        assert_eq!(location(&json!({})), "");
    }
}
