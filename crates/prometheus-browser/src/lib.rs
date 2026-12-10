//! The `screenshot` step: render a URL or a local HTML file in a headless
//! Chromium-based browser (Chrome, Chromium, Edge, Brave) and send the image
//! to the model, so it can see what it built.
//!
//! The browser is driven over the Chrome DevTools Protocol (a WebSocket), so
//! the step can wait for the page to load and its network to go quiet,
//! capture the full page, and report JavaScript errors and failed requests
//! as text next to the image. The full PNG is saved under
//! `.prometheus/screenshots/`; the model gets JPEGs sized for vision models
//! (one per screen, at most [`cdp::MAX_TILES`]).
//!
//! It is an [`Extension`] that the CLI registers like a plugin tool, so the
//! executor runs it as a custom step and its images reach the agent through
//! [`ToolOutput::images`].

pub mod cdp;
pub mod find;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use prometheus_protocol::config::BrowserConfig;
use prometheus_protocol::{Extension, Image, SideEffect, ToolOutput, ToolSpec};
use serde_json::{Map, Value, json};

pub use find::find_browser;

/// The step's `do` name.
pub const TOOL: &str = "screenshot";
pub const DEFAULT_WIDTH: u32 = 1440;
pub const DEFAULT_HEIGHT: u32 = 900;
pub const DEFAULT_TIMEOUT_SECS: u64 = 45;
/// Where the PNGs go, relative to the workspace.
pub const SCREENSHOT_DIR: &str = ".prometheus/screenshots";

pub struct ScreenshotTool {
    /// The browser found at startup, or why none was.
    browser: Result<PathBuf, String>,
}

impl ScreenshotTool {
    /// Looks for a browser now (see [`find_browser`]).
    pub fn new(config: &BrowserConfig) -> Self {
        Self {
            browser: find_browser(config.path.as_deref()),
        }
    }

    /// Use this browser, or none (the step then fails with `why`).
    pub fn with_browser(browser: Result<PathBuf, String>) -> Self {
        Self { browser }
    }

    pub fn browser(&self) -> Result<&Path, &str> {
        self.browser.as_deref().map_err(String::as_str)
    }

    pub async fn run(&self, args: &Map<String, Value>, workspace: &Path) -> Result<ToolOutput> {
        let a = Args::parse(args, workspace)?;
        let browser = self.browser().map_err(|why| anyhow!("{why}"))?;
        let req = cdp::ShotRequest {
            url: a.url.clone(),
            width: a.width,
            height: a.height,
            full_page: a.full_page,
            wait_ms: a.wait_ms,
            timeout: Duration::from_secs(a.timeout_secs),
        };
        let shot = cdp::capture(browser, &req).await?;
        let saved = save_png(workspace, &shot.png)?;
        let images = shot
            .tiles
            .iter()
            .map(|t| Image {
                media_type: "image/jpeg".into(),
                data: t.data.clone(),
                width: t.width,
                height: t.height,
                path: Some(saved.clone()),
            })
            .collect();
        Ok(ToolOutput {
            output: report(&a, &shot, &saved),
            exit_code: Some(0),
            images,
        })
    }
}

#[async_trait]
impl Extension for ScreenshotTool {
    fn name(&self) -> &str {
        TOOL
    }

    fn system_prompt(&self) -> Option<String> {
        let browser = match &self.browser {
            Ok(p) => format!("Screenshots use {}.", p.display()),
            Err(why) => format!("Right now `screenshot` steps fail: {why}."),
        };
        Some(format!("{SYSTEM_PROMPT}\n{browser}"))
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: TOOL.into(),
            description: "render a web page (`url`, e.g. a local dev server) or a local HTML file (`path`) in a headless \
                          browser and look at it: the image comes back to you with the page title, the amount of visible \
                          text, JavaScript console errors and failed requests"
                .into(),
            args_schema: args_schema(),
            side_effect: SideEffect::ReadOnly,
            observe: true,
        }]
    }

    fn rewrites_chains(&self) -> bool {
        false
    }

    async fn run_tool(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        workspace: &Path,
    ) -> Result<ToolOutput> {
        if tool != TOOL {
            bail!("extension {TOOL} has no tool {tool}");
        }
        self.run(args, workspace).await
    }
}

