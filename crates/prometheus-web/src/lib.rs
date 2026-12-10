//! Built-in web steps, offered to the model as extension tools:
//!
//! - `fetch`: HTTP GET a URL (redirects followed, timeout, size cap) and
//!   return it as readable markdown (HTML) or as is (JSON, text). A long
//!   page shows its first lines; the whole text is saved under
//!   `<ws>/.prometheus/logs/web/` for `read` with `lines`.
//! - `search`: top results (title, URL, snippet) from a search API the user
//!   configured (Brave Search, Tavily, SearXNG); without one the step fails
//!   and says how to set one up.
//!
//! Both are read-only and observe steps: their output comes back to the
//! model when the chain ends.

pub mod fetch;
pub mod html;
pub mod search;

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use prometheus_protocol::{Extension, LineRange, SideEffect, ToolOutput, ToolSpec};
use serde_json::{Map, Value, json};

pub use search::{Backend, Provider, SearchOptions};

pub const FETCH: &str = "fetch";
pub const SEARCH: &str = "search";

/// Settings for the web steps.
#[derive(Debug, Clone)]
pub struct WebConfig {
    /// Whole-request limit (connect, redirects, body).
    pub timeout: Duration,
    /// Body bytes read at most; the rest is cut.
    pub max_bytes: usize,
    /// Lines of a page shown when the step names no `lines`.
    pub window_lines: usize,
    /// Characters shown at most (long lines, minified text).
    pub window_chars: usize,
    /// The search backend, or why there is none and how to set one up.
    pub search: Result<Backend, String>,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            max_bytes: 5 * 1024 * 1024,
            window_lines: 250,
            window_chars: 20_000,
            search: Err(search::HOW_TO_ENABLE.to_owned()),
        }
    }
}

/// Lines a step may ask for with `lines` at once.
const RANGE_MAX_LINES: usize = 1000;
/// Characters shown at most for an explicit `lines` range.
const RANGE_MAX_CHARS: usize = 60_000;
const MAX_RESULTS: usize = 10;
const DEFAULT_RESULTS: usize = 5;

/// The `fetch` and `search` tools.
pub struct WebExtension {
    cfg: WebConfig,
    client: reqwest::Client,
    tools: Vec<&'static str>,
}

impl WebExtension {
    pub fn new(cfg: WebConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(cfg.timeout)
            .connect_timeout(cfg.timeout.min(Duration::from_secs(15)))
            .redirect(reqwest::redirect::Policy::limited(10))
            .user_agent(concat!(
                "Mozilla/5.0 (compatible; prometheus-agent/",
                env!("CARGO_PKG_VERSION"),
                "; +https://github.com/prometheus-agent/prometheus)"
            ))
            .build()
            .context("building the HTTP client")?;
        Ok(Self {
            cfg,
            client,
            tools: vec![FETCH, SEARCH],
        })
    }

    /// Leave a tool out (a plugin already provides one by that name).
    pub fn without(mut self, tool: &str) -> Self {
        self.tools.retain(|t| *t != tool);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    async fn fetch(&self, args: &Map<String, Value>, workspace: &Path) -> Result<ToolOutput> {
        let raw = args
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("`fetch` needs a string `url`"))?;
        let url = fetch::parse_url(raw)?;
        let selector = match args.get("selector") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => bail!("`selector` must be a string"),
        };
        let range = match args.get("lines") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                serde_json::from_value::<LineRange>(v.clone())
                    .map_err(|e| anyhow!("`lines` must look like \"200-400\": {e}"))?,
            ),
        };
        let got = fetch::get(&self.client, url, self.cfg.max_bytes).await?;
        let doc = fetch::to_doc(&got, selector)?;
        let saved = save(workspace, &got, selector, &doc).ok();
        Ok(ToolOutput {
            output: fetch_output(&got, &doc, saved.as_deref(), range, &self.cfg),
            exit_code: None,
        })
    }

    async fn search(&self, args: &Map<String, Value>) -> Result<ToolOutput> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .ok_or_else(|| anyhow!("`search` needs a non-empty string `query`"))?;
        let backend = self.cfg.search.as_ref().map_err(|why| anyhow!("{why}"))?;
        let count = args
            .get("count")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, MAX_RESULTS))
            .unwrap_or(DEFAULT_RESULTS);
        let hits = search::search(&self.client, backend, query, count).await?;
        Ok(ToolOutput {
            output: search::render(query, backend.provider, &hits),
            exit_code: None,
        })
    }
}

#[async_trait]
impl Extension for WebExtension {
    fn name(&self) -> &str {
        "web"
    }

