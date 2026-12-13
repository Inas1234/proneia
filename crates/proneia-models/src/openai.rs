//! OpenAI-compatible Chat Completions adapter: OpenAI, OpenRouter, vLLM,
//! SGLang, Ollama, llama.cpp, LM Studio and anything else that speaks
//! `POST {base}/chat/completions` with SSE streaming.
//!
//! Delivery tiers (see spec "Model adapter layer"):
//! - A `tool`: one function tool, `run_chain`, with `tool_choice: auto`.
//! - B `schema`: `response_format: {type: json_schema, strict: false}`.
//! - C `text`: the system prompt asks for one fenced json block.
//!
//! `ProviderConfig.tier` forces a tier. Otherwise the adapter starts at A and,
//! if the server rejects tools, drops to C for the rest of its life.
//!
//! For tiers B and C (and as a safety net in A, when a model writes the chain
//! as text instead of calling the tool) the text is parsed with
//! [`crate::parse`]; a parsed chain is returned as `ModelOutput::ToolCall`
//! with a synthesized id so the core sees one shape. A reply that clearly
//! meant to be a chain but does not parse gets one repair request.
//!
//! Images on a chain result (screenshots) go in a user message of
//! `image_url` data-URL parts right after it, since `tool` messages take text
//! only. `images = false` in the provider config sends a note with the saved
//! path instead, for text-only models.

pub(crate) mod http;
pub mod sse;
mod stream;
#[cfg(test)]
pub(crate) mod testutil;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use proneia_protocol::config::ProviderConfig;
use proneia_protocol::schema::{RUN_CHAIN_DESCRIPTION, RUN_CHAIN_TOOL};
use proneia_protocol::{
    Image, Message, MessageContent, ModelAdapter, ModelError, ModelOutput, ModelRequest, ModelResponse,
    Role, StreamSink, Tier, Usage,
};
use serde_json::{Value, json};

use crate::parse;
use http::Prices;
use sse::SseDecoder;
use stream::{ChatAccumulator, Raw};

/// `provider` is the config key (`openai`, `openrouter`, `ollama`, ...), used
/// to pick a default base URL and API-key env var.
pub fn build(
    provider: &str,
    model: &str,
    cfg: &ProviderConfig,
) -> anyhow::Result<Arc<dyn ModelAdapter>> {
    Ok(Arc::new(OpenAiAdapter::new(provider, model, cfg)?))
}

/// Default base URL for a well-known provider name.
pub fn default_base_url(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "openai" => "https://api.openai.com/v1",
        "openrouter" => "https://openrouter.ai/api/v1",
        "ollama" => "http://localhost:11434/v1",
        "llamacpp" | "llama.cpp" | "llama-cpp" => "http://localhost:8080/v1",
        "vllm" => "http://localhost:8000/v1",
        "sglang" => "http://localhost:30000/v1",
        "lmstudio" | "lm-studio" => "http://localhost:1234/v1",
        _ => return None,
    })
}

/// Default API-key env var for a well-known hosted provider. Local servers
/// have none.
pub fn default_api_key_env(provider: &str) -> Option<&'static str> {
    match provider {
        "openai" => Some("OPENAI_API_KEY"),
        "openrouter" => Some("OPENROUTER_API_KEY"),
        _ => None,
    }
}

/// Context window by model name when the config has none.
pub fn default_context_window(model: &str) -> u32 {
    let m = model.to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or(&m);
    let table: &[(&str, u32)] = &[
        ("gpt-5", 400_000),
        ("gpt-4.1", 1_047_576),
        ("gpt-4o", 128_000),
        ("o1", 200_000),
        ("o3", 200_000),
        ("o4", 200_000),
        ("claude", 200_000),
        ("gemini", 1_048_576),
        ("qwen3-coder", 262_144),
        ("kimi-k2", 262_144),
        ("glm-4.6", 202_752),
        ("deepseek", 128_000),
        ("gpt-oss", 131_072),
    ];
    table
        .iter()
        .find(|(p, _)| m.starts_with(p))
        .map(|(_, w)| *w)
        .unwrap_or(128_000)
}

