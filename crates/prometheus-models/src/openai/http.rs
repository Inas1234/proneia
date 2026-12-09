//! HTTP plumbing shared by the OpenAI-compatible and Gemini adapters:
//! client setup, tier config, error classification, retry timing and cost.

use std::time::Duration;

use prometheus_protocol::config::ProviderConfig;
use prometheus_protocol::{ModelError, Tier, Usage};
use reqwest::header::HeaderMap;
use serde_json::Value;

/// Retries for retryable failures that happen before any output streamed.
pub(crate) const MAX_RETRIES: u32 = 2;
/// Longer server-requested waits are returned to the caller instead.
pub(crate) const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);

pub(crate) fn client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        // Local models can take minutes to process a long prompt before the
        // first byte; this bounds silence between chunks, not the whole call.
        .read_timeout(Duration::from_secs(600))
        .user_agent(concat!("prometheus/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

/// `tool`/`schema`/`text`, also `a`/`b`/`c`.
pub(crate) fn parse_tier(s: &str) -> anyhow::Result<Tier> {
    match s.trim().to_ascii_lowercase().as_str() {
        "tool" | "tools" | "a" => Ok(Tier::Tool),
        "schema" | "json" | "structured" | "b" => Ok(Tier::Schema),
        "text" | "plain" | "c" => Ok(Tier::Text),
        other => anyhow::bail!("unknown tier `{other}` (expected tool, schema or text)"),
    }
}

pub(crate) fn tier_to_u8(t: Tier) -> u8 {
    match t {
        Tier::Tool => 0,
        Tier::Schema => 1,
        Tier::Text => 2,
    }
}

pub(crate) fn tier_from_u8(v: u8) -> Tier {
    match v {
        0 => Tier::Tool,
        1 => Tier::Schema,
        _ => Tier::Text,
    }
}

/// First non-empty env var among `names`.
pub(crate) fn env_key(names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| {
        std::env::var(n)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

/// The system prompt for a tier: tier C gets the plain-text chain protocol
/// and the allowed `do` values; tier B gets a one-line reminder.
pub(crate) fn system_for_tier(system: &str, tier: Tier, chain_schema: &Value) -> String {
    match tier {
        Tier::Tool => system.to_string(),
        Tier::Schema => format!(
            "{system}\n\nReply with one JSON object that matches the response schema: a chain with a \"steps\" array. \
             To answer without running anything, send a chain whose only step is `finish`."
        ),
        Tier::Text => {
            let mut s = format!("{system}\n\n{}", crate::parse::text_tier_instructions());
            let verbs: Vec<&str> = chain_schema
                .pointer("/properties/steps/items/properties/do/enum")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if !verbs.is_empty() {
                s.push_str(&format!(
                    "\n\nAllowed values of \"do\": {}.",
                    verbs.join(", ")
                ));
            }
            s
        }
    }
}

/// `retry-after` (seconds) or `retry-after-ms`.
pub(crate) fn retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    let get = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(str::trim);
    if let Some(ms) = get("retry-after-ms").and_then(|v| v.parse::<f64>().ok()) {
        return Some((ms / 1000.0).ceil() as u64);
    }
    get("retry-after")
        .and_then(|v| v.parse::<f64>().ok())
        .map(|s| s.ceil() as u64)
}

/// Gemini puts the wait in the body: `"retryDelay": "37s"`.
fn retry_delay_in_body(body: &str) -> Option<u64> {
    let v: Value = serde_json::from_str(body).ok()?;
    let details = v.pointer("/error/details")?.as_array()?;
    details.iter().find_map(|d| {
        let s = d.get("retryDelay")?.as_str()?;
        s.trim_end_matches('s')
            .parse::<f64>()
            .ok()
            .map(|f| f.ceil() as u64)
    })
}

/// The human-readable message from a provider error body.
pub(crate) fn error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        let msg = v
            .pointer("/error/message")
            .or_else(|| v.get("error").filter(|e| e.is_string()))
            .or_else(|| v.get("message"))
            .or_else(|| v.get("detail"))
            .and_then(Value::as_str);
        if let Some(m) = msg {
            return m.to_string();
        }
    }
    let t = body.trim();
    if t.chars().count() > 400 {
        format!("{}…", t.chars().take(400).collect::<String>())
    } else {
        t.to_string()
    }
}

pub(crate) fn is_context_overflow(body: &str) -> bool {
    let b = body.to_ascii_lowercase();
    [
        "context_length_exceeded",
        "maximum context length",
        "context length",
        "context window",
        "context size",
        "exceed_context_size",
        "prompt is too long",
        "too many tokens",
        "input token count",
        "exceeds the maximum number of tokens",
        "reduce the length",
    ]
    .iter()
    .any(|p| b.contains(p))
}

/// Maps an HTTP error status and body to a `ModelError`.
pub(crate) fn classify_status(status: u16, retry_after: Option<u64>, body: &str) -> ModelError {
    let msg = error_message(body);
    let lower = body.to_ascii_lowercase();
    if status == 401
        || status == 403
        || lower.contains("api key not valid")
        || lower.contains("invalid api key")
        || lower.contains("incorrect api key")
        || lower.contains("api_key_invalid")
    {
        return ModelError::Auth(msg);
    }
    if status == 429 || lower.contains("resource_exhausted") {
        if lower.contains("insufficient_quota") || lower.contains("billing") {
            return ModelError::Other(format!("quota exhausted: {msg}"));
        }
        return ModelError::RateLimited {
            retry_after_secs: retry_after.or_else(|| retry_delay_in_body(body)),
        };
    }
    if matches!(status, 400 | 413 | 422) && is_context_overflow(body) {
        return ModelError::ContextOverflow(msg);
    }
    if matches!(status, 408 | 500 | 502 | 503 | 504 | 520..=529) {
        return ModelError::Overloaded(format!("HTTP {status}: {msg}"));
    }
    ModelError::Other(format!("HTTP {status}: {msg}"))
}

pub(crate) fn network_error(e: &reqwest::Error, base_url: &str) -> ModelError {
    if e.is_connect() {
        ModelError::Network(format!(
            "cannot reach {base_url} (is the server running?): {e}"
        ))
    } else if e.is_timeout() {
        ModelError::Network(format!("timed out talking to {base_url}: {e}"))
    } else {
        ModelError::Network(e.to_string())
    }
}

/// How long to wait before retry `attempt` (0-based), or `None` to give up.
pub(crate) fn retry_wait(err: &ModelError, attempt: u32) -> Option<Duration> {
    if attempt >= MAX_RETRIES || !err.is_retryable() {
        return None;
    }
    let wait = match err {
        ModelError::RateLimited {
            retry_after_secs: Some(s),
        } => Duration::from_secs(*s),
        _ => Duration::from_millis(1000 << attempt),
    };
    (wait <= MAX_RETRY_WAIT).then_some(wait)
}

/// Per-million-token prices from config.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Prices {
    input: Option<f64>,
    cached: Option<f64>,
    output: Option<f64>,
}

