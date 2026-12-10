//! How many model calls a chain saved compared with a one-action-per-call
//! loop such as Claude Code's.
//!
//! A one-step loop would have spent a call on every step that ran, then
//! one more to answer, so a chain of `n` steps saves `n - 1` calls. Steps
//! that only re-check what the same chain just wrote (reading the file
//! back, grepping it) are not counted: a one-step loop would not have run
//! them at all, so they saved nothing. A step whose output goes back to the
//! model (a `read` with no expectation, a shell step with `observe: true`)
//! is an observation the model asked for, and it still counts.

use std::collections::HashSet;

use prometheus_protocol::{Action, Chain, ChainReport, StepStatus};

/// Commands that only look at files. A shell step made of these that names
/// a path the chain wrote earlier is a re-check.
const INSPECT: &[&str] = &[
    "grep", "rg", "egrep", "fgrep", "cat", "head", "tail", "wc", "ls", "test", "[", "stat",
    "file", "findstr", "type", "Select-String", "Get-Content", "Test-Path",
];

/// Ids of the steps in `chain` that only check, with an expectation, a
/// file written or edited earlier in the same chain.
pub fn recheck_steps(chain: &Chain) -> HashSet<String> {
    let mut written: Vec<&str> = Vec::new();
    let mut out = HashSet::new();
    for step in &chain.steps {
        let checks = step.expect.as_ref().is_some_and(|e| !e.is_empty());
        match &step.action {
            Action::Write { path, .. }
            | Action::Edit { path, .. }
            | Action::MultiEdit { path, .. } => written.push(path),
            Action::Read { path, .. } if checks && written.iter().any(|w| same_path(w, path)) => {
                out.insert(step.id.clone());
            }
            Action::Shell { cmd, observe: false, .. }
                if checks && inspects_only(cmd) && names_any(cmd, &written) =>
            {
                out.insert(step.id.clone());
            }
            _ => {}
        }
    }
    out
}

/// Calls saved by a chain that ran, leaving out the steps in `rechecks`.
pub fn calls_saved(report: &ChainReport, rechecks: &HashSet<String>) -> usize {
    report
        .steps
        .iter()
        .filter(|s| {
            matches!(
                s.status,
                StepStatus::Passed | StepStatus::Observed | StepStatus::Surprised | StepStatus::RolledBack
            ) && !rechecks.contains(&s.id)
        })
        .count()
        .saturating_sub(1)
}

fn same_path(a: &str, b: &str) -> bool {
    let norm = |p: &str| p.trim_start_matches("./").replace('\\', "/");
    norm(a) == norm(b)
}

/// Every command in a `|`, `&&`, `||` or `;` sequence is an inspection.
fn inspects_only(cmd: &str) -> bool {
    cmd.split(['|', ';', '&'])
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .all(|seg| {
            let first = seg.split_whitespace().next().unwrap_or("");
            INSPECT.iter().any(|c| c.eq_ignore_ascii_case(first))
        })
}

fn names_any(cmd: &str, paths: &[&str]) -> bool {
    let cmd = cmd.replace('\\', "/");
    paths
        .iter()
        .any(|p| cmd.contains(p.trim_start_matches("./").replace('\\', "/").as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus_protocol::{StepKind, StepReport};
    use serde_json::json;

    fn chain(v: serde_json::Value) -> Chain {
        serde_json::from_value(v).unwrap()
    }

    fn ran(ids: &[&str]) -> ChainReport {
        ChainReport {
            chain_id: "c1".into(),
            note: String::new(),
            atomic: false,
            steps: ids
                .iter()
                .map(|id| StepReport {
                    id: (*id).into(),
                    kind: StepKind::Shell,
                    verb: "shell".into(),
                    summary: String::new(),
                    status: StepStatus::Passed,
                    predicates: Vec::new(),
                    duration_ms: 0,
                    checkpoint: None,
                    output: None,
                })
                .collect(),
            outcome: prometheus_protocol::ChainOutcome::Clean,
            duration_ms: 0,
            model_text: String::new(),
        }
    }

    #[test]
    fn reading_back_or_grepping_a_written_file_saves_nothing() {
        let c = chain(json!({"steps": [
            {"id": "s1", "do": "write", "path": "index.html", "content": "x", "expect": {"file_exists": true}},
            {"id": "s2", "do": "read", "path": "./index.html", "expect": {"contains": "<!DOCTYPE html>"}},
            {"id": "s3", "do": "shell", "cmd": "grep -c 'id=\"faq\"' index.html", "expect": {"exit": 0}},
            {"id": "s4", "do": "finish", "summary": "done"}
        ]}));
        let r = recheck_steps(&c);
        assert_eq!(r, HashSet::from(["s2".to_string(), "s3".to_string()]));
        // Write, then answer: one call saved, not three.
        assert_eq!(calls_saved(&ran(&["s1", "s2", "s3", "s4"]), &r), 1);
    }

    #[test]
    fn tests_and_reads_of_other_files_still_count() {
        let c = chain(json!({"steps": [
            {"id": "s1", "do": "read", "path": "a.py"},
            {"id": "s2", "do": "edit", "path": "a.py", "find": "x", "replace": "y", "expect": {"applied": 1}},
            {"id": "s3", "do": "shell", "cmd": "pytest -q a_test.py", "expect": {"exit": 0}},
            {"id": "s4", "do": "shell", "cmd": "grep -n TODO b.py", "expect": {"exit": 0}},
            {"id": "s5", "do": "finish", "summary": "done"}
        ]}));
        let r = recheck_steps(&c);
        assert!(r.is_empty(), "{r:?}");
        assert_eq!(calls_saved(&ran(&["s1", "s2", "s3", "s4", "s5"]), &r), 4);
    }

    #[test]
    fn reading_a_written_file_to_see_it_is_an_observation() {
        let c = chain(json!({"steps": [
            {"id": "s1", "do": "edit", "path": "greet.txt", "find": "a", "replace": "b", "expect": {"applied": 1}},
            {"id": "s2", "do": "read", "path": "greet.txt"},
            {"id": "s3", "do": "shell", "cmd": "cat greet.txt", "observe": true}
        ]}));
        assert!(recheck_steps(&c).is_empty());
    }

    #[test]
    fn a_multi_edit_counts_as_a_write() {
        let c = chain(json!({"steps": [
            {"id": "s1", "do": "edit", "path": "index.html", "edits": [
                {"find": "a", "replace": "b"}, {"find": "c", "replace": "d", "all": true}],
             "expect": {"applied": 2}},
            {"id": "s2", "do": "read", "path": "index.html", "expect": {"contains": "b"}},
            {"id": "s3", "do": "shell", "cmd": "grep -c d index.html", "expect": {"exit": 0}},
            {"id": "s4", "do": "finish", "summary": "done"}
        ]}));
        assert!(matches!(c.steps[0].action, Action::MultiEdit { .. }));
        let r = recheck_steps(&c);
        assert_eq!(r, HashSet::from(["s2".to_string(), "s3".to_string()]));
        assert_eq!(calls_saved(&ran(&["s1", "s2", "s3", "s4"]), &r), 1);
    }

    #[test]
    fn a_command_that_does_more_than_inspect_is_not_a_recheck() {
        let c = chain(json!({"steps": [
            {"id": "s1", "do": "write", "path": "app.py", "content": "x", "expect": {"file_exists": true}},
            {"id": "s2", "do": "shell", "cmd": "python app.py | grep ok", "expect": {"exit": 0}}
        ]}));
        assert!(recheck_steps(&c).is_empty());
    }
}