pub struct OpenAiAdapter {
    provider: String,
    model: String,
    base_url: String,
    api_key: Option<String>,
    /// Env var the key should come from, for error messages.
    key_env: Option<String>,
    headers: BTreeMap<String, String>,
    forced_tier: Option<Tier>,
    tier: AtomicU8,
    context_window: u32,
    prices: Prices,
    client: reqwest::Client,
    /// Send images; `ProviderConfig.images`, default yes.
    images: bool,
    thinking: proneia_protocol::config::ThinkingEffort,
}

impl OpenAiAdapter {
    pub fn new(provider: &str, model: &str, cfg: &ProviderConfig) -> anyhow::Result<Self> {
        let base_url = cfg
            .base_url
            .clone()
            .or_else(|| default_base_url(provider).map(str::to_string))
            .ok_or_else(|| anyhow::anyhow!("provider `{provider}` needs a base_url (an OpenAI-compatible endpoint ending in /v1)"))?
            .trim_end_matches('/')
            .to_string();
        let generic_env = format!(
            "{}_API_KEY",
            provider.to_ascii_uppercase().replace(['-', '.'], "_")
        );
        let key_env = cfg
            .api_key_env
            .clone()
            .or_else(|| default_api_key_env(provider).map(str::to_string));
        let api_key = match &key_env {
            Some(env) => http::env_key(&[env]),
            None => http::env_key(&[&generic_env]),
        }
        .or_else(|| crate::auth::resolve_api_key(provider, cfg));
        let forced_tier = cfg.tier.as_deref().map(http::parse_tier).transpose()?;
        Ok(Self {
            provider: provider.to_string(),
            model: model.to_string(),
            base_url,
            api_key,
            key_env,
            headers: cfg.headers.clone(),
            forced_tier,
            tier: AtomicU8::new(http::tier_to_u8(forced_tier.unwrap_or(Tier::Tool))),
            context_window: cfg
                .context_window
                .unwrap_or_else(|| default_context_window(model)),
            prices: Prices::from_cfg(cfg),
            client: http::client()?,
            images: cfg.images.unwrap_or(true),
            thinking: cfg.thinking.unwrap_or_default(),
        })
    }

    /// Uses this key instead of the one from the environment.
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    fn current_tier(&self) -> Tier {
        http::tier_from_u8(self.tier.load(Ordering::Relaxed))
    }