impl Prices {
    pub(crate) fn from_cfg(cfg: &ProviderConfig) -> Self {
        Self {
            input: cfg.price_input,
            cached: cfg.price_cached_input,
            output: cfg.price_output,
        }
    }

    /// `None` unless at least one price is configured.
    pub(crate) fn cost(&self, u: &Usage) -> Option<f64> {
        if self.input.is_none() && self.output.is_none() && self.cached.is_none() {
            return None;
        }
        let input = self.input.unwrap_or(0.0);
        let cached = self.cached.unwrap_or(input);
        let total = (u.input_tokens + u.cache_write_tokens) as f64 * input
            + u.cached_input_tokens as f64 * cached
            + u.output_tokens as f64 * self.output.unwrap_or(0.0);
        Some(total / 1_000_000.0)
    }
}

pub(crate) fn add_usage(into: &mut Usage, u: &Usage) {
    into.input_tokens += u.input_tokens;
    into.cached_input_tokens += u.cached_input_tokens;
    into.cache_write_tokens += u.cache_write_tokens;
    into.output_tokens += u.output_tokens;
    into.cost_usd = match (into.cost_usd, u.cost_usd) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
    };
}

pub(crate) fn u64_at(v: &Value, path: &str) -> u64 {
    v.pointer(path).and_then(Value::as_u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_errors() {
        assert!(
            matches!(classify_status(401, None, r#"{"error":{"message":"bad key"}}"#), ModelError::Auth(m) if m == "bad key")
        );
        assert!(matches!(
            classify_status(429, Some(7), "{}"),
            ModelError::RateLimited {
                retry_after_secs: Some(7)
            }
        ));
        assert!(matches!(
            classify_status(
                429,
                None,
                r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#
            ),
            ModelError::Other(_)
        ));
        let gem = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"quota","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"37s"}]}}"#;
        assert!(matches!(
            classify_status(429, None, gem),
            ModelError::RateLimited {
                retry_after_secs: Some(37)
            }
        ));
        let ctx = r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, you requested 9000 tokens","code":"context_length_exceeded"}}"#;
        assert!(matches!(
            classify_status(400, None, ctx),
            ModelError::ContextOverflow(_)
        ));
        let llama = r#"{"error":{"code":400,"message":"the request exceeds the available context size, try increasing it","type":"exceed_context_size_error"}}"#;
        assert!(matches!(
            classify_status(400, None, llama),
            ModelError::ContextOverflow(_)
        ));
        assert!(matches!(
            classify_status(503, None, "busy"),
            ModelError::Overloaded(_)
        ));
        assert!(matches!(
            classify_status(
                400,
                None,
                r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#
            ),
            ModelError::Auth(_)
        ));
        assert!(matches!(
            classify_status(404, None, "nope"),
            ModelError::Other(_)
        ));
    }

    #[test]
    fn retry_policy() {
        assert_eq!(
            retry_wait(
                &ModelError::RateLimited {
                    retry_after_secs: Some(3)
                },
                0
            ),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            retry_wait(
                &ModelError::RateLimited {
                    retry_after_secs: Some(600)
                },
                0
            ),
            None
        );
        assert_eq!(
            retry_wait(&ModelError::Overloaded("x".into()), 1),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            retry_wait(&ModelError::Overloaded("x".into()), MAX_RETRIES),
            None
        );
        assert_eq!(retry_wait(&ModelError::Auth("x".into()), 0), None);
    }

    #[test]
    fn cost_only_with_prices() {
        let u = Usage {
            input_tokens: 1_000_000,
            cached_input_tokens: 2_000_000,
            cache_write_tokens: 0,
            output_tokens: 500_000,
            cost_usd: None,
        };
        assert_eq!(Prices::default().cost(&u), None);
        let p = Prices {
            input: Some(1.0),
            cached: Some(0.1),
            output: Some(4.0),
        };
        assert!((p.cost(&u).unwrap() - (1.0 + 0.2 + 2.0)).abs() < 1e-9);
    }
}
