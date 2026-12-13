//! The model adapter boundary. The harness needs one thing from a model:
//! output that parses as a chain. Adapters deliver the chain schema in the
//! strongest form the model supports (see `Tier`).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    /// A: native tool calling with one tool, `run_chain`.
    Tool,
    /// B: structured output / grammar-constrained decoding.
    Schema,
    /// C: plain text with one fenced json block, tolerant parsing.
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageContent {
    Text { text: String },
    /// The model's chain. `call_id` is set for tier-A tool calls.
    ChainCall { call_id: Option<String>, input: Value },
    /// The harness result for a chain (clean line or surprise report).
    ChainResult {
        call_id: Option<String>,
        text: String,
        is_error: bool,
        /// Images the chain's steps produced (a `screenshot`), sent with the
        /// result. Adapters that cannot send images write
        /// [`Image::text_note`] instead. Masking drops old ones.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
    },
}

/// An image for the model, e.g. a screenshot taken by a step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    /// `image/png`, `image/jpeg`, ...
    pub media_type: String,
    /// The bytes, base64 (standard alphabet, no `data:` prefix).
    pub data: String,
    /// Size in pixels, for token estimates; 0 when unknown.
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    /// Where the full image is saved (workspace-relative when possible),
    /// for routes that cannot show images and for masked results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl Image {
    /// Rough input tokens: about `width × height / 750` for current vision
    /// models, capped near what one image costs after the provider's own
    /// downscaling. 1600 when the size is unknown.
    pub fn estimated_tokens(&self) -> u64 {
        if self.width == 0 || self.height == 0 {
            return 1600;
        }
        (u64::from(self.width) * u64::from(self.height) / 750).clamp(85, 1600)
    }

    /// One line standing in for `images` where they cannot be sent:
    /// `[2 images not shown (this model route takes text only); saved at a.png]`.
    pub fn text_note(images: &[Image], why: &str) -> String {
        let n = images.len();
        let mut paths: Vec<&str> = images.iter().filter_map(|i| i.path.as_deref()).collect();
        paths.dedup();
        let what = if n == 1 { "1 image".to_string() } else { format!("{n} images") };
        let at = if paths.is_empty() {
            String::new()
        } else {
            format!("; saved at {}", paths.join(", "))
        };
        format!("[{what} not shown ({why}){at}]")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: MessageContent,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self { role: Role::User, content: MessageContent::Text { text: text.into() } }
    }
    pub fn assistant(text: impl Into<String>) -> Self {
        Self { role: Role::Assistant, content: MessageContent::Text { text: text.into() } }
    }
}

/// One model call. `system` is the stable, cacheable prefix (system prompt,
/// chain protocol, tool list, repo map, notes); `log` is append-only.
#[derive(Debug, Clone)]
pub struct ModelRequest<'a> {
    pub system: &'a str,
    pub log: &'a [Message],
    /// JSON schema of a chain (input schema of `run_chain` for tier A).
    pub chain_schema: &'a Value,
    pub max_output_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelOutput {
    /// Tier A: a `run_chain` tool call.
    ToolCall { call_id: String, input: Value },
    /// Tier B/C, or a prose answer from any tier.
    Text { text: String },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    /// Billed USD if the adapter knows the price; `None` for subscriptions.
    pub cost_usd: Option<f64>,
}

/// A usage limit the provider reported with a reply: a subscription window
/// (`5h`, `week`) or a per-minute API rate limit (`rpm`, `tpm`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageLimit {
    /// Short name for the status row: `5h`, `week`, `rpm`, `tpm`.
    pub label: String,
    /// Share used, in percent (can pass 100 on overage).
    pub used_pct: f32,
    /// When it resets, in unix seconds, if the provider says.
    #[serde(default)]
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub output: ModelOutput,
    pub usage: Usage,
    pub stop_reason: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("not signed in: {0}")]
    Auth(String),
    #[error("rate limited{}", .retry_after_secs.map(|s| format!(", retry after {s}s")).unwrap_or_default())]
    RateLimited { retry_after_secs: Option<u64> },
    #[error("provider overloaded: {0}")]
    Overloaded(String),
    #[error("context window exceeded: {0}")]
    ContextOverflow(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("bad response from provider: {0}")]
    BadResponse(String),
    /// The reply hit the request's output token limit before it was complete.
    /// Nothing from it is usable; the same call with a higher limit may work.
    #[error("the reply was cut off at the output token limit: {0}")]
    OutputLimit(String),
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Other(String),
}