    /// The JSON body for one Chat Completions call.
    pub fn request_body(&self, req: &ModelRequest<'_>, tier: Tier) -> Value {
        let system = http::system_for_tier(req.system, tier, req.chain_schema);
        let mut messages = vec![json!({"role": "system", "content": system})];
        messages.extend(render_messages(req.log, tier, self.images));
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        // OpenAI's reasoning models reject `max_tokens`; most other servers
        // only know `max_tokens`.
        let max_key = if self.provider == "openai" {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body[max_key] = json!(req.max_output_tokens);
        // Only for models known to take it, and only a level they take.
        {
            use proneia_protocol::config::ThinkingEffort;
            match crate::thinking::thinking_options("openai", &self.model).resolve(self.thinking) {
                ThinkingEffort::Auto => {}
                ThinkingEffort::Off => body["reasoning_effort"] = json!("none"),
                e => body["reasoning_effort"] = json!(e.label()),
            }
        }
        match tier {
            Tier::Tool => {
                body["tools"] = json!([{
                    "type": "function",
                    "function": {"name": RUN_CHAIN_TOOL, "description": RUN_CHAIN_DESCRIPTION, "parameters": req.chain_schema},
                }]);
                body["tool_choice"] = json!("auto");
            }
            Tier::Schema => {
                body["response_format"] = json!({
                    "type": "json_schema",
                    "json_schema": {"name": "chain", "description": RUN_CHAIN_DESCRIPTION, "schema": req.chain_schema, "strict": false},
                });
            }
            Tier::Text => {}
        }
        if self.provider == "openrouter" {
            body["usage"] = json!({"include": true});
        }
        body
    }

    /// One call with retries and the automatic tool → text downgrade.
    async fn run(
        &self,
        req: &ModelRequest<'_>,
        sink: &dyn StreamSink,
    ) -> Result<(Raw, Tier), ModelError> {
        let mut attempt = 0;
        loop {
            let tier = self.current_tier();
            match self.send(&self.request_body(req, tier), sink).await {
                Ok(raw) => return Ok((raw, tier)),
                Err(Failure::ToolsRejected(msg))
                    if self.forced_tier.is_none() && tier == Tier::Tool =>
                {
                    tracing::warn!(provider = %self.provider, model = %self.model, "server rejected tools, using plain-text chains: {msg}");
                    self.tier
                        .store(http::tier_to_u8(Tier::Text), Ordering::Relaxed);
                }
                Err(Failure::ToolsRejected(msg)) => return Err(ModelError::Other(msg)),
                Err(Failure::Model { err, retryable_now }) => {
                    match http::retry_wait(&err, attempt).filter(|_| retryable_now) {
                        Some(wait) => {
                            tracing::info!("{err}; retrying in {wait:?}");
                            tokio::time::sleep(wait).await;
                            attempt += 1;
                        }
                        None => return Err(err),
                    }
                }
            }
        }
    }

    async fn send(&self, body: &Value, sink: &dyn StreamSink) -> Result<Raw, Failure> {
        let url = format!("{}/chat/completions", self.base_url);
        let mut rb = self.client.post(&url).json(body);
        match &self.api_key {
            Some(k) => rb = rb.bearer_auth(k),
            None if self.key_env.is_some() => {
                let env = self.key_env.as_deref().unwrap_or_default();
                return Err(Failure::early(ModelError::Auth(format!(
                    "{env} is not set (needed for provider `{}`)",
                    self.provider
                ))));
            }
            None => {}
        }
        if self.provider == "openrouter" {
            rb = rb.header("X-Title", "Proneia");
        }
        for (k, v) in &self.headers {
            rb = rb.header(k, v);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| Failure::early(http::network_error(&e, &self.base_url)))?;
        let status = resp.status();
        if !status.is_success() {
            let retry = http::retry_after_secs(resp.headers());
            let text = resp.text().await.unwrap_or_default();
            if tools_rejected(status.as_u16(), &text) {
                return Err(Failure::ToolsRejected(http::error_message(&text)));
            }
            return Err(Failure::early(http::classify_status(
                status.as_u16(),
                retry,
                &text,
            )));
        }
        let limits = crate::limits::from_headers(resp.headers());
        if !limits.is_empty() {
            sink.usage_limits(&limits);
        }
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("event-stream"));

        let mut acc = ChatAccumulator::default();
        if !is_sse {
            // Some servers ignore `stream: true`; accept a plain body too.
            let text = resp
                .text()
                .await
                .map_err(|e| Failure::early(http::network_error(&e, &self.base_url)))?;
            feed_body(&mut acc, &text, sink).map_err(|err| Failure::Model {
                err,
                retryable_now: false,
            })?;
            return Ok(acc.finish(sink));
        }

        let mut dec = SseDecoder::new();
        let mut bytes = resp.bytes_stream();
        'outer: while let Some(chunk) = bytes.next().await {
            let chunk = chunk.map_err(|e| Failure::Model {
                err: http::network_error(&e, &self.base_url),
                retryable_now: !acc.emitted,
            })?;
            for ev in dec.push(&chunk) {
                match acc.on_data(&ev.data, sink) {
                    Ok(true) => break 'outer,
                    Ok(false) => {}
                    Err(err) => {
                        return Err(Failure::Model {
                            err,
                            retryable_now: !acc.emitted,
                        });
                    }
                }
            }
        }
        for ev in dec.finish() {
            acc.on_data(&ev.data, sink).map_err(|err| Failure::Model {
                err,
                retryable_now: false,
            })?;
        }
        Ok(acc.finish(sink))
    }

    fn usage(&self, raw: &Raw) -> Usage {
        let mut u = raw
            .usage
            .as_ref()
            .map(usage_from_openai)
            .unwrap_or_default();
        u.cost_usd = self.prices.cost(&u).or_else(|| {
            raw.usage
                .as_ref()
                .and_then(|v| v.get("cost"))
                .and_then(Value::as_f64)
        });
        u
    }
}

