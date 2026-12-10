//! The compact text returned to the model (`ChainReport.model_text`).

use prometheus_protocol::{Action, Step, StepReport};

use crate::output::last_lines;

/// One buffered observe output.
pub struct Observed {
    pub header: String,
    pub text: String,
}

/// `chain c3: 4/4 steps as expected (edit s1, shell s2, shell s3, read s4)`
/// followed by any extra lines and the buffered observe outputs.
pub fn clean(
    chain_id: &str,
    reports: &[StepReport],
    extra: &[String],
    observed: &[Observed],
) -> String {
    let list: Vec<String> = reports
        .iter()
        .map(|r| format!("{} {}", r.verb, r.id))
        .collect();
    let mut out = format!(
        "chain {chain_id}: {n}/{n} steps as expected ({})",
        list.join(", "),
        n = reports.len()
    );
    for line in extra {
        out.push('\n');
        out.push_str(line);
    }
    push_observed(&mut out, observed);
    out
}

pub struct SurpriseText<'a> {
    pub chain_id: &'a str,
    pub step: &'a Step,
    pub expected: String,
    pub got: String,
    /// Full output of the surprised step.
    pub output: &'a str,
    pub log_path: Option<&'a str>,
    pub tail: usize,
    pub workspace: String,
    pub not_run: Vec<String>,
}

/// ```text
/// SURPRISE in chain c4 at s2 (shell: pytest tests/test_login.py -q)
/// expected: exit 0, contains "passed"
/// got:      exit 1
/// output (last 40 of 212 lines, full output in .prometheus/logs/c4-s2.log):
///   E   ImportError: cannot import name 'refresh' from 'src.session'
/// workspace: restored to before s2 (s1 edit kept)
/// not run: s3, s4
/// ```
pub fn surprise(s: &SurpriseText<'_>, observed: &[Observed]) -> String {
    let mut out = format!(
        "SURPRISE in chain {} at {} ({})\n",
        s.chain_id,
        s.step.id,
        step_detail(&s.step.action)
    );
    out.push_str(&format!("expected: {}\n", s.expected));
    out.push_str(&format!("got:      {}\n", s.got));
    if !s.output.trim().is_empty() {
        let (lines, total) = last_lines(s.output, s.tail);
        if total > lines.len() {
            let log = s
                .log_path
                .map(|p| format!(", full output in {p}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "output (last {} of {} lines{}):\n",
                lines.len(),
                total,
                log
            ));
        } else {
            out.push_str("output:\n");
        }
        for l in lines {
            out.push_str("  ");
            out.push_str(l);
            out.push('\n');
        }
    }
    out.push_str(&format!("workspace: {}", s.workspace));
    if !s.not_run.is_empty() {
        out.push_str(&format!("\nnot run: {}", s.not_run.join(", ")));
    }
    push_observed(&mut out, observed);
    out
}

fn push_observed(out: &mut String, observed: &[Observed]) {
    for o in observed {
        out.push_str(&format!("\n--- {} ---\n", o.header));
        if o.text.is_empty() {
            out.push_str("(no output)");
        } else {
            out.push_str(o.text.trim_end_matches('\n'));
        }
    }
}

/// `shell: pytest -q`, `edit: src/auth.py`, `finish: final checks`.
pub fn step_detail(a: &Action) -> String {
    match a {
        Action::Read {
            path,
            lines: Some(r),
        } => format!("read: {path} [{}-{}]", r.start, r.end),
        Action::Read { path, lines: None } => format!("read: {path}"),
        Action::Shell { cmd, .. } => format!("shell: {}", one_line(cmd, 120)),
        Action::Edit { path, .. } | Action::MultiEdit { path, .. } => format!("edit: {path}"),
        Action::Write { path, .. } => format!("write: {path}"),
        Action::Finish { .. } => "finish: final checks".into(),
        Action::Custom { tool, args } => {
            let a = serde_json::to_string(args).unwrap_or_default();
            if args.is_empty() {
                tool.clone()
            } else {
                format!("{tool}: {}", one_line(&a, 120))
            }
        }
    }
}

pub fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        let cut: String = flat.chars().take(max.saturating_sub(3)).collect();
        format!("{cut}...")
    } else {
        flat
    }
}

pub fn rejected(chain_id: &str, errors: &[String]) -> String {
    let mut out = format!("chain {chain_id} rejected; nothing ran:");
    for e in errors {
        out.push_str("\n- ");
        out.push_str(e);
    }
    out.push_str("\nFix the chain and send it again.");
    out
}

/// A streamed chain rejected after some of its steps had already started:
/// they were undone (`workspace` says how).
pub fn rejected_after_run(chain_id: &str, errors: &[String], workspace: &str) -> String {
    let mut out = format!(
        "chain {chain_id} rejected; the steps that already ran were rolled back ({workspace}):"
    );
    for e in errors {
        out.push_str("\n- ");
        out.push_str(e);
    }
    out.push_str("\nFix the chain and send it again.");
    out
}

pub fn declined(chain_id: &str, reason: &str) -> String {
    format!("chain {chain_id} not run: {reason}")
}
