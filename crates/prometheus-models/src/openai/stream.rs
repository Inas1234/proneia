//! Accumulates OpenAI-style chat-completion chunks (streamed or not) into
//! text, thinking, tool calls, finish reason and usage.

use prometheus_protocol::{ModelError, StreamSink};
use serde_json::Value;

use super::http;

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct RawCall {
    pub index: Option<u64>,
    pub id: Option<String>,
    pub name: String,
    pub arguments: String,
}

/// Everything one completion produced.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Raw {
    pub text: String,
    pub thinking: String,
    pub calls: Vec<RawCall>,
    pub finish_reason: Option<String>,
    pub usage: Option<Value>,
}

#[derive(Default)]
pub(crate) struct ChatAccumulator {
    raw: Raw,
    think: ThinkFilter,
    /// Any text or thinking was sent to the sink (no silent retry after that).
    pub emitted: bool,
}

impl ChatAccumulator {
    /// Handles one SSE `data:` payload. Returns true on `[DONE]`.
    pub fn on_data(&mut self, data: &str, sink: &dyn StreamSink) -> Result<bool, ModelError> {
        let data = data.trim();
        if data == "[DONE]" {
            return Ok(true);
        }
        if data.is_empty() {
            return Ok(false);
        }
        let v: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("skipping unparseable stream chunk ({e}): {data:.200}");
                return Ok(false);
            }
        };
        self.on_chunk(&v, sink)?;
        Ok(false)
    }

    /// Handles one chunk, or a whole non-streamed `chat.completion` body.
    pub fn on_chunk(&mut self, v: &Value, sink: &dyn StreamSink) -> Result<(), ModelError> {
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            return Err(stream_error(err));
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            self.raw.usage = Some(u.clone());
        }
        let Some(choice) = v
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            return Ok(());
        };
        if let Some(delta) = choice.get("delta").or_else(|| choice.get("message")) {
            for key in ["reasoning_content", "reasoning"] {
                if let Some(t) = delta
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                {
                    self.thinking(t, sink);
                }
            }
            if let Some(t) = delta.get("content").and_then(Value::as_str) {
                for piece in self.think.push(t) {
                    self.piece(piece, sink);
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for c in calls {
                    self.merge_call(c);
                }
            }
        }
        if let Some(f) = choice.get("finish_reason").and_then(Value::as_str) {
            self.raw.finish_reason = Some(f.to_string());
        }
        Ok(())
    }

    pub fn finish(mut self, sink: &dyn StreamSink) -> Raw {
        for piece in self.think.finish() {
            self.piece(piece, sink);
        }
        self.raw
    }

    fn piece(&mut self, p: Piece, sink: &dyn StreamSink) {
        match p {
            Piece::Text(t) if !t.is_empty() => {
                sink.text_delta(&t);
                self.raw.text.push_str(&t);
                self.emitted = true;
            }
            Piece::Thinking(t) if !t.is_empty() => self.thinking(&t, sink),
            _ => {}
        }
    }

    fn thinking(&mut self, t: &str, sink: &dyn StreamSink) {
        sink.thinking_delta(t);
        self.raw.thinking.push_str(t);
        self.emitted = true;
    }

    fn merge_call(&mut self, c: &Value) {
        let index = c.get("index").and_then(Value::as_u64);
        let id = c
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let f = c.get("function").unwrap_or(&Value::Null);
        let name = f.get("name").and_then(Value::as_str).unwrap_or("");
        let args = match f.get("arguments") {
            Some(Value::String(s)) => s.clone(),
            Some(v @ Value::Object(_)) => v.to_string(), // non-standard servers
            _ => String::new(),
        };
        let pos = match index {
            Some(i) => self.raw.calls.iter().position(|k| k.index == Some(i)),
            // No index: a new id starts a new call, otherwise continue the last.
            None => match (&id, self.raw.calls.last()) {
                (Some(id), Some(last)) if last.id.as_ref() != Some(id) => None,
                (_, Some(_)) => Some(self.raw.calls.len() - 1),
                (_, None) => None,
            },
        };
        match pos {
            Some(p) => {
                let k = &mut self.raw.calls[p];
                if k.id.is_none() {
                    k.id = id;
                }
                k.name.push_str(name);
                k.arguments.push_str(&args);
            }
            None => self.raw.calls.push(RawCall {
                index,
                id,
                name: name.to_string(),
                arguments: args,
            }),
        }
    }
}

