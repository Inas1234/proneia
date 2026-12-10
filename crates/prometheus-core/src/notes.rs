//! Notes: one line per surprise in `<ws>/.prometheus/notes.md`, in the form
//! `<step summary>: expected X, got Y`. Deduplicated and capped. Loaded into
//! the stable prefix of the next session, never mid-session.

use std::io;
use std::path::{Path, PathBuf};

use prometheus_protocol::{ChainReport, StepReport, StepStatus};

/// Most note lines kept in the file; the oldest are dropped first.
pub const MAX_NOTE_LINES: usize = 200;
/// Longest single note, in characters.
pub const MAX_NOTE_CHARS: usize = 300;

pub fn notes_path(workspace: &Path) -> PathBuf {
    workspace.join(".prometheus").join("notes.md")
}

/// The note line for a chain that surprised (including failed final checks),
/// or `None` for a clean chain.
pub fn surprise_note(report: &ChainReport) -> Option<String> {
    let step = report
        .steps
        .iter()
        .find(|s| s.status == StepStatus::Surprised)?;
    Some(note_for_step(step))
}

fn note_for_step(step: &StepReport) -> String {
    let failed: Vec<_> = step.predicates.iter().filter(|p| !p.passed).collect();
    let (expected, mut got) = if failed.is_empty() {
        ("success".to_string(), String::new())
    } else {
        let e = failed
            .iter()
            .map(|p| p.expected.as_str())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        let g = failed
            .iter()
            .map(|p| p.got.as_str())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        (e, g)
    };
    if let Some(hint) = step.output.as_ref().and_then(|o| error_hint(&o.shown))
        && !got.contains(&hint)
    {
        got = if got.is_empty() {
            hint
        } else {
            format!("{got} ({hint})")
        };
    }
    if got.is_empty() {
        got = "a failure".into();
    }
    let line = format!("{}: expected {}, got {}", step.summary, expected, got);
    clip(&strip_timings(&one_line(&line)), MAX_NOTE_CHARS)
}

/// First line of output that names an error, for context in the note.
fn error_hint(output: &str) -> Option<String> {
    const MARKERS: &[&str] = &[
        "error",
        "exception",
        "panicked",
        "cannot",
        "not found",
        "no such",
        "undefined",
    ];
    output
        .lines()
        .map(str::trim)
        .find(|l| {
            let low = l.to_ascii_lowercase();
            !low.starts_with("traceback") && MARKERS.iter().any(|m| low.contains(m))
        })
        // pytest prefixes error lines with `E   `.
        .map(|l| clip(l.strip_prefix("E ").unwrap_or(l).trim(), 120))
        .filter(|l| !l.is_empty())
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Drop run timings like `in 0.12s` so repeated surprises dedupe.
fn strip_timings(s: &str) -> String {
    let words: Vec<&str> = s.split(' ').collect();
    let mut out: Vec<&str> = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        if words[i] == "in" && words.get(i + 1).is_some_and(|w| is_duration(w)) {
            i += 2;
            continue;
        }
        out.push(words[i]);
        i += 1;
    }
    out.join(" ")
}

fn is_duration(w: &str) -> bool {
    let w = w.trim_end_matches([',', ')', ';']);
    let num = w.strip_suffix("ms").or_else(|| w.strip_suffix('s'));
    num.is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Append `line` as `- line` unless it is already there. Keeps at most
/// [`MAX_NOTE_LINES`] note lines, dropping the oldest; lines the user wrote
/// that are not bullets are never dropped. Returns whether it was added.
pub fn append_note(workspace: &Path, line: &str) -> io::Result<bool> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(false);
    }
    let path = notes_path(workspace);
    let existing = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let mut lines: Vec<String> = existing.lines().map(str::to_owned).collect();
    if lines
        .iter()
        .any(|l| l.trim().strip_prefix("- ").unwrap_or(l.trim()) == line)
    {
        return Ok(false);
    }
    lines.push(format!("- {line}"));
    let mut bullets = lines.iter().filter(|l| l.starts_with("- ")).count();
    let mut i = 0;
    while bullets > MAX_NOTE_LINES && i < lines.len() {
        if lines[i].starts_with("- ") {
            lines.remove(i);
            bullets -= 1;
        } else {
            i += 1;
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("md.tmp");
    std::fs::write(&tmp, lines.join("\n") + "\n")?;
    std::fs::rename(&tmp, &path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus_protocol::{ChainOutcome, PredicateResult, StepKind, StepOutput};

    pub(crate) fn surprised_step(
        summary: &str,
        preds: Vec<PredicateResult>,
        shown: &str,
    ) -> StepReport {
        StepReport {
            id: "s2".into(),
            kind: StepKind::Shell,
            verb: "shell".into(),
            summary: summary.into(),
            status: StepStatus::Surprised,
            predicates: preds,
            duration_ms: 5,
            checkpoint: None,
            output: Some(StepOutput {
                shown: shown.into(),
                total_lines: 3,
                truncated: false,
                log_path: None,
                exit_code: Some(1),
                images: Vec::new(),
            }),
        }
    }

    #[test]
    fn note_names_step_expected_and_got_with_hint() {
        let step = surprised_step(
            "shell pytest tests/test_login.py -q",
            vec![
                PredicateResult::fail("exit", "exit 0", "exit 1"),
                PredicateResult::pass("contains", "contains \"passed\"", ""),
            ],
            "collected 3 items\nE   ImportError: cannot import name 'refresh' from 'src.session'\n1 failed in 0.12s",
        );
        let report = ChainReport {
            chain_id: "c4".into(),
            note: String::new(),
            atomic: false,
            steps: vec![step],
            outcome: ChainOutcome::Surprise {
                step_id: "s2".into(),
                workspace: String::new(),
            },
            duration_ms: 1,
            model_text: String::new(),
        };
        assert_eq!(
            surprise_note(&report).unwrap(),
            "shell pytest tests/test_login.py -q: expected exit 0, got exit 1 (ImportError: cannot import name 'refresh' from 'src.session')"
        );
    }

    #[test]
    fn timings_are_stripped_and_long_lines_clipped() {
        assert_eq!(
            strip_timings("got 1 failed in 0.12s, 3 passed in 4ms"),
            "got 1 failed 3 passed"
        );
        let step = surprised_step(
            "shell x",
            vec![PredicateResult::fail("contains", "x".repeat(400), "y")],
            "",
        );
        let n = note_for_step(&step);
        assert_eq!(n.chars().count(), MAX_NOTE_CHARS);
        assert!(n.ends_with('…'));
    }

    #[test]
    fn append_dedupes_and_caps_but_keeps_user_lines() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".prometheus")).unwrap();
        std::fs::write(notes_path(ws.path()), "# Notes\nRun tests with -p.\n").unwrap();
        assert!(append_note(ws.path(), "a: expected 1, got 2").unwrap());
        assert!(!append_note(ws.path(), "a: expected 1, got 2").unwrap());
        for i in 0..MAX_NOTE_LINES + 5 {
            append_note(ws.path(), &format!("n{i}")).unwrap();
        }
        let text = std::fs::read_to_string(notes_path(ws.path())).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "# Notes");
        assert_eq!(lines[1], "Run tests with -p.");
        assert_eq!(
            lines.iter().filter(|l| l.starts_with("- ")).count(),
            MAX_NOTE_LINES
        );
        assert!(!text.contains("a: expected"));
        assert!(text.ends_with(&format!("- n{}\n", MAX_NOTE_LINES + 4)));
    }
}
