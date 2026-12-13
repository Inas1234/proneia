//! Gemini API adapter (`generativelanguage.googleapis.com`), streaming with
//! `models/{model}:streamGenerateContent?alt=sse`.
//!
//! Delivery tiers:
//! - A `tool`: one `run_chain` function declaration, `functionCallingConfig`
//!   mode AUTO. The chain schema is cut down to Gemini's OpenAPI subset by
//!   [`sanitize_schema`].
//! - B `schema`: `responseMimeType: application/json` plus `responseSchema`.
//! - C `text`: one fenced json block, parsed with [`crate::parse`].
//!
//! As in the OpenAI adapter, a parsed chain is returned as
//! `ModelOutput::ToolCall`, and if the model rejects function calling or
//! system instructions (Gemma models on the Gemini API) the adapter falls
//! back to text chains and/or an inlined system prompt, unless a tier is
//! forced in config.
//!
//! Thought signatures: Gemini 3 requires the `thoughtSignature` of each
//! function call to be sent back with it. The adapter remembers them by call
//! id; for calls it did not see (a resumed session) it sends Google's
//! documented placeholder that skips validation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use proneia_protocol::config::ProviderConfig;
use proneia_protocol::schema::{RUN_CHAIN_DESCRIPTION, RUN_CHAIN_TOOL};
use proneia_protocol::{
    Image, Message, MessageContent, ModelAdapter, ModelError, ModelOutput, ModelRequest, ModelResponse,
    Role, StreamSink, Tier, Usage,
};
use serde_json::{Map, Value, json};

use crate::openai::http::{self, Prices};
use crate::openai::sse::SseDecoder;
use crate::openai::{Interpreted, chain_as_text, interpret_text, result_text};
use crate::parse;

pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Google's documented placeholder for function calls whose real thought
/// signature is unknown.
const DUMMY_SIGNATURE: &str = "skip_thought_signature_validator";

pub fn build(model: &str, cfg: &ProviderConfig) -> anyhow::Result<Arc<dyn ModelAdapter>> {
    Ok(Arc::new(GeminiAdapter::new(model, cfg)?))
}

/// Context window by model name when the config has none.
pub fn default_context_window(model: &str) -> u32 {
    let m = model.to_ascii_lowercase();
    if m.contains("gemini-1.5-pro") {
        2_097_152
    } else if m.starts_with("gemma") {
        131_072
    } else {
        1_048_576
    }
}

/// `gemini-2.5-flash` -> 2.5, `gemini-3-pro-preview` -> 3.0.
pub(crate) fn version(model: &str) -> Option<f32> {
    let rest = model.strip_prefix("gemini-")?;
    let v: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    v.trim_end_matches('.').parse().ok()
}

#[derive(Debug, Clone, Default)]
struct CallMeta {
    /// Gemini gave this id itself, so it is sent back.
    real_id: bool,
    signature: Option<String>,
}

pub struct GeminiAdapter {
    model: String,
    base_url: String,
    api_key: Option<String>,
    key_names: String,
    headers: std::collections::BTreeMap<String, String>,
    forced_tier: Option<Tier>,
    tier: AtomicU8,
    /// The model rejected `systemInstruction`; inline it into the first turn.
    inline_system: AtomicBool,
    context_window: u32,
    prices: Prices,
    client: reqwest::Client,
    calls: Mutex<HashMap<String, CallMeta>>,
    /// Send images; `ProviderConfig.images`, default yes.
    images: bool,
    thinking: proneia_protocol::config::ThinkingEffort,
}

