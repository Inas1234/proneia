//! `anthropic:<model>`: the Claude Messages API with an API key, over raw
//! HTTP + SSE (tier Tool).
//!
//! * One tool, `run_chain`, whose input schema is the chain schema, with
//!   `tool_choice: auto` so the model can also answer in prose (to ask the
//!   user something). `eager_input_streaming` is on, so the chain JSON is
//!   parsed strictly here and a cut-off chain is reported, never run.
//! * `ChainCall` / `ChainResult` map to `tool_use` / `tool_result`. A missing
//!   `call_id` gets a stable synthetic id derived from the message's position.
//! * The adapter remembers each reply's full content (thinking blocks with
//!   signatures, text before the tool call, fallback markers) and replays it
//!   verbatim, so history stays byte-identical for prompt caching and
//!   preserved thinking. If an earlier message is edited (e.g. observation
//!   masking), thinking after the edit is dropped, because the API rejects
//!   thinking blocks bound to a different history.
//! * Prompt caching: a breakpoint on the system block (tools render before it,
//!   so both are cached) and a rolling breakpoint on the last message.
//! * Usage includes cache reads and writes; cost comes from [`price_for`],
//!   overridable with the `price_*` fields of the provider config.
//! * Web search: on current models against the Anthropic API, the request
//!   also carries the server-side `web_search` tool (the basic version on
//!   subscription tokens, see [`WEB_SEARCH_TOOL_BASIC`]), so the model can look
//!   things up within the call before it writes the chain. Its
//!   `server_tool_use` / `web_search_tool_result` blocks are replayed like
//!   the rest of the reply; a `pause_turn` (the server's search loop hit its
//!   limit) is resumed by sending the paused reply back. Searches are costed
//!   at [`WEB_SEARCH_USD`] each. `web_search = false` in the provider config
//!   turns it off.

use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use proneia_protocol::config::ProviderConfig;
use proneia_protocol::schema::{RUN_CHAIN_DESCRIPTION, RUN_CHAIN_TOOL};
use proneia_protocol::{
    Image, Message, MessageContent, ModelAdapter, ModelError, ModelOutput, ModelRequest, ModelResponse,
    Role, StreamSink, Tier, Usage,
};
use proneia_protocol::config::ThinkingEffort;
use serde_json::{Value, json};

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const API_VERSION: &str = "2026-10-21";
/// Claude Code identity required for subscription (OAuth) tokens, as in pi.
const CC_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const CC_VERSION: &str = "2.1.322";
const OAUTH_BETAS: [&str; 2] = ["claude-code-20250219", "oauth-2025-04-20"];
/// Server-side refusal fallback (`fallbacks: "default"`).
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// The server-side web search tool, with dynamic filtering (the server runs
/// code to filter results before they reach the model).
const WEB_SEARCH_TOOL: &str = "web_search_20260318";
/// The basic version, for subscription (OAuth) tokens: there the filtering
/// code is refused ("no more code_execution tool calls remaining"), so the
/// newer tool never returns results.
const WEB_SEARCH_TOOL_BASIC: &str = "web_search_20250305";
/// Searches the server may run in one call.
const WEB_SEARCH_MAX_USES: u32 = 8;
/// API price of one web search ($10 per 1,000).
pub const WEB_SEARCH_USD: f64 = 0.01;
/// `pause_turn` resumes per call before giving up.
const MAX_RESUMES: usize = 5;

pub fn build(model: &str, cfg: &ProviderConfig) -> anyhow::Result<Arc<dyn ModelAdapter>> {
    let key = crate::auth::resolve_api_key("anthropic", cfg);
    Ok(Arc::new(AnthropicAdapter::new(model, cfg, key)?))
}

/// `claude-oauth:<model>`: the same Messages API, with the Claude subscription
/// tokens from [`crate::claude_oauth`] instead of an API key.
pub fn build_oauth(model: &str, cfg: &ProviderConfig) -> anyhow::Result<Arc<dyn ModelAdapter>> {
    let mut a = AnthropicAdapter::new(model, cfg, None)?;
    a.oauth = true;
    // A subscription is not billed per token, but the API-rate cost is still
    // the fair way to compare runs; the UI labels it as such.
    Ok(Arc::new(a))
}

/// Per-million-token prices in USD.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prices {
    pub input: f64,
    pub cache_read: f64,
    /// 5-minute cache writes (1.25x input).
    pub cache_write: f64,
    pub output: f64,
}

impl Prices {
    fn new(input: f64, output: f64, cache_read: f64) -> Self {
        Self {
            input,
            output,
            cache_read,
            cache_write: input * 1.25,
        }
    }

    pub fn cost(&self, u: &Usage) -> f64 {
        (u.input_tokens as f64 * self.input
            + u.cached_input_tokens as f64 * self.cache_read
            + u.cache_write_tokens as f64 * self.cache_write
            + u.output_tokens as f64 * self.output)
            / 1_000_000.0
    }
}

/// First-party API list prices (Dec 2026): input, output, cache read.
/// Claude Haiku 5.5 is priced for prompts up to 100K tokens.
const PRICE_TABLE: &[(&str, f64, f64, f64)] = &[
    ("claude-fable-5-2", 8.0, 40.0, 0.20),
    ("claude-mythos-5-2", 8.0, 40.0, 0.20),
    ("claude-fable-5-1", 10.0, 50.0, 0.25),
    ("claude-mythos-5-1", 10.0, 50.0, 0.25),
    ("claude-fable-5", 10.0, 50.0, 1.00),
    ("claude-opus-5-5", 4.0, 20.0, 0.20),
    ("claude-opus-5", 5.0, 25.0, 0.50),
    ("claude-opus-4-8", 5.0, 25.0, 0.50),
    ("claude-opus-4-7", 5.0, 25.0, 0.50),
    ("claude-opus-4-6", 5.0, 25.0, 0.50),
    ("claude-sonnet-5-5", 2.0, 10.0, 0.10),
    ("claude-sonnet-5", 2.0, 10.0, 0.20),
    ("claude-sonnet-4-6", 3.0, 15.0, 0.30),
    ("claude-haiku-5-5", 0.10, 0.50, 0.01),
    ("claude-haiku-4-5", 1.0, 5.0, 0.10),
];

/// List prices for a model id (longest matching prefix), if known.
pub fn price_for(model: &str) -> Option<Prices> {
    PRICE_TABLE
        .iter()
        .filter(|(id, ..)| {
            model == *id
                || model
                    .strip_prefix(id)
                    .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
        })
        .max_by_key(|(id, ..)| id.len())
        .map(|&(_, i, o, r)| Prices::new(i, o, r))
}

/// Table prices with the config's overrides applied. A configured input
/// price also sets the cache write price (1.25x) and, unless given, the
/// cache read price (0.1x).
fn effective_prices(model: &str, cfg: &ProviderConfig) -> Option<Prices> {
    let base = price_for(model);
    let input = cfg.price_input.or(base.map(|b| b.input))?;
    let output = cfg.price_output.or(base.map(|b| b.output))?;
    let cache_read = cfg.price_cached_input.or(if cfg.price_input.is_some() {
        None
    } else {
        base.map(|b| b.cache_read)
    });
    let cache_write = if cfg.price_input.is_some() {
        input * 1.25
    } else {
        base.map_or(input * 1.25, |b| b.cache_write)
    };
    Some(Prices {
        input,
        output,
        cache_read: cache_read.unwrap_or(input * 0.1),
        cache_write,
    })
}

/// `opus`, `sonnet`, `haiku`, `fable` map to the current models.
pub fn resolve_model_alias(model: &str) -> &str {
    resolve_alias(model).unwrap_or(model)
}

/// The concrete model id behind a bare alias, or `None` if `alias` is not one.
pub fn resolve_alias(alias: &str) -> Option<&'static str> {
    match alias {
        "opus" => Some("claude-opus-5-5"),
        "sonnet" => Some("claude-sonnet-5-5"),
        "haiku" => Some("claude-haiku-5-5"),
        "fable" => Some("claude-fable-5-2"),
        _ => None,
    }
}

/// The `thinking` request field for a model and effort, or `None` to omit it
/// (the model doesn't support adaptive thinking, or effort is `off`). The
/// depth goes in `output_config.effort` ([`effort_param`]): these models
/// reject `budget_tokens`.
fn thinking_param(model: &str, effort: ThinkingEffort, _max_output_tokens: u32) -> Option<Value> {
    if !supports_adaptive_thinking(model) || effort == ThinkingEffort::Off {
        return None;
    }
    Some(json!({"type": "adaptive", "display": "summarized"}))
}

/// The `output_config.effort` level, or `None` to leave it to the model
/// (`auto`, `off`, or a model without the effort parameter). A level the
/// model doesn't take becomes the nearest one it does.
fn effort_param(model: &str, effort: ThinkingEffort) -> Option<&'static str> {
    if !supports_adaptive_thinking(model) {
        return None;
    }
    match crate::thinking::thinking_options("anthropic", model).resolve(effort) {
        ThinkingEffort::Auto | ThinkingEffort::Off => None,
        e => Some(e.label()),
    }
}