/// Feeds a non-SSE response body: a `chat.completion` object, or SSE text
/// sent with the wrong content type.
fn feed_body(
    acc: &mut ChatAccumulator,
    text: &str,
    sink: &dyn StreamSink,
) -> Result<(), ModelError> {
    if text.trim_start().starts_with("data:") {
        let mut dec = SseDecoder::new();
        let mut evs = dec.push(text.as_bytes());
        evs.extend(dec.finish());
        for ev in evs {
            if acc.on_data(&ev.data, sink)? {
                break;
            }
        }
        return Ok(());
    }
    let v: Value = serde_json::from_str(text).map_err(|e| {
        ModelError::BadResponse(format!("not JSON: {e}: {}", http::error_message(text)))
    })?;
    acc.on_chunk(&v, sink)
}

enum Failure {
    ToolsRejected(String),
    Model {
        err: ModelError,
        retryable_now: bool,
    },
}

impl Failure {
    fn early(err: ModelError) -> Self {
        Failure::Model {
            err,
            retryable_now: true,
        }
    }
}

/// True when an error response says the server or model cannot do tools,
/// e.g. Ollama's "does not support tools", llama.cpp's "tools param requires
/// --jinja flag", OpenRouter's "No endpoints found that support tool use".
fn tools_rejected(status: u16, body: &str) -> bool {
    if !matches!(status, 400 | 404 | 422 | 500 | 501) || http::is_context_overflow(body) {
        return false;
    }
    let b = http::error_message(body).to_ascii_lowercase();
    b.contains("tool") || b.contains("function call") || b.contains("function_call")
}

/// Usage from an OpenAI-style `usage` object. `input_tokens` excludes cached
/// tokens, as on Anthropic, so input + cached is the whole prompt.
pub(crate) fn usage_from_openai(u: &Value) -> Usage {
    let prompt = http::u64_at(u, "/prompt_tokens");
    let cached = u
        .pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| u.get("prompt_cache_hit_tokens")) // DeepSeek
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(prompt);
    Usage {
        input_tokens: prompt - cached,
        cached_input_tokens: cached,
        cache_write_tokens: 0,
        output_tokens: http::u64_at(u, "/completion_tokens"),
        cost_usd: None,
    }
}