    fn tools(&self) -> Vec<ToolSpec> {
        let mut specs = Vec::new();
        if self.tools.contains(&FETCH) {
            specs.push(ToolSpec {
                name: FETCH.into(),
                description: "HTTP GET a URL and return it as readable markdown (scripts, styles and navigation \
                    dropped; headings, code blocks, tables and links kept); JSON and plain text come back as they \
                    are. A long page shows its first lines and saves the whole text under .prometheus/logs/web/."
                    .into(),
                args_schema: json!({
                    "type": "object",
                    "properties": {
                        "url": {"type": "string", "description": "http(s) URL"},
                        "selector": {"type": "string", "description": "CSS selector keeping part of an HTML page, e.g. `#installation`"},
                        "lines": {"type": "string", "description": "line range of the converted text, e.g. 250-500"}
                    },
                    "required": ["url"]
                }),
                side_effect: SideEffect::ReadOnly,
                observe: true,
            });
        }
        if self.tools.contains(&SEARCH) {
            let description = match &self.cfg.search {
                Ok(b) => format!(
                    "Search the web ({}) and return the title, URL and snippet of the top results (`count`, default {DEFAULT_RESULTS}, at most {MAX_RESULTS}).",
                    b.provider.name()
                ),
                Err(_) => "Web search is not configured in this session, so this step fails; fetch a URL you know instead.".into(),
            };
            specs.push(ToolSpec {
                name: SEARCH.into(),
                description,
                args_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "search terms"},
                        "count": {"type": "integer", "description": "results to return, 1-10"}
                    },
                    "required": ["query"]
                }),
                side_effect: SideEffect::ReadOnly,
                observe: true,
            });
        }
        specs
    }

    /// Never rewrites chains, so steps may start while the model writes.
    fn rewrites_chains(&self) -> bool {
        false
    }

    async fn run_tool(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        workspace: &Path,
    ) -> Result<ToolOutput> {
        match tool {
            FETCH if self.tools.contains(&FETCH) => self.fetch(args, workspace).await,
            SEARCH if self.tools.contains(&SEARCH) => self.search(args).await,
            _ => bail!("extension web has no tool {tool}"),
        }
    }
}

/// Save the converted text to `.prometheus/logs/web/<host>-<hash>.<ext>`
/// and return the workspace-relative path. The logs directory ignores
/// itself, as the executor's step logs do.
fn save(
    workspace: &Path,
    got: &fetch::Fetched,
    selector: Option<&str>,
    doc: &fetch::Doc,
) -> std::io::Result<String> {
    let logs = workspace.join(".prometheus").join("logs");
    let dir = logs.join("web");
    std::fs::create_dir_all(&dir)?;
    let ignore = logs.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(&ignore, "*\n")?;
    }
    let host: String = got
        .final_url
        .host_str()
        .unwrap_or("page")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let key = format!("{}\n{}", got.final_url, selector.unwrap_or(""));
    let name = format!(
        "{host}-{:08x}.{}",
        fnv1a(key.as_bytes()) as u32,
        doc.kind.extension()
    );
    std::fs::write(dir.join(&name), &doc.text)?;
    Ok(format!(".prometheus/logs/web/{name}"))
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The step output: a short header, then the shown lines.
fn fetch_output(
    got: &fetch::Fetched,
    doc: &fetch::Doc,
    saved: Option<&str>,
    range: Option<LineRange>,
    cfg: &WebConfig,
) -> String {
    let lines: Vec<&str> = doc.text.lines().collect();
    let total = lines.len();
    let mut head = format!(
        "fetched {} ({} {}",
        got.final_url,
        got.status,
        kind_label(got, doc)
    );
    head.push_str(&format!(", {}", size(got.body.len())));
    if got.cut {
        head.push_str(&format!(", body cut at {}", size(got.body.len())));
    }
    if got.final_url != got.requested {
        head.push_str(&format!(", redirected from {}", got.requested));
    }
    head.push(')');
    if let Some(t) = &doc.title {
        head.push_str(&format!("\ntitle: {t}"));
    }
    if total == 0 {
        head.push_str("\n\n(no readable text; the page may need JavaScript)");
        return head;
    }
    let (start, want_end, max_chars) = match range {
        Some(r) => {
            let start = r.start as usize;
            let end = (r.end as usize).min(start + RANGE_MAX_LINES - 1);
            (start, end, RANGE_MAX_CHARS)
        }
        None => (1, cfg.window_lines, cfg.window_chars),
    };
    if start > total {
        head.push_str(&format!(
            "\n\n(the text has {total} lines; nothing at line {start})"
        ));
        return head;
    }
    let want_end = want_end.min(total);
    let mut shown = String::new();
    let mut end = start - 1;
    for (i, l) in lines[start - 1..want_end].iter().enumerate() {
        let room = max_chars.saturating_sub(shown.len());
        if l.len() + 1 > room {
            if i == 0 {
                let cut: String = l.chars().take(max_chars).collect();
                shown.push_str(&cut);
                shown.push_str("…\n");
                end = start;
            }
            break;
        }
        shown.push_str(l);
        shown.push('\n');
        end = start + i;
    }
    let whole = start == 1 && end == total;
    match (saved, whole) {
        (Some(p), true) => head.push_str(&format!("\nsaved: {p} ({total} lines)")),
        (Some(p), false) => head.push_str(&format!(
            "\nshowing lines {start}-{end} of {total}; the whole text is in {p}: read it with \"lines\", or fetch again with \"lines\" or \"selector\""
        )),
        (None, false) => {
            head.push_str(&format!("\nshowing lines {start}-{end} of {total}; fetch again with \"lines\" for more"))
        }
        (None, true) => {}
    }
    format!("{head}\n\n{}", shown.trim_end())
}

fn kind_label(got: &fetch::Fetched, doc: &fetch::Doc) -> String {
    let mime = got
        .content_type
        .as_deref()
        .and_then(|c| c.split(';').next())
        .map(str::trim)
        .filter(|m| !m.is_empty());
    match (mime, doc.kind) {
        (Some(m), fetch::Kind::Html) => format!("{m} as markdown"),
        (Some(m), _) => m.to_owned(),
        (None, fetch::Kind::Html) => "html as markdown".into(),
        (None, fetch::Kind::Json) => "json".into(),
        (None, fetch::Kind::Text) => "text".into(),
    }
}

fn size(n: usize) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{} KB", n / 1024)
    } else {
        format!("{n} bytes")
    }
}

#[cfg(test)]
mod tests;