impl ModelError {
    pub fn is_retryable(&self) -> bool {
        matches!(self, ModelError::RateLimited { .. } | ModelError::Overloaded(_) | ModelError::Network(_))
    }
}

/// Streaming callbacks. Adapters call these as tokens arrive.
pub trait StreamSink: Send + Sync {
    fn text_delta(&self, _text: &str) {}
    fn thinking_delta(&self, _text: &str) {}
    /// Raw `partial_json` chunks of the `run_chain` tool input (tier A), in
    /// order. Concatenated, they are the tool input's JSON text. Adapters
    /// that cannot stream tool input never call it.
    fn tool_input_delta(&self, _partial_json: &str) {}
    /// Usage limits the provider reported (headers, CLI events). Adapters
    /// whose provider reports none never call it.
    fn usage_limits(&self, _limits: &[UsageLimit]) {}
}

/// A no-op sink.
pub struct NullSink;
impl StreamSink for NullSink {}

#[async_trait]
pub trait ModelAdapter: Send + Sync {
    /// `provider:model`, e.g. `anthropic:claude-opus-5-5`.
    fn id(&self) -> String;
    fn tier(&self) -> Tier;
    fn supports_prompt_cache(&self) -> bool;
    fn context_window(&self) -> u32;
    /// The concrete model id the provider resolved an alias to, if known.
    fn resolved_model(&self) -> Option<String> {
        None
    }
    /// Output tokens to ask for when the config sets no limit.
    fn default_output_tokens(&self) -> u32 {
        16_000
    }
    /// The largest output limit the model accepts. A call cut off at the
    /// default is retried once at this size.
    fn max_output_tokens(&self) -> u32 {
        self.default_output_tokens()
    }
    /// The model can search the web on its own during a call (a server-side
    /// tool), so a separate `search` step is not needed.
    fn web_search(&self) -> bool {
        false
    }
    async fn complete(&self, req: ModelRequest<'_>, sink: &dyn StreamSink) -> Result<ModelResponse, ModelError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::ToolOutput;
    use crate::report::StepOutput;

    fn shot() -> Image {
        Image {
            media_type: "image/jpeg".into(),
            data: "AAAA".into(),
            width: 1280,
            height: 800,
            path: Some(".proneia/screenshots/a.png".into()),
        }
    }

    #[test]
    fn chain_result_images_round_trip() {
        let m = Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id: Some("t1".into()),
                text: "chain c1: 1/1 steps as expected".into(),
                is_error: false,
                images: vec![shot()],
            },
        };
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["content"]["images"][0]["media_type"], "image/jpeg");
        assert_eq!(v["content"]["images"][0]["path"], ".proneia/screenshots/a.png");
        let back: Message = serde_json::from_value(v).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn chain_result_without_images_keeps_its_old_shape() {
        let old = r#"{"role":"user","content":{"type":"chain_result","call_id":null,"text":"ok","is_error":false}}"#;
        let m: Message = serde_json::from_str(old).unwrap();
        let MessageContent::ChainResult { images, .. } = &m.content else { panic!() };
        assert!(images.is_empty());
        assert!(!serde_json::to_string(&m).unwrap().contains("images"));
    }

    #[test]
    fn tool_output_images_round_trip_and_default() {
        let t = ToolOutput { output: "saved".into(), exit_code: Some(0), images: vec![shot()] };
        let back: ToolOutput = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back, t);
        let plain: ToolOutput = serde_json::from_str(r#"{"output":"x"}"#).unwrap();
        assert_eq!(plain, ToolOutput::text("x"));
    }

    #[test]
    fn step_output_images_stay_out_of_events() {
        let o = StepOutput {
            shown: "saved".into(),
            total_lines: 1,
            truncated: false,
            log_path: None,
            exit_code: None,
            images: vec![shot()],
        };
        let v = serde_json::to_value(&o).unwrap();
        assert!(v.get("images").is_none());
        let back: StepOutput = serde_json::from_value(v).unwrap();
        assert!(back.images.is_empty());
    }

    #[test]
    fn text_note_names_saved_paths_once() {
        let note = Image::text_note(&[shot(), shot()], "text-only route");
        assert_eq!(note, "[2 images not shown (text-only route); saved at .proneia/screenshots/a.png]");
        assert_eq!(shot().estimated_tokens(), 1365);
    }
}
