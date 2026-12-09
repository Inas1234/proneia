//! Tolerant extraction of a chain JSON object from model text (tier C, and
//! a safety net for every tier).
//!
//! What it copes with, in order of attempts per candidate:
//! 1. Prose around the JSON, code fences, `<tool_call>` style wrappers, and
//!    tool-call envelopes such as `{"name": "run_chain", "arguments": {...}}`.
//! 2. Cheap textual repairs: trailing commas, `//` and `/* */` comments, smart
//!    quotes used as delimiters, raw newlines/tabs inside strings, invalid
//!    escapes such as `\d` in a regex, single-quoted keys and strings,
//!    unquoted keys, and Python `True`/`False`/`None`.
//! 3. Truncated output (the model hit its token limit): the text is cut back
//!    to the last complete value and closed. A step that was cut off midway
//!    is dropped rather than run half-written.

use serde_json::{Value, json};

/// A chain extracted from model text.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedChain {
    /// The chain object, always with a `steps` key.
    pub chain: Value,
    /// Textual repairs were needed to parse it.
    pub repaired: bool,
    /// The text was cut off; any step that was incomplete was dropped.
    pub truncated: bool,
}

/// Returns the chain object, or a short error to send back in a repair request.
pub fn extract_chain_json(text: &str) -> Result<Value, String> {
    parse_chain(text).map(|p| p.chain)
}

/// Like [`extract_chain_json`] but also reports whether repairs or truncation
/// recovery were needed.
pub fn parse_chain(text: &str) -> Result<ParsedChain, String> {
    let mut first_err: Option<String> = None;
    for cand in candidates(text) {
        match parse_candidate(&cand) {
            Ok(p) => return Ok(p),
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    Err(first_err.unwrap_or_else(|| "no JSON object found".into()))
}

/// Normalises an already-parsed value into a chain object: unwraps tool-call
/// envelopes, wraps a bare list of steps or a single step.
pub fn normalize_chain(v: Value) -> Result<Value, String> {
    normalize(v, 0)
}

/// True if the text looks like the model meant to send a chain at all
/// (as opposed to a prose answer or a question to the user).
pub fn looks_like_chain(text: &str) -> bool {
    text.contains("\"steps\"")
        || text.contains("'steps'")
        || text.contains("```json")
        || text.contains("```JSON")
}

/// The one repair request sent after a tier B/C reply fails to parse.
pub fn repair_prompt(error: &str) -> String {
    format!(
        "Your last reply could not be parsed as a chain ({error}). Send the chain again as exactly one ```json \
         fenced block holding a single JSON object with a \"steps\" array, and nothing else. Use double quotes for \
         every key and string, write newlines inside strings as \\n, and use no comments or trailing commas. If the \
         chain was long, send fewer steps."
    )
}

/// Appended to the system prompt for tier C (plain text) delivery.
pub fn text_tier_instructions() -> &'static str {
    TEXT_TIER_INSTRUCTIONS
}

const TEXT_TIER_INSTRUCTIONS: &str = r#"## How to send a chain (plain text)

You have no tool-calling interface. To act, end your reply with exactly one fenced code block tagged `json` that holds one chain object, like this:

```json
{"note": "Read the config, then run the tests", "steps": [
  {"id": "s1", "do": "read", "path": "src/config.py", "lines": "1-80"},
  {"id": "s2", "do": "shell", "cmd": "pytest -q", "expect": {"exit": 0, "contains": "passed"}}
]}
```

Rules for the block:
- One JSON object with a "steps" array. Every step has a short "id" and a "do".
- Double quotes for every key and string. Inside strings write a newline as \n, a tab as \t, and escape `"` and `\` as \" and \\.
- No comments, no trailing commas, nothing after the closing fence.
- Keep chains short enough to finish; a cut-off step is dropped, not run.

If you need to ask the user something or have nothing to run, reply in plain prose with no json block."#;

// ---------------------------------------------------------------------------
// Candidates

fn candidates(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        let s = s.trim();
        if !s.is_empty() && !out.iter().any(|o| o == s) {
            out.push(s.to_string());
        }
    };
    for b in fenced_blocks(text) {
        push(&b);
    }
    if let Some(obj) = first_balanced_object(text) {
        push(obj);
    }
    if let Some(tail) = unbalanced_tail(text) {
        push(tail);
    }
    push(text);
    out
}

fn mentions_steps(s: &str) -> bool {
    s.contains("\"steps\"")
        || s.contains("'steps'")
        || s.contains("steps:")
        || s.contains("\u{201c}steps\u{201d}")
}

fn fenced_blocks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        // Skip an info string such as `json` and the rest of that line.
        let info_len = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .map(char::len_utf8)
            .sum::<usize>();
        let after_info = &after[info_len..];
        let body = match after_info.find('\n') {
            Some(nl) if after_info[..nl].trim().is_empty() => &after_info[nl + 1..],
            _ => after_info,
        };
        match body.find("```") {
            Some(end) => {
                out.push(body[..end].trim().to_string());
                rest = &body[end + 3..];
            }
            None => {
                out.push(body.trim().to_string());
                break;
            }
        }
    }
    // Prefer blocks that mention steps; the sort is stable.
    out.sort_by_key(|b| !mentions_steps(b));
    out
}