/// Renders the log as Chat Completions messages for a tier.
///
/// In tier A, `ChainCall`s become assistant `tool_calls` and `ChainResult`s
/// become `tool` messages; missing ids are synthesized deterministically
/// (`call_pm<n>`) so the prefix stays cacheable. A call left without a result
/// gets a placeholder `tool` message, since the API requires one. In tiers B
/// and C chains are plain assistant text and results are user text.
/// Consecutive user (or assistant) texts are merged for strict templates.
///
/// `images: false` replaces a result's images with a text note.
pub(crate) fn render_messages(log: &[Message], tier: Tier, images: bool) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut open: Option<String> = None;
    let mut n_calls = 0usize;

    let close_open = |out: &mut Vec<Value>, open: &mut Option<String>| {
        if let Some(id) = open.take() {
            out.push(json!({"role": "tool", "tool_call_id": id, "content": "(no result)"}));
        }
    };

    for m in log {
        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        match &m.content {
            MessageContent::ChainResult {
                text,
                is_error,
                images: imgs,
                ..
            } => {
                let mut text = result_text(text, *is_error);
                if !imgs.is_empty() && !images {
                    text.push('\n');
                    text.push_str(&Image::text_note(imgs, "this model is set to text only"));
                }
                match open.take() {
                    Some(id) if tier == Tier::Tool => {
                        out.push(json!({"role": "tool", "tool_call_id": id, "content": text}))
                    }
                    _ => push_text(&mut out, "user", &text),
                }
                if images {
                    push_images(&mut out, imgs);
                }
            }
            MessageContent::ChainCall { call_id, input } => {
                close_open(&mut out, &mut open);
                n_calls += 1;
                if tier == Tier::Tool {
                    let id = call_id
                        .clone()
                        .unwrap_or_else(|| format!("call_pm{n_calls}"));
                    let arguments = match input {
                        Value::String(s) => s.clone(),
                        v => v.to_string(),
                    };
                    let call = json!({"id": id, "type": "function", "function": {"name": RUN_CHAIN_TOOL, "arguments": arguments}});
                    match out.last_mut() {
                        Some(last)
                            if last["role"] == "assistant" && last.get("tool_calls").is_none() =>
                        {
                            last["tool_calls"] = json!([call]);
                        }
                        _ => out.push(
                            json!({"role": "assistant", "content": null, "tool_calls": [call]}),
                        ),
                    }
                    open = Some(id);
                } else {
                    push_text(&mut out, "assistant", &chain_as_text(input, tier));
                }
            }
            MessageContent::Text { text } => {
                close_open(&mut out, &mut open);
                push_text(&mut out, role, text);
            }
        }
    }
    close_open(&mut out, &mut open);
    out
}

fn push_text(out: &mut Vec<Value>, role: &str, text: &str) {
    let prev = out
        .last_mut()
        .filter(|l| l["role"] == role && l.get("tool_calls").is_none())
        .and_then(|l| l.get_mut("content"));
    match prev {
        Some(Value::String(prev)) => *prev = format!("{prev}\n\n{text}"),
        Some(Value::Array(parts)) => parts.push(json!({"type": "text", "text": text})),
        _ => out.push(json!({"role": role, "content": text})),
    }
}

/// Images as `image_url` parts of a user message: the last message when it
/// is the user's (tiers B and C), else a new one after the `tool` result.
fn push_images(out: &mut Vec<Value>, images: &[Image]) {
    if images.is_empty() {
        return;
    }
    let parts = images.iter().map(|i| {
        json!({"type": "image_url", "image_url": {"url": format!("data:{};base64,{}", i.media_type, i.data)}})
    });
    match out.last_mut().filter(|l| l["role"] == "user") {
        Some(last) => {
            let mut content = match last["content"].take() {
                Value::String(s) => vec![json!({"type": "text", "text": s})],
                Value::Array(a) => a,
                _ => Vec::new(),
            };
            content.extend(parts);
            last["content"] = Value::Array(content);
        }
        None => {
            let mut content = vec![json!({"type": "text", "text": "Images from the chain result above:"})];
            content.extend(parts);
            out.push(json!({"role": "user", "content": content}));
        }
    }
}

pub(crate) fn result_text(text: &str, is_error: bool) -> String {
    if is_error {
        format!("Error: {text}")
    } else {
        text.to_string()
    }
}

/// A logged chain as assistant text: a fenced block for tier C, bare JSON
/// for tier B.
pub(crate) fn chain_as_text(input: &Value, tier: Tier) -> String {
    let body = match input {
        Value::String(s) => s.clone(),
        v => v.to_string(),
    };
    if tier == Tier::Text {
        format!("```json\n{body}\n```")
    } else {
        body
    }
}

/// A fresh id for a chain that did not come with one.
pub(crate) fn new_call_id() -> String {
    format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..24])
}

/// Tool-call arguments to a chain value. Unparseable arguments go through the
/// tolerant parser; if that fails too, the raw string is passed on so the
/// executor's validation reports it back to the model.
pub(crate) fn tool_input(args: &str) -> Value {
    match serde_json::from_str::<Value>(args) {
        Ok(v) => parse::normalize_chain(v.clone()).unwrap_or(v),
        Err(_) => parse::parse_chain(args)
            .map(|p| p.chain)
            .unwrap_or_else(|_| Value::String(args.to_string())),
    }
}