impl GeminiAdapter {
    pub fn new(model: &str, cfg: &ProviderConfig) -> anyhow::Result<Self> {
        let model = model.strip_prefix("models/").unwrap_or(model).to_string();
        let names: Vec<String> = match &cfg.api_key_env {
            Some(env) => vec![env.clone()],
            None => vec!["GEMINI_API_KEY".into(), "GOOGLE_API_KEY".into()],
        };
        let api_key = http::env_key(&names.iter().map(String::as_str).collect::<Vec<_>>())
            .or_else(|| crate::auth::resolve_api_key("gemini", cfg));
        let forced_tier = cfg.tier.as_deref().map(http::parse_tier).transpose()?;
        Ok(Self {
            base_url: cfg
                .base_url
                .clone()
                .unwrap_or_else(|| DEFAULT_BASE_URL.into())
                .trim_end_matches('/')
                .to_string(),
            api_key,
            key_names: names.join(" or "),
            headers: cfg.headers.clone(),
            forced_tier,
            tier: AtomicU8::new(http::tier_to_u8(forced_tier.unwrap_or(Tier::Tool))),
            inline_system: AtomicBool::new(model.starts_with("gemma")),
            context_window: cfg
                .context_window
                .unwrap_or_else(|| default_context_window(&model)),
            prices: Prices::from_cfg(cfg),
            client: http::client()?,
            calls: Mutex::new(HashMap::new()),
            images: cfg.images.unwrap_or(true),
            thinking: cfg.thinking.unwrap_or_default(),
            model,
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

    fn needs_signatures(&self) -> bool {
        version(&self.model).is_some_and(|v| v >= 3.0)
    }

    fn supports_thinking(&self) -> bool {
        version(&self.model).is_some_and(|v| v >= 2.5)
    }

    /// The JSON body for one `streamGenerateContent` call.
    pub fn request_body(&self, req: &ModelRequest<'_>, tier: Tier) -> Value {
        let system = http::system_for_tier(req.system, tier, req.chain_schema);
        let mut contents = self.render_contents(req.log, tier);
        let mut body = json!({});
        if self.inline_system.load(Ordering::Relaxed) {
            let part = json!({"text": format!("<instructions>\n{system}\n</instructions>")});
            match contents.first_mut().filter(|c| c["role"] == "user") {
                Some(first) => {
                    if let Some(parts) = first["parts"].as_array_mut() {
                        parts.insert(0, part);
                    }
                }
                None => contents.insert(0, json!({"role": "user", "parts": [part]})),
            }
        } else {
            body["systemInstruction"] = json!({"parts": [{"text": system}]});
        }
        body["contents"] = json!(contents);
        let mut gen_cfg = json!({"maxOutputTokens": req.max_output_tokens});
        match tier {
            Tier::Tool => {
                body["tools"] = json!([{"functionDeclarations": [{
                    "name": RUN_CHAIN_TOOL,
                    "description": RUN_CHAIN_DESCRIPTION,
                    "parameters": sanitize_schema(req.chain_schema),
                }]}]);
                body["toolConfig"] = json!({"functionCallingConfig": {"mode": "AUTO"}});
            }
            Tier::Schema => {
                gen_cfg["responseMimeType"] = json!("application/json");
                gen_cfg["responseSchema"] = sanitize_schema(req.chain_schema);
            }
            Tier::Text => {}
        }
        if self.supports_thinking() {
            use proneia_protocol::config::ThinkingEffort;
            let mut tc = json!({"includeThoughts": true});
            let e = crate::thinking::thinking_options("gemini", &self.model).resolve(self.thinking);
            if e != ThinkingEffort::Auto {
                match crate::thinking::gemini_budget(&self.model, e) {
                    Some(b) => tc["thinkingBudget"] = json!(b),
                    None => tc["thinkingLevel"] = json!(e.label()),
                }
            }
            gen_cfg["thinkingConfig"] = tc;
        }
        body["generationConfig"] = gen_cfg;
        body
    }

    /// Renders the log as Gemini `contents`. Consecutive turns of one role
    /// are merged into one content with several parts.
    fn render_contents(&self, log: &[Message], tier: Tier) -> Vec<Value> {
        let calls = self.calls.lock().map(|c| c.clone()).unwrap_or_default();
        let mut out: Vec<Value> = Vec::new();
        // An unanswered function call: `Some(id to send back, if any)`.
        let mut open: Option<Option<String>> = None;

        fn close(out: &mut Vec<Value>, open: &mut Option<Option<String>>) {
            if let Some(id) = open.take() {
                push_part(out, "user", function_response(id, "(no result)", false));
            }
        }

        for m in log {
            let role = match m.role {
                Role::User => "user",
                Role::Assistant => "model",
            };
            match &m.content {
                MessageContent::ChainResult {
                    text,
                    is_error,
                    images,
                    ..
                } => {
                    let mut text = text.clone();
                    if !images.is_empty() && !self.images {
                        text.push('\n');
                        text.push_str(&Image::text_note(images, "this model is set to text only"));
                    }
                    match open.take() {
                        Some(id) => {
                            push_part(&mut out, "user", function_response(id, &text, *is_error))
                        }
                        None => push_part(
                            &mut out,
                            "user",
                            json!({"text": result_text(&text, *is_error)}),
                        ),
                    }
                    // Images ride in the same user turn, after the response.
                    if self.images {
                        for img in images {
                            push_part(
                                &mut out,
                                "user",
                                json!({"inlineData": {"mimeType": img.media_type, "data": img.data}}),
                            );
                        }
                    }
                }
                MessageContent::ChainCall { call_id, input } => {
                    close(&mut out, &mut open);
                    if tier == Tier::Tool && input.is_object() {
                        let meta = call_id
                            .as_ref()
                            .and_then(|id| calls.get(id))
                            .cloned()
                            .unwrap_or_default();
                        let sent_id = call_id.clone().filter(|_| meta.real_id);
                        let mut fc = json!({"name": RUN_CHAIN_TOOL, "args": input});
                        if let Some(id) = &sent_id {
                            fc["id"] = json!(id);
                        }
                        let mut part = json!({"functionCall": fc});
                        let sig = meta.signature.or_else(|| {
                            self.needs_signatures().then(|| DUMMY_SIGNATURE.to_string())
                        });
                        if let Some(s) = sig {
                            part["thoughtSignature"] = json!(s);
                        }
                        push_part(&mut out, "model", part);
                        open = Some(sent_id);
                    } else {
                        let as_text = if tier == Tier::Tool { Tier::Text } else { tier };
                        push_part(
                            &mut out,
                            "model",
                            json!({"text": chain_as_text(input, as_text)}),
                        );
                    }
                }
                MessageContent::Text { text } => {
                    close(&mut out, &mut open);
                    push_part(&mut out, role, json!({"text": text}));
                }
            }
        }
        close(&mut out, &mut open);
        out
    }

    async fn run(
        &self,
        req: &ModelRequest<'_>,
        sink: &dyn StreamSink,
    ) -> Result<(GemRaw, Tier), ModelError> {
        let mut attempt = 0;
        loop {
            let tier = self.current_tier();
            match self.send(&self.request_body(req, tier), sink).await {
                Ok(raw) => return Ok((raw, tier)),
                Err(Failure::Rejected { msg, tools, system }) => {
                    let can_drop_tools = tools && tier == Tier::Tool && self.forced_tier.is_none();
                    let can_inline = system && !self.inline_system.load(Ordering::Relaxed);
                    if !can_drop_tools && !can_inline {
                        return Err(ModelError::Other(msg));
                    }
                    if can_drop_tools {
                        tracing::warn!(model = %self.model, "model rejected function calling, using plain-text chains: {msg}");
                        self.tier
                            .store(http::tier_to_u8(Tier::Text), Ordering::Relaxed);
                    }
                    if can_inline {
                        tracing::warn!(model = %self.model, "model rejected systemInstruction, inlining it: {msg}");
                        self.inline_system.store(true, Ordering::Relaxed);
                    }
                }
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

    async fn send(&self, body: &Value, sink: &dyn StreamSink) -> Result<GemRaw, Failure> {
        let Some(key) = &self.api_key else {
            return Err(Failure::early(ModelError::Auth(format!(
                "{} is not set (needed for provider `gemini`)",
                self.key_names
            ))));
        };
        let url = format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            self.base_url, self.model
        );
        let mut rb = self
            .client
            .post(&url)
            .header("x-goog-api-key", key)
            .json(body);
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
            let msg = http::error_message(&text);
            let lower = msg.to_ascii_lowercase();
            if status.as_u16() == 400 && !http::is_context_overflow(&text) {
                let tools = lower.contains("function calling") || lower.contains("tool");
                let system =
                    lower.contains("developer instruction") || lower.contains("system instruction");
                if tools || system {
                    return Err(Failure::Rejected { msg, tools, system });
                }
            }
            return Err(Failure::early(http::classify_status(
                status.as_u16(),
                retry,
                &text,
            )));
        }
        let mut acc = GemAccumulator::default();
        let mut dec = SseDecoder::new();
        let mut bytes = resp.bytes_stream();
        while let Some(chunk) = bytes.next().await {
            let chunk = chunk.map_err(|e| Failure::Model {
                err: http::network_error(&e, &self.base_url),
                retryable_now: !acc.emitted,
            })?;
            for ev in dec.push(&chunk) {
                acc.on_data(&ev.data, sink).map_err(|err| Failure::Model {
                    err,
                    retryable_now: !acc.emitted,
                })?;
            }
        }
        for ev in dec.finish() {
            acc.on_data(&ev.data, sink).map_err(|err| Failure::Model {
                err,
                retryable_now: false,
            })?;
        }
        Ok(acc.raw)
    }

    fn usage(&self, raw: &GemRaw) -> Usage {
        let mut u = raw
            .usage
            .as_ref()
            .map(usage_from_gemini)
            .unwrap_or_default();
        u.cost_usd = self.prices.cost(&u);
        u
    }

    fn interpret(&self, raw: GemRaw, tier: Tier) -> Result<Interpreted, ModelError> {
        if let Some(reason) = &raw.block_reason {
            return Err(ModelError::BadResponse(format!(
                "prompt blocked by Gemini ({reason})"
            )));
        }
        if let Some(call) = raw.calls.into_iter().next() {
            let real_id = call.id.is_some();
            let call_id = call.id.unwrap_or_else(|| {
                format!("pmg_{}", &uuid::Uuid::new_v4().simple().to_string()[..20])
            });
            if let Ok(mut calls) = self.calls.lock() {
                calls.insert(
                    call_id.clone(),
                    CallMeta {
                        real_id,
                        signature: call.signature,
                    },
                );
            }
            if call.name != RUN_CHAIN_TOOL {
                tracing::warn!(
                    "model called unknown function `{}`; treating it as run_chain",
                    call.name
                );
            }
            let input = parse::normalize_chain(call.args.clone()).unwrap_or(call.args);
            return Ok(Interpreted::Done(ModelOutput::ToolCall { call_id, input }));
        }
        let finish = raw.finish_reason.as_deref().unwrap_or("");
        if matches!(finish, "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL") {
            // Hand it to the executor so the model hears why, like any bad call.
            let why = raw
                .finish_message
                .unwrap_or_else(|| "malformed run_chain call".into());
            return Ok(Interpreted::Done(ModelOutput::ToolCall {
                call_id: crate::openai::new_call_id(),
                input: Value::String(why),
            }));
        }
        if raw.text.trim().is_empty() && finish == "MAX_TOKENS" {
            return Err(ModelError::OutputLimit(
                "the output token limit was reached before the model answered".into(),
            ));
        }
        if raw.text.trim().is_empty() {
            return Err(ModelError::BadResponse(match finish {
                "" | "STOP" => "the model returned an empty reply".into(),
                other => format!("Gemini returned no content (finish reason {other})"),
            }));
        }
        interpret_text(raw.text, tier)
    }
}

fn push_part(out: &mut Vec<Value>, role: &str, part: Value) {
    if let Some(parts) = out
        .last_mut()
        .filter(|c| c["role"] == role)
        .and_then(|c| c["parts"].as_array_mut())
    {
        parts.push(part);
        return;
    }
    out.push(json!({"role": role, "parts": [part]}));
}

fn function_response(id: Option<String>, text: &str, is_error: bool) -> Value {
    let mut response = Map::new();
    response.insert(
        if is_error { "error" } else { "result" }.into(),
        json!(text),
    );
    let mut fr = json!({"name": RUN_CHAIN_TOOL, "response": response});
    if let Some(id) = id {
        fr["id"] = json!(id);
    }
    json!({"functionResponse": fr})
}

/// Usage from `usageMetadata`. Thought tokens are billed as output.
/// `input_tokens` excludes the implicitly cached part of the prompt.
pub(crate) fn usage_from_gemini(u: &Value) -> Usage {
    let prompt = http::u64_at(u, "/promptTokenCount") + http::u64_at(u, "/toolUsePromptTokenCount");
    let cached = http::u64_at(u, "/cachedContentTokenCount").min(prompt);
    Usage {
        input_tokens: prompt - cached,
        cached_input_tokens: cached,
        cache_write_tokens: 0,
        output_tokens: http::u64_at(u, "/candidatesTokenCount")
            + http::u64_at(u, "/thoughtsTokenCount"),
        cost_usd: None,
    }
}

enum Failure {
    /// 400 saying the model cannot do function calling and/or system instructions.
    Rejected {
        msg: String,
        tools: bool,
        system: bool,
    },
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

#[derive(Debug, Clone, PartialEq)]
struct GemCall {
    id: Option<String>,
    name: String,
    args: Value,
    signature: Option<String>,
}

#[derive(Debug, Default)]
struct GemRaw {
    text: String,
    calls: Vec<GemCall>,
    finish_reason: Option<String>,
    finish_message: Option<String>,
    block_reason: Option<String>,
    usage: Option<Value>,
}

#[derive(Default)]
struct GemAccumulator {
    raw: GemRaw,
    emitted: bool,
}

impl GemAccumulator {
    fn on_data(&mut self, data: &str, sink: &dyn StreamSink) -> Result<(), ModelError> {
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let v: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("skipping unparseable Gemini chunk ({e}): {data:.200}");
                return Ok(());
            }
        };
        // A stream can also be a JSON array of responses (no `alt=sse`).
        match v {
            Value::Array(items) => items.iter().try_for_each(|i| self.on_chunk(i, sink)),
            v => self.on_chunk(&v, sink),
        }
    }

    fn on_chunk(&mut self, v: &Value, sink: &dyn StreamSink) -> Result<(), ModelError> {
        if let Some(err) = v.get("error").filter(|e| e.is_object()) {
            let status = err
                .get("code")
                .and_then(Value::as_u64)
                .and_then(|c| u16::try_from(c).ok())
                .unwrap_or(500);
            return Err(http::classify_status(
                status,
                None,
                &json!({"error": err}).to_string(),
            ));
        }
        if let Some(u) = v.get("usageMetadata").filter(|u| u.is_object()) {
            self.raw.usage = Some(u.clone());
        }
        if let Some(r) = v
            .pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
        {
            self.raw.block_reason = Some(r.to_string());
        }
        let Some(cand) = v
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            return Ok(());
        };
        if let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) {
            for p in parts {
                if let Some(fc) = p.get("functionCall") {
                    self.raw.calls.push(GemCall {
                        id: fc
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                        name: fc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        args: fc.get("args").cloned().unwrap_or_else(|| json!({})),
                        signature: p
                            .get("thoughtSignature")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                } else if let Some(t) = p
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                {
                    self.emitted = true;
                    if p.get("thought").and_then(Value::as_bool) == Some(true) {
                        sink.thinking_delta(t);
                    } else {
                        sink.text_delta(t);
                        self.raw.text.push_str(t);
                    }
                }
            }
        }
        if let Some(f) = cand.get("finishReason").and_then(Value::as_str) {
            self.raw.finish_reason = Some(f.to_string());
        }
        if let Some(m) = cand.get("finishMessage").and_then(Value::as_str) {
            self.raw.finish_message = Some(m.to_string());
        }
        Ok(())
    }
}

#[async_trait]
impl ModelAdapter for GeminiAdapter {
    fn id(&self) -> String {
        format!("gemini:{}", self.model)
    }

    fn tier(&self) -> Tier {
        self.current_tier()
    }

    /// Gemini 2.5+ caches repeated prompt prefixes implicitly.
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
        match self.interpret(raw, tier)? {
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
                let output = match self.interpret(raw2, tier2)? {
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

// ---------------------------------------------------------------------------
// Schema sanitizing

/// Cuts a JSON schema down to the OpenAPI 3.0 subset Gemini accepts for
/// function parameters and `responseSchema`:
/// - keeps type, description, properties, required, items, enum (strings
///   only), nullable, numeric/length bounds, title and safe formats;
/// - drops `additionalProperties`, `$schema`, `$ref`, `default`, `examples`
///   and other unsupported keywords;
/// - flattens `anyOf`/`oneOf` to the first non-null variant, marks it
///   `nullable` when a null variant existed, and names the other variants in
///   the description (the harness still accepts them);
/// - turns `type: [x, "null"]` into `type: X, nullable: true`, uppercases
///   types, and drops object properties that would have no properties left.
pub fn sanitize_schema(schema: &Value) -> Value {
    let Value::Object(m) = schema else {
        return schema.clone();
    };
    if let Some(vars) = m
        .get("anyOf")
        .or_else(|| m.get("oneOf"))
        .and_then(Value::as_array)
    {
        return flatten_variants(m, vars);
    }
    if let Some(vars) = m.get("allOf").and_then(Value::as_array) {
        // Merge the parts; later keys win.
        let mut merged = Map::new();
        for v in vars.iter().filter_map(Value::as_object) {
            merged.extend(v.clone());
        }
        merged.extend(
            m.iter()
                .filter(|(k, _)| *k != "allOf")
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        return sanitize_schema(&Value::Object(merged));
    }

    let mut out = Map::new();
    for (k, val) in m {
        match k.as_str() {
            "type" => match val {
                Value::String(t) => {
                    out.insert("type".into(), json!(t.to_ascii_uppercase()));
                }
                Value::Array(ts) => {
                    let non_null: Vec<&str> = ts
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|t| *t != "null")
                        .collect();
                    if let Some(t) = non_null.first() {
                        out.insert("type".into(), json!(t.to_ascii_uppercase()));
                    }
                    if non_null.len() < ts.len() {
                        out.insert("nullable".into(), json!(true));
                    }
                }
                _ => {}
            },
            "properties" => {
                let props: Map<String, Value> = val
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(name, s)| (name.clone(), sanitize_schema(s)))
                    .filter(|(_, s)| !is_empty_object(s))
                    .collect();
                out.insert("properties".into(), Value::Object(props));
            }
            "items" => {
                let item = match val {
                    Value::Array(a) => a.first().cloned().unwrap_or(json!({"type": "string"})),
                    v => v.clone(),
                };
                out.insert("items".into(), sanitize_schema(&item));
            }
            "enum"
                if val
                    .as_array()
                    .is_some_and(|a| a.iter().all(Value::is_string)) =>
            {
                out.insert("enum".into(), val.clone());
            }
            "const" if val.is_string() => {
                out.insert("enum".into(), json!([val]));
            }
            "format"
                if matches!(
                    val.as_str(),
                    Some("enum" | "date-time" | "int32" | "int64" | "float" | "double")
                ) =>
            {
                out.insert("format".into(), val.clone());
            }
            "description" | "nullable" | "required" | "minItems" | "maxItems" | "minimum"
            | "maximum" | "minLength" | "maxLength" | "title" | "minProperties"
            | "maxProperties" | "propertyOrdering" => {
                out.insert(k.clone(), val.clone());
            }
            _ => {}
        }
    }
    if !out.contains_key("type") {
        let inferred = if out.contains_key("properties") {
            Some("OBJECT")
        } else if out.contains_key("items") {
            Some("ARRAY")
        } else if out.contains_key("enum") {
            Some("STRING")
        } else {
            None
        };
        if let Some(t) = inferred {
            out.insert("type".into(), json!(t));
        }
    }
    if out.get("enum").is_some() && out.get("type").and_then(Value::as_str) != Some("STRING") {
        out.remove("enum");
    }
    // `required` may only name properties that survived.
    if let Some(req) = out.get("required").and_then(Value::as_array) {
        let props = out.get("properties").and_then(Value::as_object);
        let kept: Vec<Value> = req
            .iter()
            .filter(|r| {
                r.as_str()
                    .is_some_and(|r| props.is_some_and(|p| p.contains_key(r)))
            })
            .cloned()
            .collect();
        if kept.is_empty() {
            out.remove("required");
        } else {
            out.insert("required".into(), Value::Array(kept));
        }
    }
    Value::Object(out)
}

fn flatten_variants(parent: &Map<String, Value>, vars: &[Value]) -> Value {
    let non_null: Vec<&Value> = vars
        .iter()
        .filter(|v| v.get("type").and_then(Value::as_str) != Some("null"))
        .collect();
    let nullable = non_null.len() < vars.len();
    let Some(first) = non_null.first() else {
        return json!({"type": "STRING", "nullable": true});
    };
    let mut merged = first.as_object().cloned().unwrap_or_default();
    for (k, v) in parent {
        if k != "anyOf" && k != "oneOf" {
            merged.insert(k.clone(), v.clone());
        }
    }
    let mut out = sanitize_schema(&Value::Object(merged));
    if nullable {
        out["nullable"] = json!(true);
    }
    let alts: Vec<String> = non_null[1..].iter().map(|v| describe_type(v)).collect();
    if !alts.is_empty() {
        let desc = out
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let note = format!("also accepts {}", alts.join(" or "));
        out["description"] = json!(if desc.is_empty() {
            note
        } else {
            format!("{desc}; {note}")
        });
    }
    out
}

fn describe_type(v: &Value) -> String {
    match v.get("type").and_then(Value::as_str) {
        Some("array") => match v.pointer("/items/type").and_then(Value::as_str) {
            Some(t) => format!("an array of {t}s"),
            None => "an array".into(),
        },
        Some(t) => format!("a {t}"),
        None => "another shape".into(),
    }
}

fn is_empty_object(s: &Value) -> bool {
    s.get("type").and_then(Value::as_str) == Some("OBJECT")
        && s.get("properties")
            .and_then(Value::as_object)
            .is_none_or(Map::is_empty)
}

#[cfg(test)]
mod tests;