const SYSTEM_PROMPT: &str = "\
Use `screenshot` to see what you built: a page, a component, a chart. Take one after writing or changing anything \
visual, before `finish`, because a page can be valid HTML and still render blank or broken. Give `path` for a local \
HTML file or `url` for a running server (`http://localhost:3000`); `full_page: true` captures the whole page, \
otherwise the first screen at `width` x `height` (default 1440x900). The result lists `console errors: N` and \
`failed requests: N` with the details, so `{\"contains\": [\"console errors: 0\", \"failed requests: 0\"]}` checks \
the page loaded cleanly. The image only reaches you when the chain ends, so make the screenshot the last step when \
you need to look at it before deciding what to do next.";

fn args_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "url": {"type": "string", "description": "http(s) or file URL to load"},
            "path": {"type": "string", "description": "local HTML file, relative to the workspace"},
            "width": {"type": "integer", "description": "viewport width in CSS pixels (default 1440)"},
            "height": {"type": "integer", "description": "viewport height (default 900)"},
            "full_page": {"type": "boolean", "description": "capture the whole page, not just the first screen"},
            "wait_ms": {"type": "integer", "description": "extra wait after the page settles, for animations"},
            "timeout_secs": {"type": "integer", "description": "limit for the whole capture (default 45)"}
        }
    })
}

/// The step's arguments, checked.
#[derive(Debug, Clone, PartialEq)]
struct Args {
    url: String,
    /// What the model asked for, for the report.
    target: String,
    width: u32,
    height: u32,
    full_page: bool,
    wait_ms: u64,
    timeout_secs: u64,
}

impl Args {
    fn parse(args: &Map<String, Value>, workspace: &Path) -> Result<Args> {
        let s = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let n = |k: &str| -> Result<Option<u64>> {
            match args.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => v
                    .as_u64()
                    .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
                    .map(Some)
                    .ok_or_else(|| anyhow!("`{k}` must be a positive number")),
            }
        };
        let (url, target) = match (s("url"), s("path")) {
            (Some(_), Some(_)) => bail!("give `url` or `path`, not both"),
            (None, None) => {
                bail!("`screenshot` needs `url` (http://...) or `path` (a local HTML file)")
            }
            (Some(u), None) => (web_url(u, workspace)?, u.to_owned()),
            (None, Some(p)) => (file_url(p, workspace)?, p.to_owned()),
        };
        let clamp = |v: Option<u64>, d: u32, lo: u32, hi: u32| {
            v.map_or(d, |v| v.clamp(u64::from(lo), u64::from(hi)) as u32)
        };
        Ok(Args {
            url,
            target,
            width: clamp(n("width")?, DEFAULT_WIDTH, 240, 3840),
            height: clamp(n("height")?, DEFAULT_HEIGHT, 240, 2400),
            full_page: args
                .get("full_page")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            wait_ms: n("wait_ms")?.unwrap_or(0).min(10_000),
            timeout_secs: n("timeout_secs")?
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(5, 300),
        })
    }
}

/// `localhost:3000` -> `http://localhost:3000/`; a `file:` URL or a path
/// that names a local file is resolved like `path`.
fn web_url(u: &str, workspace: &Path) -> Result<String> {
    let has_scheme = u.contains("://") || u.starts_with("file:");
    if !has_scheme && (workspace.join(u).exists() || Path::new(u).exists()) {
        return file_url(u, workspace);
    }
    let full = if has_scheme {
        u.to_owned()
    } else {
        format!("http://{u}")
    };
    let parsed = url::Url::parse(&full).with_context(|| format!("`{u}` is not a URL"))?;
    match parsed.scheme() {
        "http" | "https" => Ok(parsed.to_string()),
        "file" => {
            let p = parsed
                .to_file_path()
                .map_err(|_| anyhow!("`{u}` is not a local file URL"))?;
            if !p.exists() {
                bail!("no such file: {}", p.display());
            }
            Ok(parsed.to_string())
        }
        other => bail!("cannot screenshot a `{other}:` URL; use http(s), file, or `path`"),
    }
}

fn file_url(p: &str, workspace: &Path) -> Result<String> {
    let mut abs = workspace.join(p);
    if abs.is_dir() {
        abs = abs.join("index.html");
    }
    if !abs.is_file() {
        bail!("no such file: {p} (paths are relative to the workspace)");
    }
    url::Url::from_file_path(&abs)
        .map(|u| u.to_string())
        .map_err(|_| anyhow!("cannot make a file URL from {}", abs.display()))
}