/// What a reply means.
pub(crate) enum Interpreted {
    Done(ModelOutput),
    /// Meant to be a chain but did not parse: worth one repair request.
    NeedsRepair {
        text: String,
        error: String,
    },
}

/// Turns text into a chain if it holds one (tiers B/C, and tier A's safety
/// net), otherwise prose.
pub(crate) fn interpret_text(text: String, tier: Tier) -> Result<Interpreted, ModelError> {
    if text.trim().is_empty() {
        return Err(ModelError::BadResponse(
            "the model returned an empty reply".into(),
        ));
    }
    let chainish = parse::looks_like_chain(&text) && text.contains("steps");
    match parse::parse_chain(&text) {
        Ok(p) if tier != Tier::Tool || chainish => {
            if p.truncated {
                tracing::warn!("chain was cut off; running its complete steps");
            }
            Ok(Interpreted::Done(ModelOutput::ToolCall {
                call_id: new_call_id(),
                input: p.chain,
            }))
        }
        Err(error) if tier == Tier::Schema || (tier == Tier::Text && chainish) => {
            Ok(Interpreted::NeedsRepair { text, error })
        }
        _ => Ok(Interpreted::Done(ModelOutput::Text { text })),
    }
}

fn interpret(raw: Raw, tier: Tier) -> Result<Interpreted, ModelError> {
    if let Some(call) = raw
        .calls
        .into_iter()
        .find(|c| !c.arguments.trim().is_empty() || c.name == RUN_CHAIN_TOOL)
    {
        if call.name != RUN_CHAIN_TOOL {
            tracing::warn!(
                "model called unknown tool `{}`; treating it as run_chain",
                call.name
            );
        }
        return Ok(Interpreted::Done(ModelOutput::ToolCall {
            call_id: call.id.unwrap_or_else(new_call_id),
            input: tool_input(&call.arguments),
        }));
    }
    if raw.text.trim().is_empty() && raw.finish_reason.as_deref() == Some("length") {
        return Err(ModelError::OutputLimit(
            "the output token limit was reached before the model answered".into(),
        ));
    }
    interpret_text(raw.text, tier)
}

#[async_trait]
impl ModelAdapter for OpenAiAdapter {
    fn id(&self) -> String {
        format!("{}:{}", self.provider, self.model)
    }

    fn tier(&self) -> Tier {
        self.current_tier()
    }

    /// OpenAI and OpenRouter cache prompt prefixes automatically; vLLM,
    /// SGLang, llama.cpp and Ollama reuse the KV cache for a shared prefix.
    fn supports_prompt_cache(&self) -> bool {
        true
    }

    fn context_window(&self) -> u32 {
        self.context_window
    }

    async fn complete(
        &self,
        req: ModelRequest<'_>,
        sink: &dyn StreamSink,
    ) -> Result<ModelResponse, ModelError> {
        let (raw, tier) = self.run(&req, sink).await?;
        let mut usage = self.usage(&raw);
        let stop_reason = raw.finish_reason.clone();
        match interpret(raw, tier)? {
            Interpreted::Done(output) => Ok(ModelResponse {
                output,
                usage,
                stop_reason,
            }),
            Interpreted::NeedsRepair { text, error } => {
                tracing::info!("chain did not parse ({error}); sending one repair request");
                let mut log = req.log.to_vec();
                log.push(Message::assistant(text));
                log.push(Message::user(parse::repair_prompt(&error)));
                let retry = ModelRequest { log: &log, ..req };
                let (raw2, tier2) = self.run(&retry, sink).await?;
                http::add_usage(&mut usage, &self.usage(&raw2));
                let stop_reason = raw2.finish_reason.clone();
                let output = match interpret(raw2, tier2)? {
                    Interpreted::Done(o) => o,
                    Interpreted::NeedsRepair { text, .. } => ModelOutput::Text { text },
                };
                Ok(ModelResponse {
                    output,
                    usage,
                    stop_reason,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests;