/// An `{"error": ...}` object inside a 200 stream (OpenRouter, vLLM).
fn stream_error(err: &Value) -> ModelError {
    let body = serde_json::json!({ "error": err }).to_string();
    let status = err
        .get("code")
        .and_then(Value::as_u64)
        .and_then(|c| u16::try_from(c).ok())
        .unwrap_or(500);
    if http::is_context_overflow(&body) {
        return ModelError::ContextOverflow(http::error_message(&body));
    }
    http::classify_status(status, None, &body)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Piece {
    Text(String),
    Thinking(String),
}

/// Splits `<think>...</think>` (Qwen3, DeepSeek-R1 and similar on local
/// servers) out of streamed content. A `<think>` tag counts only before any
/// visible text; tags split across chunks are held back until resolved.
#[derive(Debug, Default)]
pub(crate) struct ThinkFilter {
    in_think: bool,
    pending: String,
    seen_text: bool,
}

const OPEN: &str = "<think>";
const CLOSE: &str = "</think>";

impl ThinkFilter {
    pub fn push(&mut self, s: &str) -> Vec<Piece> {
        let mut buf = std::mem::take(&mut self.pending);
        buf.push_str(s);
        let mut out = Vec::new();
        loop {
            if self.in_think {
                if let Some(i) = buf.find(CLOSE) {
                    out.push(Piece::Thinking(buf[..i].to_string()));
                    buf = buf[i + CLOSE.len()..]
                        .trim_start_matches(['\r', '\n'])
                        .to_string();
                    self.in_think = false;
                    continue;
                }
                let keep = partial_suffix(&buf, CLOSE);
                out.push(Piece::Thinking(buf[..buf.len() - keep].to_string()));
                self.pending = buf[buf.len() - keep..].to_string();
                break;
            }
            if !self.seen_text {
                let trimmed = buf.trim_start();
                if let Some(rest) = trimmed.strip_prefix(OPEN) {
                    buf = rest.to_string();
                    self.in_think = true;
                    continue;
                }
                if OPEN.starts_with(trimmed) {
                    // Could still become `<think>` (or is only whitespace).
                    self.pending = buf;
                    break;
                }
            }
            if !buf.trim().is_empty() {
                self.seen_text = true;
            }
            out.push(Piece::Text(buf));
            break;
        }
        out.retain(|p| !matches!(p, Piece::Text(t) | Piece::Thinking(t) if t.is_empty()));
        out
    }

    pub fn finish(&mut self) -> Vec<Piece> {
        let rest = std::mem::take(&mut self.pending);
        if rest.is_empty() {
            return Vec::new();
        }
        vec![if self.in_think {
            Piece::Thinking(rest)
        } else {
            Piece::Text(rest)
        }]
    }
}

/// Length of the longest suffix of `s` that is a proper prefix of `tag`.
fn partial_suffix(s: &str, tag: &str) -> usize {
    (1..tag.len())
        .rev()
        .find(|&n| {
            s.len() >= n && s.is_char_boundary(s.len() - n) && tag.starts_with(&s[s.len() - n..])
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&str]) -> (String, String) {
        let mut f = ThinkFilter::default();
        let mut text = String::new();
        let mut think = String::new();
        for c in chunks {
            for p in f.push(c) {
                match p {
                    Piece::Text(t) => text.push_str(&t),
                    Piece::Thinking(t) => think.push_str(&t),
                }
            }
        }
        for p in f.finish() {
            match p {
                Piece::Text(t) => text.push_str(&t),
                Piece::Thinking(t) => think.push_str(&t),
            }
        }
        (text, think)
    }

    #[test]
    fn think_tags_split_across_chunks() {
        let (text, think) = run(&[
            "<thi",
            "nk>\nplan it",
            " out</th",
            "ink>\n\nHere",
            " you go",
        ]);
        assert_eq!(think, "\nplan it out");
        assert_eq!(text, "Here you go");
    }

    #[test]
    fn no_think_passthrough_and_late_tag_is_text() {
        assert_eq!(
            run(&["Hello ", "<think>x</think>"]).0,
            "Hello <think>x</think>"
        );
        assert_eq!(run(&["<", "b>bold"]).0, "<b>bold");
        assert_eq!(run(&["  ", "hi"]).0, "  hi");
    }
}
