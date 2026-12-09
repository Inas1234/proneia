//! Output shaping: line cleanup, head/tail truncation, full-output logs.

use std::path::Path;

/// Remove ANSI escape sequences and apply carriage returns the way a
/// terminal would (keep the text after the last `\r`), so predicates see
/// plain text and progress bars collapse to their final state.
pub fn clean_line(raw: &str) -> String {
    let raw = raw.strip_suffix('\r').unwrap_or(raw);
    let stripped = strip_ansi(raw);
    match stripped.rfind('\r') {
        Some(i) => {
            let tail = &stripped[i + 1..];
            if tail.is_empty() {
                stripped
                    .trim_end_matches('\r')
                    .rsplit('\r')
                    .next()
                    .unwrap_or("")
                    .to_owned()
            } else {
                tail.to_owned()
            }
        }
        None => stripped,
    }
}

pub fn strip_ansi(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // CSI: ESC [ params... final byte in @..~
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: ESC ] ... BEL or ESC \
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            // Two-byte sequences (ESC ( B, ESC =, ...): drop the next char too
            // when it is an intermediate byte.
            Some('(') | Some(')') => {
                chars.next();
            }
            _ => {}
        }
    }
    out
}

/// Output cut to the first `head` and last `tail` lines.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub text: String,
    pub total_lines: usize,
    pub truncated: bool,
}

pub fn head_tail(text: &str, head: usize, tail: usize) -> Shown {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if total <= head + tail {
        return Shown {
            text: lines.join("\n"),
            total_lines: total,
            truncated: false,
        };
    }
    let mut out: Vec<String> = lines[..head].iter().map(|s| s.to_string()).collect();
    out.push(format!("... ({} lines omitted) ...", total - head - tail));
    out.extend(lines[total - tail..].iter().map(|s| s.to_string()));
    Shown {
        text: out.join("\n"),
        total_lines: total,
        truncated: true,
    }
}

/// The last `n` lines and the total line count.
pub fn last_lines(text: &str, n: usize) -> (Vec<&str>, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    (lines[total.saturating_sub(n)..].to_vec(), total)
}

/// Write the full output to `<ws>/.prometheus/logs/<chain>-<step>.log` and
/// return the workspace-relative path. The logs directory ignores itself so
/// it never shows in `git status` or in checkpoints.
pub fn write_log(
    workspace: &Path,
    chain_id: &str,
    step_id: &str,
    text: &str,
) -> std::io::Result<String> {
    let dir = workspace.join(".prometheus").join("logs");
    std::fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(&ignore, "*\n")?;
    }
    let name = format!("{}-{}.log", file_safe(chain_id), file_safe(step_id));
    std::fs::write(dir.join(&name), text)?;
    Ok(format!(".prometheus/logs/{name}"))
}

fn file_safe(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() { "_".into() } else { out }
}

/// Lines added plus lines removed between two texts.
pub fn lines_changed(old: &str, new: &str) -> u32 {
    let diff = similar::TextDiff::from_lines(old, new);
    diff.iter_all_changes()
        .filter(|c| c.tag() != similar::ChangeTag::Equal)
        .count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_ansi_and_carriage_returns() {
        assert_eq!(clean_line("\x1b[32mok\x1b[0m done\r"), "ok done");
        assert_eq!(clean_line("10%\r50%\r100%"), "100%");
        assert_eq!(clean_line("\x1b]0;title\x07text"), "text");
        assert_eq!(clean_line("plain"), "plain");
    }

    #[test]
    fn truncates_head_and_tail() {
        let text: String = (1..=100).map(|i| format!("l{i}\n")).collect();
        let s = head_tail(&text, 2, 3);
        assert!(s.truncated);
        assert_eq!(s.total_lines, 100);
        assert_eq!(s.text, "l1\nl2\n... (95 lines omitted) ...\nl98\nl99\nl100");
        assert!(!head_tail("a\nb", 2, 3).truncated);
        assert_eq!(last_lines(&text, 2).0, vec!["l99", "l100"]);
    }

    #[test]
    fn counts_changed_lines() {
        assert_eq!(lines_changed("a\nb\nc\n", "a\nB\nc\n"), 2);
        assert_eq!(lines_changed("", "x\ny\n"), 2);
    }
}