pub(crate) fn supports_adaptive_thinking(model: &str) -> bool {
    [
        "opus-4-6",
        "opus-4-7",
        "opus-4-8",
        "opus-5",
        "sonnet-4-6",
        "sonnet-5",
        "haiku-5",
        "fable",
        "mythos",
    ]
    .iter()
    .any(|p| model.contains(p))
}

/// Models that take the current server-side web search tool.
fn supports_web_search(model: &str) -> bool {
    supports_adaptive_thinking(model)
}

fn supports_refusal_fallback(model: &str) -> bool {
    model == "claude-opus-5"
        || [
            "claude-fable-5-2",
            "claude-fable-5-1",
            "claude-mythos-5-2",
            "claude-mythos-5-1",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
        ]
        .iter()
        .any(|p| model.starts_with(p))
}

fn default_context_window(model: &str) -> u32 {
    let old = ["claude-3", "-4-5", "-4-1", "-4-0", "-4-20", "haiku-4"]
        .iter()
        .any(|p| model.contains(p));
    if old { 200_000 } else { 1_000_000 }
}

/// See the module docs.
pub struct AnthropicAdapter {
    model: String,
    base_url: String,
    api_key: Option<String>,
    /// Authenticate with a Claude subscription OAuth token (Bearer) and the
    /// Claude Code identity, instead of `x-api-key`.
    oauth: bool,
    headers: BTreeMap<String, String>,
    prices: Option<Prices>,
    context_window: u32,
    thinking: ThinkingEffort,
    /// Offer the server-side `web_search` tool.
    web_search: bool,
    client: reqwest::Client,
    state: Mutex<ReplayState>,
}

#[derive(Default)]
struct ReplayState {
    /// Full assistant content per reply, keyed by tool_use id or `text:<text>`.
    raw: HashMap<String, Vec<Value>>,
    /// Fingerprints of the log sent last time, to detect edited history.
    sent: Vec<u64>,
}

impl AnthropicAdapter {
    pub fn new(model: &str, cfg: &ProviderConfig, api_key: Option<String>) -> anyhow::Result<Self> {
        let model = resolve_model_alias(model.trim()).to_string();
        anyhow::ensure!(
            !model.is_empty(),
            "anthropic needs a model, e.g. `anthropic:claude-opus-5-5`"
        );
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .build()?;
        // On by default only against Anthropic itself: a proxy or another
        // server speaking this API may not have the tool.
        let official = cfg
            .base_url
            .as_deref()
            .is_none_or(|u| u.trim_end_matches('/') == DEFAULT_BASE_URL);
        let web_search = supports_web_search(&model) && cfg.web_search.unwrap_or(official);
        Ok(Self {
            base_url: cfg
                .base_url
                .clone()
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
                .trim_end_matches('/')
                .to_string(),
            api_key: api_key.filter(|k| !k.is_empty()),
            oauth: false,
            headers: cfg.headers.clone(),
            prices: effective_prices(&model, cfg),
            context_window: cfg
                .context_window
                .unwrap_or_else(|| default_context_window(&model)),
            thinking: cfg.thinking.unwrap_or_default(),
            web_search,
            client,
            state: Mutex::new(ReplayState::default()),
            model,
        })
    }

    fn uses_fallbacks(&self) -> bool {
        supports_refusal_fallback(&self.model)
    }

    /// The request body. Also drops replayed thinking after an edit in
    /// history (or everywhere, with `strip_all_thinking`).
    fn request_body(&self, req: &ModelRequest<'_>, strip_all_thinking: bool) -> Value {
        let prints: Vec<u64> = req.log.iter().map(fingerprint).collect();
        let messages = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let edit_at = if strip_all_thinking {
                Some(0)
            } else {
                st.sent.iter().zip(&prints).position(|(a, b)| a != b)
            };
            if let Some(k) = edit_at {
                for (i, m) in req.log.iter().enumerate().skip(k) {
                    if m.role == Role::Assistant {
                        let key = replay_key(i, &m.content);
                        if let Some(raw) = st.raw.get_mut(&key) {
                            raw.retain(|b| {
                                !matches!(
                                    b["type"].as_str(),
                                    Some("thinking" | "redacted_thinking")
                                )
                            });
                        }
                    }
                }
            }
            st.sent = prints;
            convert_log(req.log, &st.raw)
        };

        let mut body = json!({
            "model": self.model,
            "max_tokens": req.max_output_tokens,
            "stream": true,
            "messages": messages,
            "tools": [{
                "name": RUN_CHAIN_TOOL,
                "description": RUN_CHAIN_DESCRIPTION,
                "input_schema": req.chain_schema,
                "eager_input_streaming": true,
            }],
            "tool_choice": {"type": "auto"},
        });
        if self.web_search && !req.chain_schema.is_null() {
            body["tools"].as_array_mut().expect("tools").push(json!({
                "type": if self.oauth { WEB_SEARCH_TOOL_BASIC } else { WEB_SEARCH_TOOL },
                "name": "web_search",
                "max_uses": WEB_SEARCH_MAX_USES,
            }));
        }
        if req.chain_schema.is_null() {
            // A plain-text side call (e.g. parallel generation): no tool.
            if let Some(o) = body.as_object_mut() {
                o.remove("tools");
                o.remove("tool_choice");
            }
        }
        let mut system = Vec::new();
        if self.oauth {
            // Subscription tokens are only accepted for Claude Code identity.
            system.push(json!({"type": "text", "text": CC_SYSTEM, "cache_control": {"type": "ephemeral"}}));
        }
        if !req.system.trim().is_empty() {
            system.push(json!({"type": "text", "text": req.system, "cache_control": {"type": "ephemeral"}}));
        }
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        if let Some(t) = thinking_param(&self.model, self.thinking, req.max_output_tokens) {
            body["thinking"] = t;
        }
        if let Some(e) = effort_param(&self.model, self.thinking) {
            body["output_config"]["effort"] = json!(e);
        }
        if self.uses_fallbacks() {
            body["fallbacks"] = json!("default");
        }
        body
    }

    async fn send(&self, body: &Value, sink: &dyn StreamSink) -> Result<StreamOutcome, ModelError> {
        let mut rb = self
            .client
            .post(format!("{}/v1/messages", self.base_url))
            .header("anthropic-version", API_VERSION)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream");
        let mut betas: Vec<String> = Vec::new();
        if self.oauth {
            let token = crate::claude_oauth::access_token()
                .await
                .map_err(|e| ModelError::Auth(format!("{e:#}")))?;
            rb = rb
                .header("authorization", format!("Bearer {token}"))
                .header("user-agent", format!("claude-cli/{CC_VERSION}"))
                .header("x-app", "cli")
                .header("anthropic-dangerous-direct-browser-access", "true");
            betas.extend(OAUTH_BETAS.iter().map(|b| b.to_string()));
        } else {
            let key = self.api_key.as_deref().ok_or_else(|| {
                ModelError::Auth(
                    "no Anthropic API key: set ANTHROPIC_API_KEY (or `api_key_env` in [providers.anthropic]) \
or run `proneia login anthropic`"
                        .into(),
                )
            })?;
            rb = rb.header("x-api-key", key);
        }
        if self.uses_fallbacks() {
            betas.push(FALLBACK_BETA.into());
        }
        for (k, v) in &self.headers {
            if k.eq_ignore_ascii_case("anthropic-beta") {
                betas.extend(
                    v.split(',')
                        .map(|b| b.trim().to_string())
                        .filter(|b| !b.is_empty()),
                );
            } else {
                rb = rb.header(k, v);
            }
        }
        betas.dedup();
        if !betas.is_empty() {
            rb = rb.header("anthropic-beta", betas.join(","));
        }
        let resp = rb
            .json(body)
            .send()
            .await
            .map_err(|e| ModelError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        if status != 200 {
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<f64>().ok())
                .map(|s| s.max(0.0).ceil() as u64);
            let text = resp.text().await.unwrap_or_default();
            return Err(http_error(status, retry_after, &text));
        }
        let limits = crate::limits::from_headers(resp.headers());
        if !limits.is_empty() {
            sink.usage_limits(&limits);
        }
        let mut stream = resp.bytes_stream();
        let mut parser = SseParser::default();
        let mut acc = StreamAccumulator::default();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| ModelError::Network(e.to_string()))?;
            for (event, data) in parser.push(&chunk) {
                acc.handle(&event, &data, sink)?;
            }
            if acc.done {
                break;
            }
        }
        if !acc.done {
            return Err(ModelError::Network(
                "the response stream ended early".into(),
            ));
        }
        acc.finish()
    }
}

#[async_trait]
impl ModelAdapter for AnthropicAdapter {
    fn id(&self) -> String {
        format!("anthropic:{}", self.model)
    }

    fn resolved_model(&self) -> Option<String> {
        Some(self.model.clone())
    }

    fn tier(&self) -> Tier {
        Tier::Tool
    }

    fn supports_prompt_cache(&self) -> bool {
        true
    }

    fn context_window(&self) -> u32 {
        self.context_window
    }

    /// Current models take up to 128K output tokens when streamed (every
    /// request here streams). Start at 64K: thinking counts against the same
    /// limit, and a chain that writes a whole file needs the room.
    fn default_output_tokens(&self) -> u32 {
        if supports_adaptive_thinking(&self.model) { 64_000 } else { 16_000 }
    }