/// Saves under [`SCREENSHOT_DIR`]; returns the workspace-relative path.
fn save_png(workspace: &Path, png: &[u8]) -> Result<String> {
    let dir = workspace.join(SCREENSHOT_DIR);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut name = format!("shot-{stamp}.png");
    let mut n = 1;
    while dir.join(&name).exists() {
        n += 1;
        name = format!("shot-{stamp}-{n}.png");
    }
    std::fs::write(dir.join(&name), png)
        .with_context(|| format!("writing {}", dir.join(&name).display()))?;
    Ok(format!("{SCREENSHOT_DIR}/{name}"))
}

/// The text that comes back with the images.
fn report(a: &Args, s: &cdp::Shot, saved: &str) -> String {
    let mut out = Vec::new();
    let url = if s.final_url.is_empty() {
        &a.url
    } else {
        &s.final_url
    };
    out.push(format!("screenshot of {url} at {}x{}", a.width, a.height));
    out.push(format!("saved: {saved} ({}x{})", s.png_width, s.png_height));
    if !s.load_fired {
        out.push("note: the page's load event never fired; captured what was there".into());
    }
    out.push(format!("title: {:?}", s.title));
    let blank = if s.text_chars == 0 {
        " (the page may be blank)"
    } else {
        ""
    };
    out.push(format!("visible text: {} characters{blank}", s.text_chars));
    let images = s.tiles.len();
    let shown = match (a.full_page, s.screens) {
        (_, 0 | 1) => format!("page height: {} px (one screen)", s.page_height),
        (false, n) => format!(
            "page height: {} px ({n} screens; the first is attached, `full_page: true` for the rest)",
            s.page_height
        ),
        (true, n) if images < n => format!(
            "page height: {} px ({n} screens; the first {images} are attached, the full page is in the saved PNG)",
            s.page_height
        ),
        (true, n) => format!(
            "page height: {} px ({n} screens, all attached)",
            s.page_height
        ),
    };
    out.push(shown);
    out.push(format!(
        "console errors: {}",
        s.console_errors.iter().filter(|l| *l != "...").count()
    ));
    out.extend(s.console_errors.iter().map(|l| format!("  {l}")));
    out.push(format!(
        "failed requests: {}",
        s.failed_requests.iter().filter(|l| *l != "...").count()
    ));
    out.extend(s.failed_requests.iter().map(|l| format!("  {l}")));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn spec_advertises_a_read_only_observe_step() {
        let t = ScreenshotTool::with_browser(Err("none".into()));
        let spec = &t.tools()[0];
        assert_eq!(spec.name, "screenshot");
        assert_eq!(spec.side_effect, SideEffect::ReadOnly);
        assert!(spec.observe);
        assert!(!t.rewrites_chains());
        let prompt = t.system_prompt().unwrap();
        assert!(prompt.contains("console errors: 0"));
        assert!(prompt.contains("Right now `screenshot` steps fail: none."));
    }

    #[tokio::test]
    async fn no_browser_is_a_clear_error() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("index.html"), "<h1>hi</h1>").unwrap();
        let why = find::find_in(None, None, &[], None).unwrap_err();
        let t = ScreenshotTool::with_browser(Err(why));
        let err = t
            .run_tool(
                "screenshot",
                &args(json!({"path": "index.html"})),
                ws.path(),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no Chromium-based browser found"), "{err}");
        assert!(err.contains("[browser] path"), "{err}");
    }

    #[test]
    fn args_resolve_paths_and_urls() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir(ws.path().join("site")).unwrap();
        std::fs::write(ws.path().join("site/index.html"), "<h1>hi</h1>").unwrap();

        let a = Args::parse(&args(json!({"path": "site/index.html"})), ws.path()).unwrap();
        assert!(a.url.starts_with("file:///"), "{}", a.url);
        assert!(a.url.ends_with("/site/index.html"), "{}", a.url);
        assert_eq!(
            (a.width, a.height, a.full_page, a.timeout_secs),
            (1440, 900, false, 45)
        );

        // A directory means its index.html.
        let d = Args::parse(&args(json!({"path": "site"})), ws.path()).unwrap();
        assert_eq!(d.url, a.url);

        let u = Args::parse(
            &args(
                json!({"url": "localhost:3000", "width": 99999, "height": 10, "full_page": true}),
            ),
            ws.path(),
        )
        .unwrap();
        assert_eq!(u.url, "http://localhost:3000/");
        assert_eq!((u.width, u.height, u.full_page), (3840, 240, true));
        assert_eq!(
            Args::parse(
                &args(json!({"url": "https://example.com/a?b=1"})),
                ws.path()
            )
            .unwrap()
            .url,
            "https://example.com/a?b=1"
        );
        // A bare file name given as `url` still works.
        assert_eq!(
            Args::parse(&args(json!({"url": "site/index.html"})), ws.path())
                .unwrap()
                .url,
            a.url
        );

        let err = |v: Value| Args::parse(&args(v), ws.path()).unwrap_err().to_string();
        assert!(err(json!({})).contains("needs `url`"));
        assert!(err(json!({"url": "http://x", "path": "y"})).contains("not both"));
        assert!(err(json!({"path": "missing.html"})).contains("no such file: missing.html"));
        assert!(err(json!({"url": "ftp://x/y"})).contains("`ftp:` URL"));
        assert!(err(json!({"path": "site", "width": "wide"})).contains("`width` must be"));
    }

    #[test]
    fn report_lists_diagnostics_for_predicates() {
        let a = Args::parse(
            &args(json!({"url": "http://localhost:3000", "full_page": true})),
            Path::new("."),
        )
        .unwrap();
        let shot = cdp::Shot {
            png_width: 1440,
            png_height: 5400,
            tiles: vec![
                cdp::Tile {
                    data: String::new(),
                    width: 1280,
                    height: 800
                };
                4
            ],
            screens: 6,
            page_height: 5400,
            title: "Acme".into(),
            final_url: "http://localhost:3000/".into(),
            text_chars: 0,
            load_fired: true,
            console_errors: vec!["uncaught TypeError: x is not a function (app.js:12)".into()],
            ..cdp::Shot::default()
        };
        let r = report(&a, &shot, ".prometheus/screenshots/shot-1.png");
        assert_eq!(
            r,
            "screenshot of http://localhost:3000/ at 1440x900\n\
             saved: .prometheus/screenshots/shot-1.png (1440x5400)\n\
             title: \"Acme\"\n\
             visible text: 0 characters (the page may be blank)\n\
             page height: 5400 px (6 screens; the first 4 are attached, the full page is in the saved PNG)\n\
             console errors: 1\n  uncaught TypeError: x is not a function (app.js:12)\n\
             failed requests: 0"
        );
    }

    #[test]
    fn saved_names_never_collide() {
        let ws = tempfile::tempdir().unwrap();
        let a = save_png(ws.path(), b"png").unwrap();
        let b = save_png(ws.path(), b"png").unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with(".prometheus/screenshots/shot-") && a.ends_with(".png"));
        assert!(ws.path().join(&b).is_file());
    }

    /// Needs Chrome, Chromium, Edge or Brave:
    /// `cargo test -p prometheus-browser -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn real_browser_screenshots_a_local_file() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join("index.html"),
            "<!doctype html><title>Hello</title><body style='margin:0;background:#c33'>\
             <h1 style='color:white'>Hello, screenshot</h1><div style='height:2500px'></div>\
             <img src='missing.png'><script>console.error('boom'); undefinedFn();</script></body>",
        )
        .unwrap();
        let t = ScreenshotTool::new(&BrowserConfig::default());
        let out = t
            .run(
                &args(
                    json!({"path": "index.html", "full_page": true, "width": 800, "height": 600}),
                ),
                ws.path(),
            )
            .await
            .unwrap();
        println!("{}", out.output);
        assert!(out.output.contains("title: \"Hello\""), "{}", out.output);
        assert!(out.output.contains("console errors: 2"), "{}", out.output);
        assert!(out.output.contains("console.error: boom"), "{}", out.output);
        assert!(out.output.contains("undefinedFn"), "{}", out.output);
        assert!(out.output.contains("failed requests: 1"), "{}", out.output);
        assert!(out.output.contains("missing.png"), "{}", out.output);
        assert_eq!(
            out.images.len(),
            4,
            "800x600 page of ~2600px is 5 screens, 4 attached"
        );
        assert_eq!((out.images[0].width, out.images[0].height), (800, 600));
        let jpeg = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            &out.images[0].data,
        )
        .unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "a JPEG");
        let saved = ws.path().join(out.images[0].path.as_deref().unwrap());
        let png = std::fs::read(saved).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        assert!(png.len() < 2_000_000);
    }
}
