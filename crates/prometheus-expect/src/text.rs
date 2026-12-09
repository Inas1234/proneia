//! Small text helpers shared by the predicates and the test-runner parsers.

use std::borrow::Cow;

/// Removes ANSI escape sequences (CSI and OSC) and normalizes line endings
/// (`\r\n` and lone `\r` become `\n`). Returns the input unchanged when it
/// has neither.
pub(crate) fn clean(s: &str) -> Cow<'_, str> {
    if !s.contains(['\x1b', '\r']) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                // CSI: ESC [ params... final byte in 0x40..=0x7E
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... terminated by BEL or ESC \
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                // Two-byte escape (ESC x).
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Shortens `s` to at most `max` characters, adding `…` when cut.
pub(crate) fn truncate(s: &str, max: usize) -> Cow<'_, str> {
    match s.char_indices().nth(max) {
        None => Cow::Borrowed(s),
        Some((i, _)) => Cow::Owned(format!("{}…", &s[..i])),
    }
}

/// A quoted, escaped, length-capped form of `s` for reports: `"passed"`.
pub(crate) fn quote(s: &str) -> String {
    format!("{:?}", truncate(s, 80).as_ref())
}

/// `"a"`, `"a" and "b"`, `"a", "b" and "c"`.
pub(crate) fn join_quoted(items: &[&str]) -> String {
    let q: Vec<String> = items.iter().map(|s| quote(s)).collect();
    join_and(&q)
}

pub(crate) fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// 1-based line number and trimmed text of the line containing byte `pos`.
pub(crate) fn line_at(text: &str, pos: usize) -> (usize, &str) {
    let start = text[..pos].rfind('\n').map_or(0, |i| i + 1);
    let end = text[pos..].find('\n').map_or(text.len(), |i| pos + i);
    let number = text[..start].matches('\n').count() + 1;
    (number, text[start..end].trim())
}

/// Number of lines in `text` (a trailing newline does not start a new line).
pub(crate) fn line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.lines().count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_strips_ansi_and_carriage_returns() {
        let s = "\x1b[32m3 passed\x1b[0m in 0.1s\r\nnext\rover\x1b]0;title\x07end";
        assert_eq!(clean(s), "3 passed in 0.1s\nnext\noverend");
        assert!(matches!(clean("plain\ntext"), Cow::Borrowed(_)));
    }

    #[test]
    fn truncate_is_char_safe() {
        assert_eq!(truncate("héllo wörld", 5), "héllo…");
        assert_eq!(truncate("short", 10), "short");
    }

    #[test]
    fn joins_read_naturally() {
        assert_eq!(join_quoted(&["a"]), "\"a\"");
        assert_eq!(join_quoted(&["a", "b"]), "\"a\" and \"b\"");
        assert_eq!(join_quoted(&["a", "b", "c"]), "\"a\", \"b\" and \"c\"");
    }

    #[test]
    fn line_at_finds_line() {
        let t = "one\ntwo FAILED here\nthree";
        let pos = t.find("FAILED").unwrap();
        assert_eq!(line_at(t, pos), (2, "two FAILED here"));
        assert_eq!(line_count(t), 3);
        assert_eq!(line_count(""), 0);
    }
}
