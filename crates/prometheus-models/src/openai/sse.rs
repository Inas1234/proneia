//! A small server-sent-events decoder, shared by the HTTP adapters.
//!
//! Feed it raw byte chunks as they arrive; it returns complete events. Lines
//! may be split across chunks (and UTF-8 sequences with them), and both `\n`
//! and `\r\n` line endings are accepted.

/// One dispatched event. `data` joins multi-line `data:` fields with `\n`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Debug, Default)]
pub struct SseDecoder {
    partial: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
    has_data: bool,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds bytes and returns the events completed by them.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        let mut out = Vec::new();
        self.partial.extend_from_slice(bytes);
        let mut start = 0;
        while let Some(nl) = self.partial[start..].iter().position(|&b| b == b'\n') {
            let end = start + nl;
            let line = String::from_utf8_lossy(&self.partial[start..end]).into_owned();
            self.line(line.strip_suffix('\r').unwrap_or(&line), &mut out);
            start = end + 1;
        }
        self.partial.drain(..start);
        out
    }

    /// Flushes a final event that was not followed by a blank line.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if !self.partial.is_empty() {
            let line = String::from_utf8_lossy(&std::mem::take(&mut self.partial)).into_owned();
            self.line(line.strip_suffix('\r').unwrap_or(&line), &mut out);
        }
        self.dispatch(&mut out);
        out
    }

    fn line(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.dispatch(out);
            return;
        }
        if line.starts_with(':') {
            return; // comment / keep-alive
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "data" => {
                self.data.push(value.to_string());
                self.has_data = true;
            }
            "event" => self.event = Some(value.to_string()),
            _ => {} // id, retry: not needed
        }
    }

    fn dispatch(&mut self, out: &mut Vec<SseEvent>) {
        if self.has_data {
            out.push(SseEvent {
                event: self.event.take(),
                data: self.data.join("\n"),
            });
        }
        self.event = None;
        self.data.clear();
        self.has_data = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_events_across_arbitrary_chunks() {
        let raw = "data: {\"a\":1}\n\n: keep-alive\n\nevent: x\r\ndata: line1\r\ndata: line2\r\n\r\ndata: [DONE]\n\n";
        for size in [1, 2, 3, 7, raw.len()] {
            let mut d = SseDecoder::new();
            let mut evs = Vec::new();
            for chunk in raw.as_bytes().chunks(size) {
                evs.extend(d.push(chunk));
            }
            evs.extend(d.finish());
            assert_eq!(evs.len(), 3, "chunk size {size}");
            assert_eq!(evs[0].data, "{\"a\":1}");
            assert_eq!(
                evs[1],
                SseEvent {
                    event: Some("x".into()),
                    data: "line1\nline2".into()
                }
            );
            assert_eq!(evs[2].data, "[DONE]");
        }
    }

    #[test]
    fn multibyte_utf8_split_mid_char() {
        let raw = "data: héllo → ✓\n\n".as_bytes();
        let mut d = SseDecoder::new();
        let mut evs = Vec::new();
        for b in raw {
            evs.extend(d.push(std::slice::from_ref(b)));
        }
        assert_eq!(evs[0].data, "héllo → ✓");
    }

    #[test]
    fn trailing_event_without_blank_line() {
        let mut d = SseDecoder::new();
        assert!(d.push(b"data: tail").is_empty());
        assert_eq!(d.finish()[0].data, "tail");
    }
}