    fn max_output_tokens(&self) -> u32 {
        if supports_adaptive_thinking(&self.model) { 128_000 } else { 16_000 }
    }

    fn web_search(&self) -> bool {
        self.web_search
    }

    async fn complete(
        &self,
        req: ModelRequest<'_>,
        sink: &dyn StreamSink,
    ) -> Result<ModelResponse, ModelError> {
        let mut body = self.request_body(&req, false);
        let mut out = match self.send(&body, sink).await {
            Err(ModelError::Other(msg)) if is_thinking_binding_error(&msg) => {
                tracing::warn!("replayed thinking was rejected; retrying without it: {msg}");
                body = self.request_body(&req, true);
                self.send(&body, sink).await?
            }
            // The API found the request itself invalid. Whatever the cause,
            // try once more with the parts most likely to upset it taken out
            // (images, replayed thinking) rather than end the task.
            Err(ModelError::Other(msg)) if is_invalid_request(&msg) => {
                tracing::warn!("the request was rejected; retrying without images and thinking: {msg}");
                body = self.request_body(&req, true);
                strip_images(&mut body);
                self.send(&body, sink).await.map_err(|e| match e {
                    ModelError::Other(again) => ModelError::Other(format!(
                        "{again} (the same request without images and replayed thinking was rejected too; \
                         first error: {msg})"
                    )),
                    e => e,
                })?
            }
            other => other?,
        };
        // The server's tool loop (web search) paused: send the reply so far
        // back as the last assistant message, unchanged, and it carries on.
        let mut usage = out.usage.clone();
        let mut searches = out.searches;
        let mut paused: Vec<Value> = Vec::new();
        let mut resumes = 0;
        while out.stop_reason.as_deref() == Some("pause_turn") {
            if resumes == MAX_RESUMES {
                return Err(ModelError::BadResponse(format!(
                    "the reply was still paused after {MAX_RESUMES} resumes of its web searches"
                )));
            }
            resumes += 1;
            paused.append(&mut out.raw);
            let mut resumed = body.clone();
            resumed["messages"]
                .as_array_mut()
                .expect("messages")
                .push(json!({"role": "assistant", "content": paused}));
            out = self.send(&resumed, sink).await?;
            add_usage(&mut usage, &out.usage);
            searches += out.searches;
        }
        if !paused.is_empty() {
            paused.append(&mut out.raw);
            out.raw = paused;
        }
        out.output = match out.output {
            ModelOutput::Text { text } if text.trim().is_empty() => {
                return Err(ModelError::BadResponse(format!(
                    "empty response (stop_reason: {:?})",
                    out.stop_reason
                )));
            }
            o => o,
        };
        usage.cost_usd = self
            .prices
            .map(|p| p.cost(&usage) + searches as f64 * WEB_SEARCH_USD);
        let key = match &out.output {
            ModelOutput::ToolCall { call_id, .. } => call_id.clone(),
            ModelOutput::Text { text } => text_key(text),
        };
        if !out.raw.is_empty() {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .raw
                .insert(key, out.raw);
        }
        Ok(ModelResponse {
            output: out.output,
            usage,
            stop_reason: out.stop_reason,
        })
    }
}

/// An HTTP 400 that is not about the context window (that one is
/// [`ModelError::ContextOverflow`] and handled by the agent).
fn is_invalid_request(msg: &str) -> bool {
    msg.starts_with("HTTP 400")
}

/// Replace every image in the request with a short note, inside tool
/// results too.
fn strip_images(body: &mut Value) {
    fn note(b: &mut Value) {
        if b["type"] == "image" {
            *b = json!({"type": "text", "text": "[image left out: the API rejected the request that carried it]"});
        }
    }
    let Some(msgs) = body["messages"].as_array_mut() else { return };
    for m in msgs {
        let Some(blocks) = m["content"].as_array_mut() else { continue };
        for b in blocks {
            note(b);
            if let Some(inner) = b["content"].as_array_mut() {
                inner.iter_mut().for_each(note);
            }
        }
    }
}

fn is_thinking_binding_error(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("thinking")
        && (m.contains("signature") || m.contains("bound to a different conversation"))
}

// ---------------------------------------------------------------------------
// Log -> Messages API
// ---------------------------------------------------------------------------

fn fingerprint(m: &Message) -> u64 {
    let mut h = DefaultHasher::new();
    serde_json::to_string(m).unwrap_or_default().hash(&mut h);
    h.finish()
}

fn text_key(text: &str) -> String {
    format!("text:{text}")
}

/// Synthetic tool_use id for a `ChainCall` without one: stable because the
/// log is append-only.
pub fn synthetic_call_id(index: usize) -> String {
    format!("toolu_pm_{index:04}")
}

fn replay_key(index: usize, content: &MessageContent) -> String {
    match content {
        MessageContent::ChainCall { call_id, .. } => {
            call_id.clone().unwrap_or_else(|| synthetic_call_id(index))
        }
        MessageContent::Text { text } => text_key(text),
        MessageContent::ChainResult { text, .. } => text_key(text),
    }
}

fn text_block(text: &str) -> Option<Value> {
    (!text.trim().is_empty()).then(|| json!({"type": "text", "text": text}))
}

fn tool_result(id: &str, text: &str, is_error: bool) -> Value {
    let text = if text.trim().is_empty() {
        "(no output)"
    } else {
        text
    };
    let mut b = json!({"type": "tool_result", "tool_use_id": id, "content": text});
    if is_error {
        b["is_error"] = json!(true);
    }
    b
}

/// The blocks for a chain result. With images, a clean result carries them
/// inside the `tool_result` (a text block, then the images). An error result
/// may hold only text (the API rejects anything else when `is_error` is
/// set), so its images follow it in the same message.
fn tool_result_with(id: &str, text: &str, is_error: bool, images: &[Image]) -> Vec<Value> {
    if images.is_empty() {
        return vec![tool_result(id, text, is_error)];
    }
    if is_error {
        let n = images.len();
        let note = format!(
            "{text}\n[{n} image{} from this chain follow{} this result]",
            if n == 1 { "" } else { "s" },
            if n == 1 { "s" } else { "" }
        );
        let mut out = vec![tool_result(id, &note, true)];
        out.extend(images.iter().map(image_block));
        return out;
    }
    let mut blocks = vec![json!({"type": "text", "text": if text.trim().is_empty() { "(no output)" } else { text }})];
    blocks.extend(images.iter().map(image_block));
    vec![json!({"type": "tool_result", "tool_use_id": id, "content": blocks})]
}

fn image_block(img: &Image) -> Value {
    json!({
        "type": "image",
        "source": {"type": "base64", "media_type": img.media_type, "data": img.data},
    })
}

/// Converts the log to Messages API `messages`: consecutive messages of one
/// role are merged, every tool_use is answered in the next user message
/// (with a placeholder if the log has no result), and replayed assistant
/// content is used when it still matches.
fn convert_log(log: &[Message], raw: &HashMap<String, Vec<Value>>) -> Vec<Value> {
    let mut msgs: Vec<(Role, Vec<Value>)> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for (i, m) in log.iter().enumerate() {
        let blocks: Vec<Value> = match (m.role, &m.content) {
            (Role::Assistant, MessageContent::ChainCall { call_id, input }) => {
                let id = call_id.clone().unwrap_or_else(|| synthetic_call_id(i));
                pending.push(id.clone());
                let replay = raw.get(&id).filter(|blocks| {
                    blocks.iter().any(|b| {
                        b["type"] == "tool_use" && b["id"] == id.as_str() && b["input"] == *input
                    })
                });
                match replay {
                    Some(blocks) => blocks.clone(),
                    None => vec![
                        json!({"type": "tool_use", "id": id, "name": RUN_CHAIN_TOOL, "input": input}),
                    ],
                }
            }
            (Role::Assistant, MessageContent::Text { text }) => match raw.get(&text_key(text)) {
                Some(blocks) => blocks.clone(),
                None => text_block(text).into_iter().collect(),
            },
            (
                _,
                MessageContent::ChainResult {
                    call_id,
                    text,
                    is_error,
                    images,
                },
            ) if m.role == Role::User => {
                let id = call_id
                    .clone()
                    .filter(|id| pending.contains(id))
                    .or_else(|| pending.first().cloned());
                match id {
                    Some(id) => {
                        pending.retain(|p| *p != id);
                        tool_result_with(&id, text, *is_error, images)
                    }
                    None => text_block(&format!("[chain result]\n{text}"))
                        .into_iter()
                        .chain(images.iter().map(image_block))
                        .collect(),
                }
            }
            (_, c) => text_block(&match c {
                MessageContent::Text { text } | MessageContent::ChainResult { text, .. } => {
                    text.clone()
                }
                MessageContent::ChainCall { input, .. } => input.to_string(),
            })
            .into_iter()
            .collect(),
        };
        if blocks.is_empty() {
            continue;
        }
        if m.role == Role::Assistant && msgs.last().is_none_or(|(r, _)| *r != Role::Assistant) {
            pending.retain(|id| blocks.iter().any(|b| b["id"] == id.as_str()));
        }
        match msgs.last_mut() {
            Some((r, b)) if *r == m.role => b.extend(blocks),
            _ => msgs.push((m.role, blocks)),
        }
    }

    // Every tool_use must be answered at the start of the next user message.
    let mut fixed: Vec<(Role, Vec<Value>)> = Vec::new();
    let mut iter = msgs.into_iter().peekable();
    while let Some((role, blocks)) = iter.next() {
        let ids: Vec<String> = blocks
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .filter_map(|b| b["id"].as_str().map(str::to_string))
            .collect();
        fixed.push((role, blocks));
        if role != Role::Assistant || ids.is_empty() {
            continue;
        }
        let mut next = match iter.peek() {
            Some((Role::User, _)) => iter.next().map(|(_, b)| b).unwrap_or_default(),
            _ => Vec::new(),
        };
        for id in &ids {
            if !next
                .iter()
                .any(|b| b["type"] == "tool_result" && b["tool_use_id"] == id.as_str())
            {
                next.push(tool_result(
                    id,
                    "(no result was recorded for this chain)",
                    true,
                ));
            }
        }
        next.sort_by_key(|b| b["type"] != "tool_result");
        fixed.push((Role::User, next));
    }
    if fixed.first().is_some_and(|(r, _)| *r == Role::Assistant) {
        fixed.insert(
            0,
            (
                Role::User,
                vec![json!({"type": "text", "text": "(continue)"})],
            ),
        );
    }

    // Rolling cache breakpoint on the last cacheable block of the last message.
    let last_cacheable = fixed.last_mut().and_then(|(_, blocks)| {
        blocks.iter_mut().rev().find(|b| {
            matches!(
                b["type"].as_str(),
                Some("text" | "tool_result" | "tool_use" | "image" | "document")
            )
        })
    });
    if let Some(b) = last_cacheable {
        b["cache_control"] = json!({"type": "ephemeral"});
    }
    fixed
        .into_iter()
        .map(|(role, content)| {
            json!({"role": if role == Role::User { "user" } else { "assistant" }, "content": content})
        })
        .collect()
}