/// The first balanced `{...}` that mentions steps, skipping braces in strings.
fn first_balanced_object(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut start = None;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            match (esc, b) {
                (true, _) => esc = false,
                (false, b'\\') => esc = true,
                (false, b'"') => in_str = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => {
                if depth == 0 {
                    start = Some(i);
                }
                depth += 1;
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    let s = start?;
                    let cand = &text[s..=i];
                    if mentions_steps(cand) {
                        return Some(cand);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// From the last `{` that opens an object mentioning steps to the end of the
/// text: the candidate for truncated output with prose before it.
fn unbalanced_tail(text: &str) -> Option<&str> {
    let idx = ["\"steps\"", "'steps'", "steps:"]
        .iter()
        .filter_map(|k| text.find(k))
        .min()?;
    let open = text[..idx].rfind('{')?;
    // Include an envelope such as `{"name": "run_chain", "arguments": {` if present.
    let open = text[..open]
        .rfind('{')
        .filter(|o| text[*o..open].contains("arguments"))
        .unwrap_or(open);
    Some(&text[open..])
}

// ---------------------------------------------------------------------------
// Parsing one candidate

fn parse_candidate(c: &str) -> Result<ParsedChain, String> {
    let first_err = match serde_json::from_str::<Value>(c) {
        Ok(v) => {
            return normalize(v, 0).map(|chain| ParsedChain {
                chain,
                repaired: false,
                truncated: false,
            });
        }
        Err(e) => format!("invalid JSON: {e}"),
    };
    let repaired = repair(c);
    match serde_json::from_str::<Value>(&repaired) {
        Ok(v) => {
            return normalize(v, 0).map(|chain| ParsedChain {
                chain,
                repaired: true,
                truncated: false,
            });
        }
        Err(e) if e.is_eof() => {}
        Err(_) => return Err(first_err),
    }
    let closed = close_truncated(&repaired).ok_or_else(|| first_err.clone())?;
    match serde_json::from_str::<Value>(&closed) {
        Ok(v) => {
            let chain = normalize(v, 0)
                .map_err(|_| "output was cut off before any complete step".to_string())?;
            if chain["steps"].as_array().is_none_or(|s| s.is_empty()) {
                return Err("output was cut off before any complete step".into());
            }
            Ok(ParsedChain {
                chain,
                repaired: true,
                truncated: true,
            })
        }
        Err(_) => Err(first_err),
    }
}

const ENVELOPE_KEYS: [&str; 7] = [
    "arguments",
    "parameters",
    "input",
    "args",
    "chain",
    "run_chain",
    "function",
];

fn normalize(v: Value, depth: u8) -> Result<Value, String> {
    const NO_STEPS: &str = "JSON found but it has no `steps`";
    if depth > 4 {
        return Err(NO_STEPS.into());
    }
    match v {
        Value::Object(m) if m.get("steps").is_some_and(Value::is_array) => Ok(Value::Object(m)),
        Value::Object(m) if m.contains_key("do") => Ok(json!({ "steps": [Value::Object(m)] })),
        Value::Object(m) => {
            for k in ENVELOPE_KEYS {
                match m.get(k) {
                    Some(inner @ (Value::Object(_) | Value::Array(_))) => {
                        if let Ok(c) = normalize(inner.clone(), depth + 1) {
                            return Ok(c);
                        }
                    }
                    Some(Value::String(s)) => {
                        if let Ok(p) = parse_chain(s) {
                            return Ok(p.chain);
                        }
                    }
                    _ => {}
                }
            }
            Err(NO_STEPS.into())
        }
        Value::Array(a) if a.first().is_some_and(|s| s.get("do").is_some()) => {
            Ok(json!({ "steps": a }))
        }
        Value::Array(mut a) if a.len() == 1 => normalize(a.remove(0), depth + 1),
        _ => Err(NO_STEPS.into()),
    }
}

// ---------------------------------------------------------------------------
// Repairs

/// One pass over the text that fixes the cheap, common mistakes (see module
/// docs). Text that is already valid JSON comes out unchanged.
fn repair(s: &str) -> String {
    #[derive(PartialEq, Clone, Copy)]
    enum Str {
        No,
        Double,
        Single,
        Smart,
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 16);
    let mut i = 0;
    let mut state = Str::No;
    // Last significant char emitted outside strings.
    let mut prev_sig = '\0';

    while i < chars.len() {
        let c = chars[i];
        if state != Str::No {
            let closes = match state {
                Str::Double => c == '"',
                Str::Single => c == '\'',
                Str::Smart => c == '\u{201d}' || c == '\u{201c}',
                Str::No => false,
            };
            if closes {
                out.push('"');
                state = Str::No;
                prev_sig = '"';
                i += 1;
                continue;
            }
            match c {
                '\\' => match chars.get(i + 1) {
                    Some('\'') if state == Str::Single => {
                        out.push('\'');
                        i += 2;
                        continue;
                    }
                    Some(n @ ('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't')) => {
                        out.push('\\');
                        out.push(*n);
                        i += 2;
                        continue;
                    }
                    Some('u')
                        if chars
                            .get(i + 2..i + 6)
                            .is_some_and(|h| h.iter().all(char::is_ascii_hexdigit)) =>
                    {
                        out.push('\\');
                    }
                    // Invalid escape (`\d`, `C:\Users`): keep the backslash literally.
                    _ => out.push_str("\\\\"),
                },
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
            i += 1;
            continue;
        }

        match c {
            '"' => {
                state = Str::Double;
                out.push('"');
            }
            '\u{201c}' | '\u{201d}' => {
                state = Str::Smart;
                out.push('"');
            }
            '\'' if matches!(prev_sig, '\0' | '{' | '[' | ',' | ':') => {
                state = Str::Single;
                out.push('"');
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                    i += 1;
                }
                i += 2;
                continue;
            }
            ',' => {
                let next = chars[i + 1..].iter().find(|c| !c.is_whitespace());
                if !matches!(next, Some('}') | Some(']')) {
                    out.push(c);
                    prev_sig = ',';
                }
            }
            c if c.is_alphabetic() || c == '_' || c == '$' => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_alphanumeric()
                        || chars[i] == '_'
                        || chars[i] == '$'
                        || chars[i] == '-')
                {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                let next = chars[i..].iter().find(|c| !c.is_whitespace());
                if matches!(prev_sig, '{' | ',') && next == Some(&':') {
                    out.push('"');
                    out.push_str(&word);
                    out.push('"');
                } else {
                    out.push_str(match word.as_str() {
                        "True" => "true",
                        "False" => "false",
                        "None" => "null",
                        w => w,
                    });
                }
                prev_sig = 'a';
                continue;
            }
            c => {
                out.push(c);
                if !c.is_whitespace() {
                    prev_sig = c;
                }
            }
        }
        i += 1;
    }
    out
}

/// Closes JSON that was cut off. Cuts back to the last point where every
/// value so far is complete, drops a half-written step, and appends the
/// missing closers. Returns `None` if the text is not unbalanced.
fn close_truncated(s: &str) -> Option<String> {
    struct Safe {
        pos: usize,
        stack: Vec<u8>,
    }
    let bytes = s.as_bytes();
    let mut stack: Vec<u8> = Vec::new();
    let mut safe: Vec<Safe> = Vec::new();
    let mut in_str = false;
    let mut esc = false;
    let mut str_start = 0;
    let mut last_string = "";
    let mut prev_sig = 0u8;
    // Stack depth just inside the `steps` array, and where it opened.
    let mut steps_at: Option<(usize, usize)> = None;
    let mut seen_root = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            match (esc, b) {
                (true, _) => esc = false,
                (false, b'\\') => esc = true,
                (false, b'"') => {
                    in_str = false;
                    last_string = &s[str_start..i];
                    prev_sig = b'"';
                }
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => {
                in_str = true;
                str_start = i + 1;
            }
            b'{' | b'[' => {
                if stack.is_empty() && seen_root {
                    return None; // a second top-level value; not a truncation case
                }
                let is_steps =
                    b == b'[' && ((prev_sig == b':' && last_string == "steps") || stack.is_empty());
                stack.push(if b == b'{' { b'}' } else { b']' });
                seen_root = true;
                if is_steps && steps_at.is_none() {
                    steps_at = Some((stack.len(), i));
                }
                safe.push(Safe {
                    pos: i + 1,
                    stack: stack.clone(),
                });
                prev_sig = b;
            }
            b'}' | b']' => {
                stack.pop();
                if stack.is_empty() {
                    return None; // balanced: nothing to close
                }
                safe.push(Safe {
                    pos: i + 1,
                    stack: stack.clone(),
                });
                prev_sig = b;
            }
            b',' => {
                safe.push(Safe {
                    pos: i,
                    stack: stack.clone(),
                });
                prev_sig = b;
            }
            b if !b.is_ascii_whitespace() => prev_sig = b,
            _ => {}
        }
    }
    if stack.is_empty() {
        return None;
    }
    let pick = match steps_at {
        // Cut inside a step: go back to the boundary between steps.
        Some((depth, open)) if stack.len() > depth => safe
            .iter()
            .rev()
            .find(|p| p.stack.len() == depth && p.pos > open),
        _ => safe.last(),
    }?;
    let mut out = s[..pick.pos].trim_end().trim_end_matches(',').to_string();
    for closer in pick.stack.iter().rev() {
        out.push(*closer as char);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fenced_with_prose_and_trailing_comma() {
        let t = "Sure! Here is the chain:\n```json\n{\"steps\": [{\"id\": \"s1\", \"do\": \"read\", \"path\": \"a\",},],}\n```\nDone.";
        let v = extract_chain_json(t).unwrap();
        assert_eq!(v["steps"][0]["id"], "s1");
    }

    #[test]
    fn bare_object_in_prose() {
        let t = "I'll read it. {\"note\":\"x\",\"steps\":[{\"id\":\"s1\",\"do\":\"read\",\"path\":\"{weird}\"}]} ok";
        assert_eq!(
            extract_chain_json(t).unwrap()["steps"][0]["path"],
            "{weird}"
        );
    }

    #[test]
    fn prose_only_fails() {
        assert!(extract_chain_json("What file should I look at?").is_err());
        assert!(!looks_like_chain("What file should I look at?"));
    }

    #[test]
    fn valid_json_is_not_marked_repaired() {
        let p = parse_chain(r#"{"steps":[{"id":"s1","do":"finish","summary":"ok"}]}"#).unwrap();
        assert!(!p.repaired && !p.truncated);
    }

    #[test]
    fn raw_newlines_and_tabs_inside_strings() {
        let t = "```json\n{\"steps\": [{\"id\": \"s1\", \"do\": \"write\", \"path\": \"a.py\", \"content\": \"def f():\n\treturn 1\n\", \"expect\": {\"file_exists\": true}}]}\n```";
        let p = parse_chain(t).unwrap();
        assert!(p.repaired);
        assert_eq!(p.chain["steps"][0]["content"], "def f():\n\treturn 1\n");
    }

    #[test]
    fn invalid_escapes_kept_literally() {
        let t = r#"{"steps": [{"id": "s1", "do": "shell", "cmd": "dir C:\Users", "expect": {"matches": "\d+ passed"}}]}"#;
        let v = extract_chain_json(t).unwrap();
        assert_eq!(v["steps"][0]["cmd"], r"dir C:\Users");
        assert_eq!(v["steps"][0]["expect"]["matches"], r"\d+ passed");
    }

    #[test]
    fn single_quotes_unquoted_keys_and_python_literals() {
        let t = "{'note': 'fine', steps: [{'id': 's1', 'do': 'shell', 'cmd': \"echo 'hi'\", 'observe': True, 'expect': None}]}";
        let v = extract_chain_json(t).unwrap();
        assert_eq!(v["note"], "fine");
        assert_eq!(v["steps"][0]["cmd"], "echo 'hi'");
        assert_eq!(v["steps"][0]["observe"], true);
        assert!(v["steps"][0]["expect"].is_null());
    }

    #[test]
    fn apostrophes_inside_double_quoted_strings_untouched() {
        let t = r#"{"note": "don't break", "steps": [{"id": "s1", "do": "finish", "summary": "it's done, isn't it"}]}"#;
        let v = extract_chain_json(t).unwrap();
        assert_eq!(v["steps"][0]["summary"], "it's done, isn't it");
    }

    #[test]
    fn smart_quotes_as_delimiters() {
        let t = "{\u{201c}steps\u{201d}: [{\u{201c}id\u{201d}: \u{201c}s1\u{201d}, \u{201c}do\u{201d}: \u{201c}read\u{201d}, \u{201c}path\u{201d}: \u{201c}a.txt\u{201d}}]}";
        assert_eq!(extract_chain_json(t).unwrap()["steps"][0]["path"], "a.txt");
    }

    #[test]
    fn comments_removed() {
        let t = "{\n  // read first\n  \"steps\": [ /* one */ {\"id\": \"s1\", \"do\": \"read\", \"path\": \"x\"}]\n}";
        assert_eq!(extract_chain_json(t).unwrap()["steps"][0]["id"], "s1");
    }

    #[test]
    fn truncated_drops_half_written_step() {
        let t = "```json\n{\"note\": \"n\", \"steps\": [\n {\"id\": \"s1\", \"do\": \"read\", \"path\": \"a\"},\n {\"id\": \"s2\", \"do\": \"shell\", \"cmd\": \"ls\", \"expect\": {\"exit\": 0}},\n {\"id\": \"s3\", \"do\": \"write\", \"path\": \"b.py\", \"content\": \"import os\\nprint(";
        let p = parse_chain(t).unwrap();
        assert!(p.truncated);
        let steps = p.chain["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[1]["expect"]["exit"], 0);
    }

    #[test]
    fn truncated_between_steps_keeps_all_complete_ones() {
        let t = "{\"steps\": [{\"id\": \"s1\", \"do\": \"read\", \"path\": \"a\"}, {\"id\": \"s2\", \"do\": \"read\", \"path\": \"b\"},";
        let p = parse_chain(t).unwrap();
        assert!(p.truncated);
        assert_eq!(p.chain["steps"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn truncated_with_prose_before_and_no_fence() {
        let t = "Let me look.\n{\"steps\": [{\"id\": \"s1\", \"do\": \"read\", \"path\": \"a\"}, {\"id\": \"s2\", \"do\": \"ed";
        let p = parse_chain(t).unwrap();
        assert_eq!(p.chain["steps"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn truncated_before_any_step_fails() {
        let e = parse_chain("```json\n{\"note\": \"I will now do a lot of thi").unwrap_err();
        assert!(!e.is_empty());
        assert!(parse_chain("{\"steps\": [{\"id\": \"s1\", \"do\": \"wri").is_err());
    }

    #[test]
    fn tool_call_envelopes_unwrapped() {
        let a = r#"<tool_call>{"name": "run_chain", "arguments": {"steps": [{"id": "s1", "do": "read", "path": "a"}]}}</tool_call>"#;
        assert_eq!(extract_chain_json(a).unwrap()["steps"][0]["path"], "a");
        let b = r#"{"name": "run_chain", "arguments": "{\"steps\": [{\"id\": \"s1\", \"do\": \"read\", \"path\": \"b\"}]}"}"#;
        assert_eq!(extract_chain_json(b).unwrap()["steps"][0]["path"], "b");
        let c = json!({"chain": {"steps": [{"id": "s1", "do": "finish"}]}});
        assert_eq!(normalize_chain(c).unwrap()["steps"][0]["do"], "finish");
    }

    #[test]
    fn single_step_and_bare_list_wrapped() {
        let v = extract_chain_json(r#"{"id": "s1", "do": "read", "path": "a"}"#).unwrap();
        assert_eq!(v["steps"][0]["id"], "s1");
        let v = extract_chain_json(r#"[{"id": "s1", "do": "read", "path": "a"}]"#).unwrap();
        assert_eq!(v["steps"][0]["id"], "s1");
    }

    #[test]
    fn inner_fence_in_content_falls_back_to_balanced_object() {
        let chain = json!({"steps": [{"id": "s1", "do": "write", "path": "README.md", "content": "```sh\nmake\n```\n", "expect": {"file_exists": true}}]});
        let t = format!("```json\n{chain}\n```");
        assert_eq!(extract_chain_json(&t).unwrap(), chain);
    }

    #[test]
    fn fence_without_newline_after_info() {
        let t = "```json {\"steps\": [{\"id\": \"s1\", \"do\": \"read\", \"path\": \"a\"}]}```";
        assert_eq!(extract_chain_json(t).unwrap()["steps"][0]["id"], "s1");
    }

    #[test]
    fn helpers_have_content() {
        assert!(repair_prompt("invalid JSON: EOF").contains("invalid JSON: EOF"));
        assert!(text_tier_instructions().contains("```json"));
        // The example in the instructions must itself parse.
        assert_eq!(
            extract_chain_json(text_tier_instructions()).unwrap()["steps"][1]["do"],
            "shell"
        );
    }
}
