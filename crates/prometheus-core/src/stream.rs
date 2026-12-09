//! Steps out of a `run_chain` tool input that is still being written.
//!
//! The model writes the chain as JSON, token by token. [`StepExtractor`]
//! finds each complete step object in the top-level `"steps"` array as soon
//! as its closing brace arrives, so the step can start while the model is
//! still writing the next one.

/// Incremental scanner over the raw tool-input JSON. It tracks strings
/// (with escapes) and nesting, so braces and quotes inside string values
/// never confuse it. Input that is not a JSON object yields nothing.
#[derive(Debug, Default)]
pub struct StepExtractor {
    buf: String,
    /// Next byte of `buf` to scan.
    pos: usize,
    depth: u32,
    in_str: bool,
    esc: bool,
    /// Start of the key string being read in the top-level object.
    key_start: Option<usize>,
    /// The top-level key whose value is being read.
    key: Option<String>,
    /// Between `:` and the `,` or `}` that ends a top-level value.
    in_value: bool,
    value_start: usize,
    /// Inside the top-level `steps` array.
    in_steps: bool,
    /// Start of the step object being read.
    step_start: Option<usize>,
    atomic: Option<bool>,
}

impl StepExtractor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add the next chunk; returns the step objects it completed, as JSON
    /// text, in order.
    pub fn push(&mut self, chunk: &str) -> Vec<String> {
        self.buf.push_str(chunk);
        let mut out = Vec::new();
        let len = self.buf.len();
        while self.pos < len {
            let i = self.pos;
            let b = self.buf.as_bytes()[i];
            self.pos += 1;
            if self.in_str {
                if self.esc {
                    self.esc = false;
                } else if b == b'\\' {
                    self.esc = true;
                } else if b == b'"' {
                    self.in_str = false;
                    if let Some(k) = self.key_start.take() {
                        self.key = serde_json::from_str::<String>(&self.buf[k..=i]).ok();
                    }
                }
                continue;
            }
            match b {
                b'"' => {
                    self.in_str = true;
                    if self.depth == 1 && !self.in_value {
                        self.key_start = Some(i);
                    }
                }
                b':' if self.depth == 1 => {
                    self.in_value = true;
                    self.value_start = i + 1;
                }
                b',' if self.depth == 1 => self.end_value(i),
                b'{' | b'[' => {
                    if self.depth == 1
                        && self.in_value
                        && b == b'['
                        && self.key.as_deref() == Some("steps")
                    {
                        self.in_steps = true;
                    } else if self.in_steps && self.depth == 2 && b == b'{' {
                        self.step_start = Some(i);
                    }
                    self.depth += 1;
                }
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.in_steps && self.depth == 2 && b == b'}' {
                        if let Some(start) = self.step_start.take() {
                            out.push(self.buf[start..=i].to_owned());
                        }
                    } else if self.in_steps && self.depth == 1 && b == b']' {
                        self.in_steps = false;
                    } else if self.depth == 0 && b == b'}' {
                        self.end_value(i);
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// The chain's `atomic` flag, once seen (`None` until then, or if the
    /// model leaves it out).
    pub fn atomic(&self) -> Option<bool> {
        self.atomic
    }

    fn end_value(&mut self, end: usize) {
        if self.in_value && self.key.as_deref() == Some("atomic") {
            self.atomic = self.buf[self.value_start..end].trim().parse().ok();
        }
        self.in_value = false;
        self.key = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// Feed `text` in pieces of `n` chars; collect every step.
    fn split(text: &str, n: usize) -> (Vec<Value>, StepExtractor) {
        let mut x = StepExtractor::new();
        let chars: Vec<char> = text.chars().collect();
        let mut steps = Vec::new();
        for piece in chars.chunks(n) {
            let s: String = piece.iter().collect();
            for t in x.push(&s) {
                steps.push(serde_json::from_str(&t).unwrap());
            }
        }
        (steps, x)
    }

    fn tricky() -> Value {
        json!({
            "note": "braces } ] { [ and \"quotes\" in the note; \"steps\": [{}]",
            "atomic": true,
            "steps": [
                {"id": "s1", "do": "write", "path": "a.js",
                 "content": "function f() { return \"}\" + '{' + `[` + \"\\\\\"; }\n// é ü 漢字 🔥\n",
                 "expect": {"file_exists": true}},
                {"id": "s2", "do": "shell", "cmd": "grep -c '\"steps\"' a.js", "expect": {"exit": 0, "contains": ["1", "{"]}},
                {"id": "s3", "do": "read", "path": "a.js", "lines": [1, 2]},
                {"id": "s4", "do": "finish", "summary": "done \\ ok"}
            ]
        })
    }

    #[test]
    fn steps_come_out_whole_at_any_chunk_size() {
        let v = tricky();
        let want = v["steps"].as_array().unwrap().clone();
        for text in [
            serde_json::to_string(&v).unwrap(),
            serde_json::to_string_pretty(&v).unwrap(),
        ] {
            for n in [1, 2, 3, 5, 7, 13, 64, 4096] {
                let (steps, x) = split(&text, n);
                assert_eq!(steps, want, "chunk size {n}");
                assert_eq!(x.atomic(), Some(true), "chunk size {n}");
            }
        }
    }

    #[test]
    fn each_step_is_ready_as_soon_as_its_brace_closes() {
        let text = r#"{"steps": [{"id": "s1", "do": "read", "path": "a"}, {"id": "s2", "do": "re"#;
        let mut x = StepExtractor::new();
        let got = x.push(text);
        assert_eq!(
            got,
            vec![r#"{"id": "s1", "do": "read", "path": "a"}"#.to_string()]
        );
        assert!(x.push(r#"ad", "path": "b"}"#).len() == 1);
        assert!(x.push("]}").is_empty());
        assert_eq!(x.atomic(), None);
    }

    #[test]
    fn atomic_is_read_only_from_the_top_level() {
        let (_, x) = split(
            r#"{"atomic": false, "steps": [{"id":"s1","do":"read","path":"a","atomic":true}]}"#,
            3,
        );
        assert_eq!(x.atomic(), Some(false));
        // After the steps, or as the last key, it is still picked up.
        let (steps, x) = split(
            r#"{"steps": [{"id":"s1","do":"read","path":"a"}], "atomic": true}"#,
            4,
        );
        assert_eq!(steps.len(), 1);
        assert_eq!(x.atomic(), Some(true));
        // Nested "steps" keys are not the chain's steps.
        let (steps, _) = split(
            r#"{"note": {"steps": [{"id":"x"}]}, "meta": [{"steps": [{"id": "y"}]}]}"#,
            2,
        );
        assert!(steps.is_empty());
    }

    #[test]
    fn escaped_quotes_and_backslashes_split_anywhere() {
        // A chunk boundary right after a backslash must not end the string.
        let text = r#"{"steps":[{"id":"s1","do":"shell","cmd":"echo \"a\\\"}\" && echo \\","expect":{"exit":0}}]}"#;
        let want: Value = serde_json::from_str(text).unwrap();
        for n in 1..12 {
            let (steps, _) = split(text, n);
            assert_eq!(
                steps,
                want["steps"].as_array().unwrap().clone(),
                "chunk size {n}"
            );
        }
    }

    #[test]
    fn non_objects_and_garbage_yield_nothing() {
        let (steps, _) = split(r#"["steps", {"steps": [{"id": "s1"}]}]"#, 3);
        assert!(steps.is_empty());
        let (steps, _) = split("not json at all } ] {", 2);
        assert!(steps.is_empty());
        let (steps, _) = split(
            r#"{"steps": ["s1", 2, null, {"id": "s2", "do": "read", "path": "a"}]}"#,
            5,
        );
        assert_eq!(steps, vec![json!({"id": "s2", "do": "read", "path": "a"})]);
    }
}