// ---------------------------------------------------------------------------
// SSE
// ---------------------------------------------------------------------------

/// Splits a byte stream into server-sent events (`event`, `data`).
#[derive(Debug, Default)]
pub(crate) struct SseParser {
    buf: Vec<u8>,
    event: String,
    data: Vec<String>,
}

impl SseParser {
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<(String, String)> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(nl) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=nl).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                if !self.data.is_empty() || !self.event.is_empty() {
                    let event = std::mem::take(&mut self.event);
                    let data = std::mem::take(&mut self.data).join("\n");
                    out.push((
                        if event.is_empty() {
                            "message".into()
                        } else {
                            event
                        },
                        data,
                    ));
                }
            } else if let Some(v) = line.strip_prefix("event:") {
                self.event = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("data:") {
                self.data.push(v.strip_prefix(' ').unwrap_or(v).to_string());
            }
            // `id:`, `retry:` and `:` comments are ignored.
        }
        out
    }
}

#[derive(Debug)]
enum Block {
    Text(String),
    Thinking {
        thinking: String,
        signature: String,
    },
    ToolUse {
        id: String,
        name: String,
        json: String,
        start: Value,
    },
    /// A server-side tool call (`web_search`, the code that filters its
    /// results): kept as sent, with its input assembled from the deltas.
    ServerTool { start: Value, json: String },
    /// Anything else (redacted thinking, search results, fallback markers,
    /// ...), kept as sent.
    Raw(Value),
}

#[derive(Debug, Default)]
struct StreamAccumulator {
    blocks: BTreeMap<u64, Block>,
    /// Index of the `run_chain` block whose input streams to the sink: the
    /// first one, the one `finish` uses.
    streaming_call: Option<u64>,
    usage: Usage,
    /// Server-side web searches run, from `usage.server_tool_use`.
    searches: u64,
    stop_reason: Option<String>,
    done: bool,
}

#[derive(Debug)]
struct StreamOutcome {
    output: ModelOutput,
    usage: Usage,
    stop_reason: Option<String>,
    /// The reply's content blocks, for replay.
    raw: Vec<Value>,
    /// Server-side web searches run.
    searches: u64,
}

impl StreamAccumulator {
    fn read_usage(&mut self, u: &Value) {
        let set = |k: &str, f: &mut u64| {
            if let Some(n) = u.get(k).and_then(Value::as_u64) {
                *f = n;
            }
        };
        set("input_tokens", &mut self.usage.input_tokens);
        set(
            "cache_read_input_tokens",
            &mut self.usage.cached_input_tokens,
        );
        set(
            "cache_creation_input_tokens",
            &mut self.usage.cache_write_tokens,
        );
        set("output_tokens", &mut self.usage.output_tokens);
        if let Some(n) = u["server_tool_use"]["web_search_requests"].as_u64() {
            self.searches = n;
        }
    }

