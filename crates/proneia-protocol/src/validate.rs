//! Structural validation run before any step executes. A rejected chain
//! costs one turn and returns these errors to the model.

use std::collections::HashSet;

use crate::chain::{Action, Chain, Step, StepKind};
use crate::expect::{Expect, FileExists, predicate_kind_error};
use crate::side_effect::{Classifier, SideEffect};

pub struct ValidationContext<'a> {
    pub classifier: &'a dyn Classifier,
    /// Current adaptive cap on steps per chain.
    pub max_steps: u32,
    /// Custom tool names registered by extensions.
    pub custom_tools: &'a [String],
    /// Custom predicate names registered by extensions.
    pub custom_predicates: &'a [String],
}

pub fn validate(chain: &Chain, cx: &ValidationContext<'_>) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    if chain.steps.is_empty() {
        errs.push("chain has no steps".to_string());
    }
    if chain.steps.len() as u32 > cx.max_steps {
        errs.push(format!("chain has {} steps; the current limit is {}", chain.steps.len(), cx.max_steps));
    }
    let mut seen = HashSet::new();
    let multi = chain.steps.len() > 1;
    for (i, step) in chain.steps.iter().enumerate() {
        let id = &step.id;
        errs.extend(id_errors(step, i, &mut seen));
        if let Some(e) = unknown_tool(step, cx) {
            errs.push(e);
            continue;
        }
        if matches!(step.action, Action::Finish { .. }) && i + 1 != chain.steps.len() {
            errs.push(format!("step {id}: finish must be the last step"));
        }
        let class = cx.classifier.classify(step);
        if class == SideEffect::Irreversible && multi {
            errs.push(format!(
                "step {id} ({}) is irreversible and must be sent alone in a chain of length 1",
                step.action.summary()
            ));
        }
        errs.extend(expect_errors(step, class, cx));
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

/// The checks `validate` makes on one step on its own, for a step that
/// arrives while the rest of its chain is still being written. `index` is
/// its 0-based position; `seen` holds the ids of the steps before it (this
/// step's id is added). Left out are the rules that need the whole chain:
/// the step count, `finish` last, and an irreversible step alone.
pub fn validate_step(step: &Step, index: usize, seen: &mut HashSet<String>, cx: &ValidationContext<'_>) -> Vec<String> {
    let mut errs = id_errors(step, index, seen);
    if let Some(e) = unknown_tool(step, cx) {
        errs.push(e);
        return errs;
    }
    errs.extend(expect_errors(step, cx.classifier.classify(step), cx));
    errs
}

fn id_errors(step: &Step, index: usize, seen: &mut HashSet<String>) -> Vec<String> {
    let id = &step.id;
    if id.trim().is_empty() {
        vec![format!("step {} has an empty id", index + 1)]
    } else if !seen.insert(id.clone()) {
        vec![format!("duplicate step id {id}")]
    } else {
        Vec::new()
    }
}

fn unknown_tool(step: &Step, cx: &ValidationContext<'_>) -> Option<String> {
    match &step.action {
        Action::Custom { tool, .. } if !cx.custom_tools.iter().any(|t| t == tool) => {
            Some(format!("step {}: unknown step type `{tool}`", step.id))
        }
        _ => None,
    }
}

fn expect_errors(step: &Step, class: SideEffect, cx: &ValidationContext<'_>) -> Vec<String> {
    let id = &step.id;
    let mut errs = Vec::new();
    let background = match &step.action {
        Action::Shell { background, .. } => background.as_ref(),
        _ => None,
    };
    if let Some(e) = &step.expect {
        for k in e.custom.keys() {
            if !cx.custom_predicates.iter().any(|p| p == k) {
                errs.push(format!("step {id}: unknown predicate `{k}`"));
            }
        }
        if let Some(why) = trivial_reason(e) {
            errs.push(format!("step {id}: {why}"));
        }
        let kind = step.action.kind();
        for name in e.builtin_names() {
            if let Some(why) = predicate_kind_error(name, kind) {
                errs.push(format!("step {id}: {why}{}", kind_hint(name, kind)));
            } else if background.is_some() && matches!(name, "exit" | "exit_nonzero" | "tests") {
                errs.push(format!(
                    "step {id}: `{name}` does not apply to a background shell step (the process keeps running); use `ready`, or `contains`/`matches` on its startup output"
                ));
            }
        }
    }
    let needs_expect = class.is_mutating() && !matches!(step.action, Action::Finish { .. });
    let has_real = step.expect.as_ref().is_some_and(|e| !e.is_empty());
    // A background process's readiness condition is a real check.
    let has_ready = background.and_then(|b| b.ready.as_ref()).is_some_and(|r| !r.is_empty());
    if needs_expect && !has_real && !has_ready {
        let or_ready = if background.is_some() { " or a `ready` condition" } else { "" };
        errs.push(format!(
            "step {id} ({}) changes the workspace and needs an `expect` with at least one predicate{or_ready}",
            step.action.summary()
        ));
    }
    errs
}

/// What to use instead of a predicate that does not fit the step kind.
fn kind_hint(name: &str, kind: StepKind) -> &'static str {
    match (name, kind) {
        ("contains" | "not_contains" | "matches", StepKind::Write | StepKind::Edit) => {
            "; check written content with a following `read` step, and give this step `file_exists`, `applied` or `max_lines_changed`"
        }
        (_, StepKind::Read) => "; a read step takes `contains`, `not_contains`, `matches` or `file_exists`",
        (_, StepKind::Write) => "; a write step takes `file_exists` or `max_lines_changed`",
        (_, StepKind::Edit) => "; an edit step takes `applied`, `file_exists` or `max_lines_changed`",
        _ => "",
    }
}

