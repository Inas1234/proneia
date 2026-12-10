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
    ChainResult { call_id: Option<String>, text: String, is_error: bool },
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
    async fn complete(&self, req: ModelRequest<'_>, sink: &dyn StreamSink) -> Result<ModelResponse, ModelError>;
}