    fn handle(&mut self, event: &str, data: &str, sink: &dyn StreamSink) -> Result<(), ModelError> {
        if event == "ping" || data.trim().is_empty() {
            return Ok(());
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| ModelError::BadResponse(format!("bad SSE data ({e}): {data}")))?;
        let kind = v.get("type").and_then(Value::as_str).unwrap_or(event);
        match kind {
            "message_start" => self.read_usage(&v["message"]["usage"]),
            "content_block_start" => {
                let idx = v["index"].as_u64().unwrap_or(self.blocks.len() as u64);
                let b = &v["content_block"];
                let block = match b["type"].as_str().unwrap_or("") {
                    "text" => Block::Text(b["text"].as_str().unwrap_or("").to_string()),
                    "thinking" => Block::Thinking {
                        thinking: b["thinking"].as_str().unwrap_or("").to_string(),
                        signature: b["signature"].as_str().unwrap_or("").to_string(),
                    },
                    "tool_use" => Block::ToolUse {
                        id: b["id"].as_str().unwrap_or("").to_string(),
                        name: b["name"].as_str().unwrap_or("").to_string(),
                        json: String::new(),
                        start: b.get("input").cloned().unwrap_or_else(|| json!({})),
                    },
                    "server_tool_use" => Block::ServerTool {
                        start: b.clone(),
                        json: String::new(),
                    },
                    _ => Block::Raw(b.clone()),
                };
                if self.streaming_call.is_none()
                    && matches!(&block, Block::ToolUse { name, .. } if name == RUN_CHAIN_TOOL)
                {
                    self.streaming_call = Some(idx);
                }
                self.blocks.insert(idx, block);
            }
            "content_block_delta" => {
                let d = &v["delta"];
                let idx = v["index"].as_u64();
                let Some(block) = idx.and_then(|i| self.blocks.get_mut(&i)) else {
                    return Ok(());
                };
                match (d["type"].as_str().unwrap_or(""), block) {
                    ("text_delta", Block::Text(t)) => {
                        let s = d["text"].as_str().unwrap_or("");
                        t.push_str(s);
                        sink.text_delta(s);
                    }
                    ("thinking_delta", Block::Thinking { thinking, .. }) => {
                        let s = d["thinking"].as_str().unwrap_or("");
                        thinking.push_str(s);
                        sink.thinking_delta(s);
                    }
                    ("signature_delta", Block::Thinking { signature, .. }) => {
                        signature.push_str(d["signature"].as_str().unwrap_or(""));
                    }
                    ("input_json_delta", Block::ToolUse { json, .. }) => {
                        let s = d["partial_json"].as_str().unwrap_or("");
                        json.push_str(s);
                        if idx.is_some() && idx == self.streaming_call && !s.is_empty() {
                            sink.tool_input_delta(s);
                        }
                    }
                    ("input_json_delta", Block::ServerTool { json, .. }) => {
                        json.push_str(d["partial_json"].as_str().unwrap_or(""));
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                // Show each web search as it is made.
                if let Some(Block::ServerTool { start, json }) =
                    v["index"].as_u64().and_then(|i| self.blocks.get(&i))
                    && start["name"] == "web_search"
                {
                    let input = server_input(start, json);
                    if let Some(q) = input["query"].as_str() {
                        sink.thinking_delta(&format!("\n[web search: {q}]\n"));
                    }
                }
            }
            "message_delta" => {
                if let Some(r) = v["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(r.to_string());
                }
                self.read_usage(&v["usage"]);
            }
            "message_stop" => self.done = true,
            "error" => {
                let e = &v["error"];
                return Err(api_error(
                    e["type"].as_str().unwrap_or(""),
                    e["message"].as_str().unwrap_or(data),
                    None,
                    None,
                ));
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> Result<StreamOutcome, ModelError> {
        let stop = self.stop_reason.clone();
        let mut raw = Vec::new();
        let mut texts = Vec::new();
        let mut call: Option<(String, Result<Value, String>)> = None;
        for block in self.blocks.into_values() {
            match block {
                Block::Text(t) => {
                    if !t.trim().is_empty() {
                        raw.push(json!({"type": "text", "text": t}));
                        texts.push(t);
                    }
                }
                Block::Thinking {
                    thinking,
                    signature,
                } => {
                    raw.push(
                        json!({"type": "thinking", "thinking": thinking, "signature": signature}),
                    );
                }
                Block::ToolUse {
                    id,
                    name,
                    json: buf,
                    start,
                } => {
                    let input = if buf.trim().is_empty() {
                        Ok(start)
                    } else {
                        serde_json::from_str::<Value>(&buf).or_else(|e| {
                            // Long tool inputs occasionally arrive with stray
                            // characters after the object or other small
                            // slips; recover the chain instead of failing
                            // the whole turn.
                            if name == RUN_CHAIN_TOOL
                                && let Ok(p) = crate::parse::parse_chain(&buf)
                            {
                                tracing::warn!("run_chain input was not strict JSON ({e}); recovered it");
                                Ok(p.chain)
                            } else {
                                Err(e.to_string())
                            }
                        })
                    };
                    if let Ok(v) = &input {
                        raw.push(json!({"type": "tool_use", "id": id, "name": name, "input": v}));
                    }
                    if name == RUN_CHAIN_TOOL && call.is_none() {
                        call = Some((id, input));
                    }
                }
                Block::ServerTool { mut start, json } => {
                    start["input"] = server_input(&start, &json);
                    raw.push(start);
                }
                Block::Raw(v) => raw.push(v),
            }
        }
        let refused = stop.as_deref() == Some("refusal");
        let paused = stop.as_deref() == Some("pause_turn");
        let output = match call {
            Some((id, input)) if !refused => {
                if stop.as_deref() == Some("max_tokens") {
                    return Err(ModelError::OutputLimit(
                        "the run_chain call stopped at max_tokens before it was complete".into(),
                    ));
                }
                let input = input.map_err(|e| {
                    ModelError::BadResponse(format!("run_chain input is not valid JSON: {e}"))
                })?;
                if !input.is_object() {
                    return Err(ModelError::BadResponse(format!(
                        "run_chain input is not an object: {input}"
                    )));
                }
                ModelOutput::ToolCall { call_id: id, input }
            }
            _ => {
                let text = texts.join("");
                if text.trim().is_empty() && !paused {
                    if refused {
                        ModelOutput::Text {
                            text: "[the model declined this request]".into(),
                        }
                    } else {
                        return Err(ModelError::BadResponse(format!(
                            "empty response (stop_reason: {stop:?})"
                        )));
                    }
                } else {
                    ModelOutput::Text { text }
                }
            }
        };
        Ok(StreamOutcome {
            output,
            usage: self.usage,
            stop_reason: stop,
            raw,
            searches: self.searches,
        })
    }
}

/// A server tool call's input: the streamed JSON, else what the start event
/// carried.
fn server_input(start: &Value, json: &str) -> Value {
    if json.trim().is_empty() {
        start.get("input").cloned().unwrap_or_else(|| json!({}))
    } else {
        serde_json::from_str(json).unwrap_or_else(|_| start.get("input").cloned().unwrap_or_else(|| json!({})))
    }
}

fn add_usage(total: &mut Usage, u: &Usage) {
    total.input_tokens += u.input_tokens;
    total.cached_input_tokens += u.cached_input_tokens;
    total.cache_write_tokens += u.cache_write_tokens;
    total.output_tokens += u.output_tokens;
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

fn http_error(status: u16, retry_after: Option<u64>, body: &str) -> ModelError {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let kind = v["error"]["type"].as_str().unwrap_or("");
    let msg = v["error"]["message"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| {
            let b = body.trim();
            if b.is_empty() {
                format!("HTTP {status}")
            } else {
                b.chars().take(500).collect()
            }
        });
    api_error(kind, &msg, Some(status), retry_after)
}

fn api_error(kind: &str, msg: &str, status: Option<u16>, retry_after: Option<u64>) -> ModelError {
    let lower = msg.to_lowercase();
    let too_long = lower.contains("prompt is too long")
        || lower.contains("exceed context limit")
        || lower.contains("context window");
    match (status, kind) {
        (Some(401 | 403), _) | (_, "authentication_error" | "permission_error") => {
            ModelError::Auth(msg.to_string())
        }
        (Some(429), _) | (_, "rate_limit_error") => ModelError::RateLimited {
            retry_after_secs: retry_after,
        },
        (Some(529), _) | (_, "overloaded_error") => ModelError::Overloaded(msg.to_string()),
        (Some(413), _) | (_, "request_too_large") => ModelError::ContextOverflow(msg.to_string()),
        (Some(400), _) | (_, "invalid_request_error") if too_long => {
            ModelError::ContextOverflow(msg.to_string())
        }
        (Some(500..=599), _) | (_, "api_error" | "timeout_error") => {
            ModelError::Overloaded(msg.to_string())
        }
        (Some(404), _) | (_, "not_found_error") => {
            ModelError::Other(format!("model or endpoint not found: {msg}"))
        }
        (Some(402), _) | (_, "billing_error") => ModelError::Other(format!("billing: {msg}")),
        (Some(s), _) => ModelError::Other(format!("HTTP {s}: {msg}")),
        (None, _) => ModelError::BadResponse(msg.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proneia_protocol::NullSink;
    use proneia_protocol::schema::chain_schema;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn adapter(model: &str, cfg: &ProviderConfig) -> AnthropicAdapter {
        AnthropicAdapter::new(model, cfg, Some("sk-ant-test".into())).unwrap()
    }

    fn call(id: Option<&str>, input: Value) -> Message {
        Message {
            role: Role::Assistant,
            content: MessageContent::ChainCall {
                call_id: id.map(str::to_string),
                input,
            },
        }
    }

    fn result(id: Option<&str>, text: &str, is_error: bool) -> Message {
        Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id: id.map(str::to_string),
                text: text.into(),
                is_error,
                images: Vec::new(),
            },
        }
    }

    fn shot() -> Image {
        Image {
            media_type: "image/jpeg".into(),
            data: "/9j/AAA=".into(),
            width: 1280,
            height: 800,
            path: Some(".proneia/screenshots/shot-1.png".into()),
        }
    }

    fn result_with_image(id: Option<&str>, text: &str) -> Message {
        let mut m = result(id, text, false);
        if let MessageContent::ChainResult { images, .. } = &mut m.content {
            images.push(shot());
        }
        m
    }

    #[test]
    fn images_go_inside_the_tool_result() {
        let log = vec![
            Message::user("build the page"),
            call(Some("toolu_1"), json!({"steps": []})),
            result_with_image(Some("toolu_1"), "chain c1: 1/1 steps as expected (screenshot s1)"),
        ];
        let msgs = convert_log(&log, &HashMap::new());
        let tr = &msgs[2]["content"][0];
        assert_eq!(tr["type"], "tool_result");
        assert_eq!(tr["tool_use_id"], "toolu_1");
        assert_eq!(tr["content"][0], json!({"type": "text", "text": "chain c1: 1/1 steps as expected (screenshot s1)"}));
        assert_eq!(
            tr["content"][1],
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "/9j/AAA="}})
        );
        assert_eq!(tr["cache_control"]["type"], "ephemeral");

        // No tool_use to answer: the images follow the result text as blocks.
        let msgs = convert_log(&[result_with_image(None, "orphan")], &HashMap::new());
        assert_eq!(msgs[0]["content"][0]["text"], "[chain result]\norphan");
        assert_eq!(msgs[0]["content"][1]["type"], "image");
    }

    /// A surprise (`is_error`) may carry only text in its tool_result, so a
    /// screenshot from that chain follows the result in the same message.
    #[test]
    fn error_results_keep_their_images_outside_the_tool_result() {
        let mut surprise = result_with_image(Some("toolu_1"), "SURPRISE in chain c1 at s10");
        if let MessageContent::ChainResult { is_error, .. } = &mut surprise.content {
            *is_error = true;
        }
        let log = vec![Message::user("build it"), call(Some("toolu_1"), json!({"steps": []})), surprise];
        let msgs = convert_log(&log, &HashMap::new());
        let content = msgs[2]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "tool_result");
        assert_eq!(content[0]["is_error"], true);
        assert_eq!(
            content[0]["content"],
            "SURPRISE in chain c1 at s10\n[1 image from this chain follows this result]",
            "text only"
        );
        assert_eq!(content[1]["type"], "image");
    }

    #[test]
    fn strip_images_leaves_notes_everywhere() {
        let mut body = json!({"messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t", "content": [
                    {"type": "text", "text": "ok"}, {"type": "image", "source": {}}]},
                {"type": "image", "source": {}}]},
            {"role": "user", "content": "plain text"}]});
        strip_images(&mut body);
        let s = body.to_string();
        assert!(!s.contains("\"image\""), "{s}");
        assert_eq!(s.matches("[image left out").count(), 2);
        assert_eq!(body["messages"][0]["content"][0]["content"][0]["text"], "ok");
    }

    /// An HTTP 400 is retried once without images and replayed thinking.
    #[tokio::test]
    async fn rejected_request_is_retried_without_images() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bad = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.2.content.0.tool_result: all content must be type `text` if `is_error` is true"}}"#;
        let replies = [
            format!("HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{bad}", bad.len()),
            format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{SSE_CHAIN}", SSE_CHAIN.len()),
        ];
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for reply in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let (head_end, len) = loop {
                    let n = sock.read(&mut tmp).await.unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        break (i + 4, len);
                    }
                };
                while buf.len() < head_end + len {
                    let n = sock.read(&mut tmp).await.unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                }
                bodies.push(serde_json::from_slice::<Value>(&buf[head_end..head_end + len]).unwrap());
                sock.write_all(reply.as_bytes()).await.unwrap();
                sock.shutdown().await.unwrap();
            }
            bodies
        });
        let cfg = ProviderConfig { base_url: Some(format!("http://{addr}")), ..Default::default() };
        let a = adapter("claude-opus-5-5", &cfg);
        let schema = chain_schema(&[]);
        let log = vec![
            Message::user("build the page"),
            call(Some("toolu_0"), json!({"steps": []})),
            result_with_image(Some("toolu_0"), "chain c1: ok"),
        ];
        let resp = a
            .complete(ModelRequest { system: "SYS", log: &log, chain_schema: &schema, max_output_tokens: 1000 }, &NullSink)
            .await
            .unwrap();
        assert!(matches!(&resp.output, ModelOutput::ToolCall { call_id, .. } if call_id == "toolu_01"));
        let bodies = server.await.unwrap();
        assert!(bodies[0].to_string().contains("\"type\":\"image\""));
        assert!(!bodies[1].to_string().contains("\"type\":\"image\""), "the retry carries no image");
        assert!(bodies[1].to_string().contains("[image left out"));
    }

    /// A null `chain_schema` asks for plain text: no `run_chain` tool (used by
    /// side calls such as parallel generation).
    #[test]
    fn output_limits_follow_the_model() {
        let cfg = ProviderConfig::default();
        for m in ["opus", "claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-fable-5-2", "claude-opus-4-6"] {
            let a = adapter(m, &cfg);
            assert_eq!((a.default_output_tokens(), a.max_output_tokens()), (64_000, 128_000), "{m}");
        }
        let old = adapter("claude-3-5-haiku-20241022", &cfg);
        assert_eq!((old.default_output_tokens(), old.max_output_tokens()), (16_000, 16_000), "unchanged for older models");
    }

    #[test]
    fn null_schema_sends_no_tools() {
        let a = adapter("sonnet", &ProviderConfig::default());
        let log = vec![Message::user("write the CSS")];
        let req = ModelRequest {
            system: "SYS",
            log: &log,
            chain_schema: &Value::Null,
            max_output_tokens: 4096,
        };
        let body = a.request_body(&req, false);
        assert!(body.get("tools").is_none(), "{body}");
        assert!(body.get("tool_choice").is_none(), "{body}");
        assert_eq!(body["messages"][0]["content"][0]["text"], "write the CSS");
    }

    #[test]
    fn request_body_shape() {
        let a = adapter("opus", &ProviderConfig::default());
        let schema = chain_schema(&[]);
        let log = vec![
            Message::user("fix it"),
            call(
                None,
                json!({"steps": [{"id": "s1", "do": "read", "path": "a"}]}),
            ),
            result(None, "chain c1: ok", false),
            Message::user("thanks"),
        ];
        let req = ModelRequest {
            system: "SYS",
            log: &log,
            chain_schema: &schema,
            max_output_tokens: 4096,
        };
        let body = a.request_body(&req, false);
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["max_tokens"], 4096);
        assert_eq!(body["stream"], true);
        assert_eq!(body["tool_choice"], json!({"type": "auto"}));
        assert_eq!(body["tools"][0]["name"], "run_chain");
        assert_eq!(body["tools"][0]["input_schema"], schema);
        assert_eq!(body["tools"][0]["eager_input_streaming"], true);
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["fallbacks"], "default");
        assert!(body.get("temperature").is_none());

        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["content"][0]["id"], "toolu_pm_0001");
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "toolu_pm_0001");
        assert_eq!(msgs[2]["content"][1]["text"], "thanks");
        // Only the last block of the last message carries the rolling breakpoint.
        assert_eq!(msgs[2]["content"][1]["cache_control"]["type"], "ephemeral");
        assert!(msgs[2]["content"][0].get("cache_control").is_none());
        assert!(msgs[1]["content"][0].get("cache_control").is_none());

        // Older models get neither adaptive thinking nor fallbacks.
        let old = adapter("claude-haiku-4-5", &ProviderConfig::default()).request_body(&req, false);
        assert!(old.get("thinking").is_none() && old.get("fallbacks").is_none());
    }

    #[test]
    fn missing_results_and_explicit_ids() {
        let log = vec![
            Message::user("go"),
            call(Some("toolu_a"), json!({"steps": []})),
            Message::user("never mind"),
            call(Some("toolu_b"), json!({"steps": []})),
            result(Some("toolu_b"), "", true),
        ];
        let msgs = convert_log(&log, &HashMap::new());
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "toolu_a");
        assert_eq!(msgs[2]["content"][0]["is_error"], true);
        assert_eq!(msgs[2]["content"][1]["text"], "never mind");
        assert_eq!(msgs[4]["content"][0]["tool_use_id"], "toolu_b");
        assert_eq!(msgs[4]["content"][0]["content"], "(no output)");
        // A log that starts with the assistant gets a user turn first.
        let msgs = convert_log(
            &[Message::assistant("hi"), Message::user("yo")],
            &HashMap::new(),
        );
        assert_eq!(msgs[0]["role"], "user");
        // A result with no call becomes text.
        let msgs = convert_log(&[result(None, "orphan", false)], &HashMap::new());
        assert_eq!(msgs[0]["content"][0]["text"], "[chain result]\norphan");
    }

    const SSE_CHAIN: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":1200,\"cache_read_input_tokens\":30000,\"cache_creation_input_tokens\":500,\"output_tokens\":1}}}\n\n\
event: ping\ndata: {\"type\":\"ping\"}\n\n\
event: content_block_start\r\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\r\n\r\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Read first.\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"SIG\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Reading caf\u{e9} \"}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"run_chain\",\"input\":{}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"steps\\\": [{\\\"id\\\": \\\"s1\\\", \"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"do\\\": \\\"read\\\", \\\"path\\\": \\\"src/lib.rs\\\"}]}\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":88}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    #[derive(Default)]
    struct Rec(Mutex<String>, Mutex<String>);
    impl StreamSink for Rec {
        fn text_delta(&self, t: &str) {
            self.0.lock().unwrap().push_str(t);
        }
        fn thinking_delta(&self, t: &str) {
            self.1.lock().unwrap().push_str(t);
        }
    }

    fn parse_all(
        sse: &str,
        chunk: usize,
        sink: &dyn StreamSink,
    ) -> Result<StreamOutcome, ModelError> {
        let mut p = SseParser::default();
        let mut acc = StreamAccumulator::default();
        // Feed in small byte chunks, splitting UTF-8 sequences and lines.
        for c in sse.as_bytes().chunks(chunk) {
            for (e, d) in p.push(c) {
                acc.handle(&e, &d, sink)?;
            }
        }
        assert!(acc.done);
        acc.finish()
    }

    #[test]
    fn sse_tool_call_with_thinking() {
        for chunk in [1, 7, 4096] {
            let sink = Rec::default();
            let out = parse_all(SSE_CHAIN, chunk, &sink).unwrap();
            assert_eq!(
                out.output,
                ModelOutput::ToolCall {
                    call_id: "toolu_01".into(),
                    input: json!({"steps": [{"id": "s1", "do": "read", "path": "src/lib.rs"}]})
                }
            );
            assert_eq!(out.usage.input_tokens, 1200);
            assert_eq!(out.usage.cached_input_tokens, 30000);
            assert_eq!(out.usage.cache_write_tokens, 500);
            assert_eq!(out.usage.output_tokens, 88);
            assert_eq!(out.stop_reason.as_deref(), Some("tool_use"));
            assert_eq!(*sink.0.lock().unwrap(), "Reading café ");
            assert_eq!(*sink.1.lock().unwrap(), "Read first.");
            assert_eq!(out.raw.len(), 3);
            assert_eq!(
                out.raw[0],
                json!({"type": "thinking", "thinking": "Read first.", "signature": "SIG"})
            );
        }
    }

    #[derive(Default)]
    struct ToolDeltas(Mutex<Vec<String>>);
    impl StreamSink for ToolDeltas {
        fn tool_input_delta(&self, j: &str) {
            self.0.lock().unwrap().push(j.to_string());
        }
    }

    #[test]
    fn run_chain_input_deltas_are_forwarded_in_order() {
        for chunk in [1, 7, 4096] {
            let sink = ToolDeltas::default();
            parse_all(SSE_CHAIN, chunk, &sink).unwrap();
            assert_eq!(
                *sink.0.lock().unwrap(),
                vec![
                    r#"{"steps": [{"id": "s1", "#.to_string(),
                    r#""do": "read", "path": "src/lib.rs"}]}"#.to_string()
                ]
            );
        }
        // Only the first run_chain block streams; other tools never do.
        let other = SSE_CHAIN.replace("\"name\":\"run_chain\"", "\"name\":\"other\"");
        let sink = ToolDeltas::default();
        let _ = parse_all(&other, 64, &sink);
        assert!(sink.0.lock().unwrap().is_empty());
        let second = SSE_CHAIN.replace(
            "event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":2}

",
            "event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_02\",\"name\":\"run_chain\",\"input\":{}}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}

",
        );
        assert_ne!(second, SSE_CHAIN);
        let sink = ToolDeltas::default();
        parse_all(&second, 64, &sink).unwrap();
        assert_eq!(sink.0.lock().unwrap().len(), 2);
    }

    #[test]
    fn sse_tool_input_with_stray_trailing_characters_is_recovered() {
        // Seen live: a long run_chain input whose JSON object is followed by
        // stray characters ("trailing characters at line 1 column 9718").
        // `\\n` is a JSON-escaped newline inside the SSE data line.
        for tail in ["}", "]}", "\\n}"] {
            let sse = SSE_CHAIN.replace(
                "\\\"src/lib.rs\\\"}]}\"",
                &format!("\\\"src/lib.rs\\\"}}]}}{tail}\""),
            );
            assert_ne!(sse, SSE_CHAIN);
            let out = parse_all(&sse, 64, &NullSink).unwrap_or_else(|e| panic!("{tail}: {e}"));
            assert_eq!(
                out.output,
                ModelOutput::ToolCall {
                    call_id: "toolu_01".into(),
                    input: json!({"steps": [{"id": "s1", "do": "read", "path": "src/lib.rs"}]})
                },
                "{tail}"
            );
            // The replayed history carries the recovered, valid input.
            assert_eq!(out.raw[2]["input"]["steps"][0]["id"], "s1");
        }
    }

    #[test]
    fn sse_prose_cutoff_refusal_and_error() {
        let prose = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Which file?\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let out = parse_all(prose, 5, &NullSink).unwrap();
        assert_eq!(
            out.output,
            ModelOutput::Text {
                text: "Which file?".into()
            }
        );

        let cut = SSE_CHAIN
            .replace("\\\"src/lib.rs\\\"}]}", "\\\"src/li")
            .replace("\"tool_use\"},\"usage\"", "\"max_tokens\"},\"usage\"");
        assert!(
            matches!(parse_all(&cut, 64, &NullSink), Err(ModelError::OutputLimit(_)))
        );

        let refused = SSE_CHAIN.replace("\"tool_use\"},\"usage\"", "\"refusal\"},\"usage\"");
        let out = parse_all(&refused, 64, &NullSink).unwrap();
        assert_eq!(
            out.output,
            ModelOutput::Text {
                text: "Reading café ".into()
            }
        );
        assert_eq!(out.stop_reason.as_deref(), Some("refusal"));

        let mut acc = StreamAccumulator::default();
        let e = acc
            .handle(
                "error",
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                &NullSink,
            )
            .unwrap_err();
        assert!(matches!(e, ModelError::Overloaded(_)));
    }

    #[test]
    fn http_errors() {
        let body = |t: &str, m: &str| {
            json!({"type": "error", "error": {"type": t, "message": m}}).to_string()
        };
        assert!(matches!(
            http_error(
                401,
                None,
                &body("authentication_error", "invalid x-api-key")
            ),
            ModelError::Auth(_)
        ));
        assert!(matches!(
            http_error(429, Some(17), &body("rate_limit_error", "slow down")),
            ModelError::RateLimited {
                retry_after_secs: Some(17)
            }
        ));
        assert!(matches!(
            http_error(529, None, &body("overloaded_error", "Overloaded")),
            ModelError::Overloaded(_)
        ));
        assert!(matches!(
            http_error(
                400,
                None,
                &body(
                    "invalid_request_error",
                    "prompt is too long: 1200000 tokens > 1000000 maximum"
                )
            ),
            ModelError::ContextOverflow(_)
        ));
        assert!(matches!(
            http_error(413, None, "too big"),
            ModelError::ContextOverflow(_)
        ));
        assert!(
            matches!(http_error(400, None, &body("invalid_request_error", "messages: bad")), ModelError::Other(m) if m.contains("400"))
        );
        assert!(matches!(
            http_error(503, None, "<html>"),
            ModelError::Overloaded(_)
        ));
        assert!(is_thinking_binding_error(
            "HTTP 400: messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation."
        ));
    }

    #[test]
    fn prices() {
        let p = price_for("claude-opus-5-5").unwrap();
        assert_eq!(
            (p.input, p.output, p.cache_read, p.cache_write),
            (4.0, 20.0, 0.20, 5.0)
        );
        assert_eq!(price_for("claude-opus-5").unwrap().input, 5.0);
        assert_eq!(price_for("claude-sonnet-5-5-20261201").unwrap().input, 2.0);
        assert_eq!(price_for("claude-fable-5").unwrap().cache_read, 1.0);
        assert!(price_for("claude-opus-55").is_none() && price_for("gpt-5").is_none());
        let u = Usage {
            input_tokens: 1_000_000,
            cached_input_tokens: 1_000_000,
            cache_write_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cost_usd: None,
        };
        assert!((p.cost(&u) - (4.0 + 0.2 + 5.0 + 20.0)).abs() < 1e-9);
        // Config overrides.
        let cfg = ProviderConfig {
            price_input: Some(1.0),
            price_output: Some(2.0),
            ..Default::default()
        };
        let o = effective_prices("claude-opus-5-5", &cfg).unwrap();
        assert_eq!(
            (o.input, o.output, o.cache_read, o.cache_write),
            (1.0, 2.0, 0.1, 1.25)
        );
        assert!(effective_prices("my-finetune", &ProviderConfig::default()).is_none());
        assert!(effective_prices("my-finetune", &cfg).is_some());
    }

    #[test]
    fn replay_keeps_thinking_until_history_is_edited() {
        let a = adapter("opus", &ProviderConfig::default());
        let schema = chain_schema(&[]);
        let input = json!({"steps": [{"id": "s1", "do": "read", "path": "src/lib.rs"}]});
        a.state.lock().unwrap().raw.insert(
            "toolu_01".into(),
            vec![
                json!({"type": "thinking", "thinking": "t", "signature": "S"}),
                json!({"type": "text", "text": "Reading."}),
                json!({"type": "tool_use", "id": "toolu_01", "name": "run_chain", "input": input}),
            ],
        );
        let mut log = vec![
            Message::user("go"),
            call(Some("toolu_01"), input.clone()),
            result(Some("toolu_01"), "BIG OUTPUT", false),
        ];
        let req = |log: &[Message]| {
            a.request_body(
                &ModelRequest {
                    system: "S",
                    log,
                    chain_schema: &schema,
                    max_output_tokens: 10,
                },
                false,
            )
        };
        let body = req(&log);
        assert_eq!(
            body["messages"][1]["content"].as_array().unwrap().len(),
            3,
            "thinking + text + tool_use replayed"
        );
        log.push(Message::user("more"));
        assert_eq!(
            req(&log)["messages"][1]["content"]
                .as_array()
                .unwrap()
                .len(),
            3,
            "appending keeps it"
        );
        // Masking the first message rewrites history: thinking after it goes, for good.
        log[0] = Message::user("go (masked)");
        let body = req(&log);
        let content = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert!(content.iter().all(|b| b["type"] != "thinking"));
        assert_eq!(
            req(&log)["messages"][1]["content"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        // A changed input (e.g. a plugin replaced the chain) is not replayed.
        log[1] = call(Some("toolu_01"), json!({"steps": []}));
        assert_eq!(
            req(&log)["messages"][1]["content"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    /// Full round trip through `complete` against a local one-shot HTTP server.
    #[tokio::test]
    async fn complete_against_local_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 8192];
            let (head_end, len) = loop {
                let n = sock.read(&mut tmp).await.unwrap();
                buf.extend_from_slice(&tmp[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    break (i + 4, len);
                }
            };
            while buf.len() < head_end + len {
                let n = sock.read(&mut tmp).await.unwrap();
                buf.extend_from_slice(&tmp[..n]);
            }
            let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
            let body: Value = serde_json::from_slice(&buf[head_end..head_end + len]).unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{SSE_CHAIN}",
                SSE_CHAIN.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.shutdown().await.unwrap();
            (head, body)
        });

        let cfg = ProviderConfig {
            base_url: Some(format!("http://{addr}/")),
            headers: BTreeMap::from([("anthropic-beta".to_string(), "some-beta".to_string())]),
            ..Default::default()
        };
        let a = adapter("claude-opus-5-5", &cfg);
        let schema = chain_schema(&[]);
        let log = vec![Message::user("read lib.rs")];
        let resp = a
            .complete(
                ModelRequest {
                    system: "SYS",
                    log: &log,
                    chain_schema: &schema,
                    max_output_tokens: 1000,
                },
                &NullSink,
            )
            .await
            .unwrap();
        let (head, body) = server.await.unwrap();
        assert!(head.starts_with("POST /v1/messages "));
        let head = head.to_lowercase();
        assert!(head.contains("x-api-key: sk-ant-test"));
        assert!(head.contains("anthropic-version: 2026-10-21"));
        assert!(head.contains("anthropic-beta: server-side-fallback-2026-07-01,some-beta"));
        assert_eq!(body["messages"][0]["content"][0]["text"], "read lib.rs");
        assert!(
            matches!(&resp.output, ModelOutput::ToolCall { call_id, .. } if call_id == "toolu_01")
        );
        // 1200*4 + 30000*0.2 + 500*5 + 88*20 per million.
        let expected = (1200.0 * 4.0 + 30000.0 * 0.2 + 500.0 * 5.0 + 88.0 * 20.0) / 1e6;
        assert!((resp.usage.cost_usd.unwrap() - expected).abs() < 1e-12);
        // The reply is remembered for replay with its thinking block.
        assert_eq!(a.state.lock().unwrap().raw["toolu_01"].len(), 3);

        let none = AnthropicAdapter::new("opus", &ProviderConfig::default(), None).unwrap();
        let e = none
            .complete(
                ModelRequest {
                    system: "",
                    log: &log,
                    chain_schema: &schema,
                    max_output_tokens: 1,
                },
                &NullSink,
            )
            .await
            .unwrap_err();
        assert!(matches!(e, ModelError::Auth(m) if m.contains("ANTHROPIC_API_KEY")));
    }

    /// SSE text for a list of event objects.
    fn sse(events: &[Value]) -> String {
        events
            .iter()
            .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
            .collect()
    }

    /// A reply that searches the web: a `web_search` call with streamed
    /// input, its result, and then either a pause or text + `run_chain`.
    fn search_reply(query: &str, srv: &str, then_chain: Option<&str>, searches: u64) -> String {
        let mut ev = vec![
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 100, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block":
                {"type": "server_tool_use", "id": srv, "name": "web_search", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0, "delta":
                {"type": "input_json_delta", "partial_json": "{\"query\": "}}),
            json!({"type": "content_block_delta", "index": 0, "delta":
                {"type": "input_json_delta", "partial_json": format!("\"{query}\"}}")}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block":
                {"type": "web_search_tool_result", "tool_use_id": srv, "content": [
                    {"type": "web_search_result", "url": "https://docs.rs/x", "title": "x", "encrypted_content": "ENC"}]}}),
            json!({"type": "content_block_stop", "index": 1}),
        ];
        let stop = match then_chain {
            Some(id) => {
                ev.push(json!({"type": "content_block_start", "index": 2, "content_block": {"type": "text", "text": ""}}));
                ev.push(json!({"type": "content_block_delta", "index": 2, "delta": {"type": "text_delta", "text": "x 2.0 is current."}}));
                ev.push(json!({"type": "content_block_start", "index": 3, "content_block":
                    {"type": "tool_use", "id": id, "name": "run_chain", "input": {}}}));
                ev.push(json!({"type": "content_block_delta", "index": 3, "delta": {"type": "input_json_delta",
                    "partial_json": "{\"steps\": [{\"id\": \"s1\", \"do\": \"read\", \"path\": \"Cargo.toml\"}]}"}}));
                ev.push(json!({"type": "content_block_stop", "index": 3}));
                "tool_use"
            }
            None => "pause_turn",
        };
        ev.push(json!({"type": "message_delta", "delta": {"stop_reason": stop},
            "usage": {"output_tokens": 50, "server_tool_use": {"web_search_requests": searches}}}));
        ev.push(json!({"type": "message_stop"}));
        sse(&ev)
    }

    #[test]
    fn web_search_is_offered_on_current_models_against_anthropic() {
        let schema = chain_schema(&[]);
        let log = vec![Message::user("hi")];
        let req = ModelRequest { system: "", log: &log, chain_schema: &schema, max_output_tokens: 1000 };
        let tools = |a: &AnthropicAdapter| a.request_body(&req, false)["tools"].clone();

        let a = adapter("opus", &ProviderConfig::default());
        assert!(a.web_search());
        assert_eq!(
            tools(&a)[1],
            json!({"type": "web_search_20260318", "name": "web_search", "max_uses": 8})
        );
        assert_eq!(tools(&a)[0]["name"], "run_chain", "run_chain stays first");

        let off = ProviderConfig { web_search: Some(false), ..Default::default() };
        assert!(!adapter("opus", &off).web_search());
        assert_eq!(tools(&adapter("opus", &off)).as_array().unwrap().len(), 1);

        assert!(!adapter("claude-haiku-4-5", &ProviderConfig::default()).web_search(), "older model");

        // Another server speaking this API: off unless asked for.
        let proxy = ProviderConfig { base_url: Some("http://localhost:4000".into()), ..Default::default() };
        assert!(!adapter("opus", &proxy).web_search());
        let proxy_on = ProviderConfig { web_search: Some(true), ..proxy };
        assert!(adapter("opus", &proxy_on).web_search());

        // Subscription tokens get the basic version.
        let mut sub = adapter("opus", &ProviderConfig::default());
        sub.oauth = true;
        assert_eq!(tools(&sub)[1]["type"], "web_search_20250305");

        // A plain-text side call gets no tools at all.
        let null = Value::Null;
        let side = ModelRequest { chain_schema: &null, ..req };
        assert!(a.request_body(&side, false).get("tools").is_none());
    }

    #[test]
    fn search_blocks_are_kept_for_replay_and_counted() {
        for chunk in [3, 4096] {
            let sink = Rec::default();
            let out = parse_all(&search_reply("x crate latest", "srvtoolu_1", Some("toolu_9"), 2), chunk, &sink).unwrap();
            assert!(matches!(&out.output, ModelOutput::ToolCall { call_id, .. } if call_id == "toolu_9"));
            assert_eq!(out.searches, 2);
            assert_eq!(
                out.raw[0],
                json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "x crate latest"}})
            );
            assert_eq!(out.raw[1]["type"], "web_search_tool_result");
            assert_eq!(out.raw[1]["content"][0]["encrypted_content"], "ENC");
            assert_eq!(out.raw.len(), 4);
            assert!(sink.1.lock().unwrap().contains("[web search: x crate latest]"));

            // Replayed as sent, ahead of the run_chain call.
            let input = json!({"steps": [{"id": "s1", "do": "read", "path": "Cargo.toml"}]});
            let log = vec![Message::user("update x"), call(Some("toolu_9"), input), result(Some("toolu_9"), "ok", false)];
            let raw = HashMap::from([("toolu_9".to_string(), out.raw.clone())]);
            let msgs = convert_log(&log, &raw);
            let content = msgs[1]["content"].as_array().unwrap();
            let kinds: Vec<_> = content.iter().map(|b| b["type"].as_str().unwrap()).collect();
            assert_eq!(kinds, ["server_tool_use", "web_search_tool_result", "text", "tool_use"]);
            assert_eq!(msgs[2]["content"][0]["tool_use_id"], "toolu_9");
        }
    }

    /// A paused search loop is resumed by sending the paused reply back, and
    /// the whole reply (both parts) is what gets replayed and costed.
    #[tokio::test]
    async fn pause_turn_is_resumed_with_the_paused_reply() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let replies = [
            search_reply("first", "srvtoolu_1", None, 1),
            search_reply("second", "srvtoolu_2", Some("toolu_5"), 1),
        ];
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for reply in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let (head_end, len) = loop {
                    let n = sock.read(&mut tmp).await.unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        break (i + 4, len);
                    }
                };
                while buf.len() < head_end + len {
                    let n = sock.read(&mut tmp).await.unwrap();
                    buf.extend_from_slice(&tmp[..n]);
                }
                bodies.push(serde_json::from_slice::<Value>(&buf[head_end..head_end + len]).unwrap());
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.shutdown().await.unwrap();
            }
            bodies
        });
        let cfg = ProviderConfig { base_url: Some(format!("http://{addr}")), web_search: Some(true), ..Default::default() };
        let a = adapter("claude-opus-5-5", &cfg);
        let schema = chain_schema(&[]);
        let log = vec![Message::user("use the latest x")];
        let resp = a
            .complete(ModelRequest { system: "SYS", log: &log, chain_schema: &schema, max_output_tokens: 1000 }, &NullSink)
            .await
            .unwrap();
        let bodies = server.await.unwrap();
        assert!(matches!(&resp.output, ModelOutput::ToolCall { call_id, .. } if call_id == "toolu_5"));

        // The second request ends with the paused reply, unchanged.
        let msgs = bodies[1]["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"][0]["input"], json!({"query": "first"}));
        assert_eq!(msgs[1]["content"][1]["type"], "web_search_tool_result");
        assert_eq!(bodies[0]["messages"].as_array().unwrap()[..], msgs[..1]);

        // Usage adds up both calls; two searches at $0.01.
        assert_eq!((resp.usage.input_tokens, resp.usage.output_tokens), (200, 100));
        let tokens = (200.0 * 4.0 + 100.0 * 20.0) / 1e6;
        assert!((resp.usage.cost_usd.unwrap() - (tokens + 2.0 * WEB_SEARCH_USD)).abs() < 1e-12);

        // Replay holds both parts, in order.
        let raw = &a.state.lock().unwrap().raw["toolu_5"];
        let ids: Vec<_> = raw.iter().filter(|b| b["type"] == "server_tool_use").map(|b| b["id"].clone()).collect();
        assert_eq!(ids, [json!("srvtoolu_1"), json!("srvtoolu_2")]);
        assert_eq!(raw.last().unwrap()["name"], "run_chain");
    }
}