/// Predicates that are always true are rejected so unsafe steps cannot
/// pass unchecked.
fn trivial_reason(e: &Expect) -> Option<String> {
    let empty = |s: &str| s.trim().is_empty();
    if let Some(c) = &e.contains
        && c.items().iter().any(|s| empty(s)) {
            return Some("`contains` with an empty string is always true".into());
        }
    if let Some(c) = &e.not_contains
        && c.items().iter().any(|s| empty(s)) {
            return Some("`not_contains` with an empty string is always false".into());
        }
    if let Some(m) = &e.matches {
        let t = m.trim();
        if t.is_empty() || t == ".*" || t == "^.*$" || t == ".*?" || t == "(?s).*" {
            return Some("`matches` with a match-anything regex is always true".into());
        }
    }
    if let Some(FileExists::Path(p)) = &e.file_exists
        && empty(p) {
            return Some("`file_exists` with an empty path".into());
        }
    if e.exit_nonzero == Some(false) {
        return Some("`exit_nonzero: false` checks nothing; use `exit: 0`".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::Step;

    struct Simple;
    impl Classifier for Simple {
        fn classify(&self, s: &Step) -> SideEffect {
            match &s.action {
                Action::Edit { .. } | Action::Write { .. } => SideEffect::Reversible,
                Action::Shell { cmd, .. } if cmd.starts_with("git push") => SideEffect::Irreversible,
                _ => SideEffect::ReadOnly,
            }
        }
    }

    fn cx() -> ValidationContext<'static> {
        ValidationContext { classifier: &Simple, max_steps: 8, custom_tools: &[], custom_predicates: &[] }
    }

    fn chain(json: &str) -> Chain {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn rejects_mutating_step_without_expect() {
        let c = chain(r#"{"steps":[{"id":"s1","do":"edit","path":"a","find":"x","replace":"y"}]}"#);
        assert!(validate(&c, &cx()).unwrap_err()[0].contains("needs an `expect`"));
        let c = chain(r#"{"steps":[{"id":"s1","do":"write","path":"a","content":"x","expect":{}}]}"#);
        assert!(validate(&c, &cx()).is_err());
    }

    #[test]
    fn rejects_trivial_and_irreversible_in_chain() {
        let c = chain(r#"{"steps":[{"id":"s1","do":"shell","cmd":"ls","expect":{"contains":""}}]}"#);
        assert!(validate(&c, &cx()).is_err());
        let c = chain(r#"{"steps":[{"id":"s1","do":"shell","cmd":"ls","expect":{"exit":0}},{"id":"s2","do":"shell","cmd":"git push","expect":{"exit":0}}]}"#);
        assert!(validate(&c, &cx()).unwrap_err()[0].contains("irreversible"));
    }

    #[test]
    fn rejects_output_predicates_on_write_and_edit_steps() {
        let c = chain(r#"{"steps":[{"id":"s1","do":"write","path":"index.html","content":"<html>","expect":{"contains":"restartBtn"}}]}"#);
        let errs = validate(&c, &cx()).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("step s1: `contains` applies to shell, read and custom steps, not to a write step")),
            "{errs:?}"
        );
        let c = chain(r#"{"steps":[{"id":"s1","do":"edit","path":"a","find":"x","replace":"y","expect":{"applied":1,"matches":"y+"}}]}"#);
        let errs = validate(&c, &cx()).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("step s1: `matches` applies to shell, read and custom steps, not to an edit step")),
            "{errs:?}"
        );
    }

    #[test]
    fn rejects_every_predicate_on_a_step_kind_it_does_not_apply_to() {
        let cases = [
            (r#"{"id":"s1","do":"read","path":"a","expect":{"exit":0}}"#, "`exit` applies to shell and custom steps, not to a read step"),
            (r#"{"id":"s1","do":"write","path":"a","content":"x","expect":{"exit_nonzero":true}}"#, "`exit_nonzero` applies to shell and custom steps, not to a write step"),
            (r#"{"id":"s1","do":"write","path":"a","content":"x","expect":{"not_contains":"y"}}"#, "`not_contains` applies to shell, read and custom steps, not to a write step"),
            (r#"{"id":"s1","do":"read","path":"a","expect":{"tests":{"pass":["t"]}}}"#, "`tests` applies to shell and custom steps, not to a read step"),
            (r#"{"id":"s1","do":"write","path":"a","content":"x","expect":{"applied":1}}"#, "`applied` applies to edit steps, not to a write step"),
            (r#"{"id":"s1","do":"shell","cmd":"ls","expect":{"max_lines_changed":3}}"#, "`max_lines_changed` applies to edit and write steps, not to a shell step"),
        ];
        for (step, want) in cases {
            let c = chain(&format!(r#"{{"steps":[{step}]}}"#));
            let errs = validate(&c, &cx()).unwrap_err();
            assert!(errs.iter().any(|e| e.contains(want)), "{step}: {errs:?}");
        }
        // Fitting predicates still pass.
        let c = chain(r#"{"steps":[{"id":"s1","do":"write","path":"a","content":"x","expect":{"file_exists":true,"max_lines_changed":5}},{"id":"s2","do":"read","path":"a","expect":{"contains":"x"}},{"id":"s3","do":"shell","cmd":"ls","expect":{"exit":0,"matches":"a"}}]}"#);
        validate(&c, &cx()).unwrap();
    }

    #[test]
    fn validate_step_checks_one_step_without_the_chain_rules() {
        let mut seen = HashSet::new();
        let c = chain(r#"{"steps":[
            {"id":"s1","do":"shell","cmd":"git push","expect":{"exit":0}},
            {"id":"s1","do":"write","path":"a","content":"x","expect":{"contains":"x"}},
            {"id":"s3","do":"finish","summary":"ok"},
            {"id":"s4","do":"deploy"},
            {"id":"s5","do":"edit","path":"a","find":"x","replace":"y"}]}"#);
        let per: Vec<Vec<String>> = c.steps.iter().enumerate().map(|(i, s)| validate_step(s, i, &mut seen, &cx())).collect();
        // Irreversible-not-alone and finish-not-last need the whole chain.
        assert!(per[0].is_empty(), "{:?}", per[0]);
        assert!(per[2].is_empty(), "{:?}", per[2]);
        assert_eq!(per[1][0], "duplicate step id s1");
        assert!(per[1][1].contains("`contains` applies to shell, read and custom steps"), "{:?}", per[1]);
        assert_eq!(per[3], vec!["step s4: unknown step type `deploy`".to_string()]);
        assert!(per[4][0].contains("needs an `expect`"), "{:?}", per[4]);
        // `validate` reports the same per-step errors, in order, plus the
        // chain-level ones.
        let all = validate(&c, &cx()).unwrap_err();
        let flat: Vec<&String> = per.iter().flatten().collect();
        let without_chain_rules: Vec<&String> = all
            .iter()
            .filter(|e| !e.contains("irreversible") && !e.contains("must be the last step"))
            .collect();
        assert_eq!(without_chain_rules, flat);
    }

    #[test]
    fn background_shell_needs_ready_or_expect_and_no_exit() {
        let c = chain(r#"{"steps":[{"id":"s1","do":"shell","cmd":"npm run dev","background":"web","ready":{"port":3000}}]}"#);
        validate(&c, &cx_mutating()).unwrap();
        let c = chain(r#"{"steps":[{"id":"s1","do":"shell","cmd":"npm run dev","background":"web","ready":{"timeout_secs":5}}]}"#);
        let errs = validate(&c, &cx_mutating()).unwrap_err();
        assert!(errs[0].contains("or a `ready` condition"), "{errs:?}");
        let c = chain(r#"{"steps":[{"id":"s1","do":"shell","cmd":"npm run dev","background":"web","expect":{"exit":0}}]}"#);
        let errs = validate(&c, &cx_mutating()).unwrap_err();
        assert!(errs[0].contains("`exit` does not apply to a background shell step"), "{errs:?}");
        let c = chain(r#"{"steps":[{"id":"s1","do":"shell","cmd":"npm run dev","background":"web","expect":{"contains":"ready"}}]}"#);
        validate(&c, &cx_mutating()).unwrap();
    }

    struct AllMutating;
    impl Classifier for AllMutating {
        fn classify(&self, _: &Step) -> SideEffect {
            SideEffect::Compensable
        }
    }

    fn cx_mutating() -> ValidationContext<'static> {
        ValidationContext { classifier: &AllMutating, max_steps: 8, custom_tools: &[], custom_predicates: &[] }
    }

    #[test]
    fn accepts_spec_like_chain() {
        let c = chain(r#"{"steps":[{"id":"s1","do":"edit","path":"a","find":"x","replace":"y","expect":{"applied":1}},{"id":"s2","do":"read","path":"a"},{"id":"s3","do":"finish","summary":"ok"}]}"#);
        validate(&c, &cx()).unwrap();
    }
}
