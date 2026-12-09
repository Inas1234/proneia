//! Totals per arm and the side-by-side text report.

use std::fmt::Write;

use super::run::{Arm, RunResult};

/// Sums over every result of one arm.
#[derive(Debug, Clone, PartialEq)]
pub struct Totals {
    pub runs: u32,
    pub passed: u32,
    pub calls: u32,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    /// `None` when any run's cost is unknown.
    pub cost_usd: Option<f64>,
    pub wall_ms: u64,
}

pub fn totals(results: &[RunResult], arm: Arm) -> Totals {
    let mut t = Totals {
        runs: 0,
        passed: 0,
        calls: 0,
        input_tokens: 0,
        cached_input_tokens: 0,
        output_tokens: 0,
        cost_usd: Some(0.0),
        wall_ms: 0,
    };
    for r in results.iter().filter(|r| r.arm == arm) {
        t.runs += 1;
        t.passed += u32::from(r.passed);
        t.calls += r.calls;
        t.input_tokens += r.input_tokens;
        t.cached_input_tokens += r.cached_input_tokens;
        t.output_tokens += r.output_tokens;
        t.wall_ms += r.wall_ms;
        t.cost_usd = match (t.cost_usd, r.cost_usd) {
            (Some(a), Some(b)) => Some(a + b),
            _ => None,
        };
    }
    t
}

/// `(run_ahead - baseline) / baseline * 100`; `None` when the baseline is zero.
pub fn delta_pct(run_ahead: f64, baseline: f64) -> Option<f64> {
    (baseline != 0.0).then(|| (run_ahead - baseline) / baseline * 100.0)
}

fn pct(run_ahead: f64, baseline: f64) -> String {
    match delta_pct(run_ahead, baseline) {
        Some(d) => format!("{d:+.0}%"),
        None => "n/a".into(),
    }
}

fn secs(ms: u64) -> String {
    format!("{:.1}s", ms as f64 / 1000.0)
}

fn cost(c: Option<f64>) -> String {
    c.map_or_else(|| "-".into(), |c| format!("${c:.4}"))
}

/// Token counts in k/M units, to keep the table narrow.
fn tok(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// Only runs that ended this way are fair to compare on cost: the model
/// stopped on its own, rather than being cut off or failing.
fn comparable_outcome(outcome: &str) -> bool {
    matches!(outcome, "finished" | "reply")
}

/// `passed` or `failed`, followed by the outcome unless it is `finished`,
/// e.g. `passed (timeout)`, `failed (error: ...)`. Used in progress lines.
pub fn verdict(r: &RunResult) -> String {
    let word = if r.passed { "passed" } else { "failed" };
    if r.outcome == "finished" { word.into() } else { format!("{word} ({})", r.outcome) }
}

/// Table form of [`verdict`]: `PASS`, `FAIL (max-calls)`; error details are
/// cut to `error` (the progress line and JSON keep them).
fn result_cell(r: &RunResult) -> String {
    let word = if r.passed { "PASS" } else { "FAIL" };
    match r.outcome.as_str() {
        "finished" => word.into(),
        o => format!("{word} ({})", o.split(':').next().unwrap_or(o)),
    }
}

fn row(s: &mut String, task: &str, arm: &str, result: &str, t: &Totals) {
    let _ = writeln!(
        s,
        "{task:<10} {arm:<10} {result:<18} {:>5} {:>7} {:>7} {:>7} {:>9} {:>7}",
        t.calls,
        tok(t.input_tokens),
        tok(t.cached_input_tokens),
        tok(t.output_tokens),
        cost(t.cost_usd),
        secs(t.wall_ms)
    );
}

pub fn render(results: &[RunResult]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for r in results {
        if !names.contains(&r.task.as_str()) {
            names.push(&r.task);
        }
    }
    let arms: Vec<(Arm, &str)> = [(Arm::RunAhead, "run-ahead"), (Arm::Baseline, "baseline")]
        .into_iter()
        .filter(|&(a, _)| results.iter().any(|r| r.arm == a))
        .collect();
    let find = |name: &str, arm: Arm| results.iter().find(|r| r.task == name && r.arm == arm);

    let mut s = String::new();
    let _ = writeln!(
        s,
        "{:<10} {:<10} {:<18} {:>5} {:>7} {:>7} {:>7} {:>9} {:>7}",
        "task", "arm", "result", "calls", "in", "cached", "out", "cost", "time"
    );
    for n in &names {
        for &(arm, label) in &arms {
            if let Some(r) = find(n, arm) {
                row(&mut s, n, label, &result_cell(r), &totals(std::slice::from_ref(r), arm));
            }
        }
    }
    let _ = writeln!(s);
    for &(arm, label) in &arms {
        let t = totals(results, arm);
        let passed = format!("passed {}/{}", t.passed, t.runs);
        row(&mut s, "total", label, &passed, &t);
    }
    let _ = writeln!(s, "{}", delta_line(results, &names, &arms));
    s
}

/// The run-ahead vs baseline delta, over only the tasks where both arms
/// passed and stopped on their own; or why there is no comparison.
fn delta_line(results: &[RunResult], names: &[&str], arms: &[(Arm, &str)]) -> String {
    match arms {
        [] => return "no comparison: nothing ran".into(),
        [(_, only)] => return format!("no comparison: only the {only} arm ran"),
        _ => {}
    }
    let ok = |name: &str, arm: Arm| {
        results
            .iter()
            .any(|r| r.task == name && r.arm == arm && r.passed && comparable_outcome(&r.outcome))
    };
    let comparable: Vec<&str> =
        names.iter().copied().filter(|n| ok(n, Arm::RunAhead) && ok(n, Arm::Baseline)).collect();
    if comparable.is_empty() {
        return format!(
            "no comparison: no task passed under both arms with outcome finished or reply (0/{} tasks)",
            names.len()
        );
    }
    let kept: Vec<RunResult> =
        results.iter().filter(|r| comparable.contains(&r.task.as_str())).cloned().collect();
    let ra = totals(&kept, Arm::RunAhead);
    let b = totals(&kept, Arm::Baseline);
    let mut line = format!(
        "delta over {}/{} tasks (run-ahead vs baseline): calls {}  in {}  out {}  time {}",
        comparable.len(),
        names.len(),
        pct(ra.calls.into(), b.calls.into()),
        pct(ra.input_tokens as f64, b.input_tokens as f64),
        pct(ra.output_tokens as f64, b.output_tokens as f64),
        pct(ra.wall_ms as f64, b.wall_ms as f64)
    );
    if let (Some(rc), Some(bc)) = (ra.cost_usd, b.cost_usd) {
        let _ = write!(line, "  cost {}", pct(rc, bc));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(task: &str, arm: Arm, calls: u32, cost_usd: Option<f64>) -> RunResult {
        RunResult {
            task: task.into(),
            arm,
            passed: true,
            outcome: "finished".into(),
            calls,
            input_tokens: 10,
            cached_input_tokens: 5,
            output_tokens: 2,
            cost_usd,
            wall_ms: 1000,
        }
    }

    #[test]
    fn delta_pct_basics() {
        assert_eq!(delta_pct(75.0, 100.0), Some(-25.0));
        assert_eq!(delta_pct(1.0, 0.0), None);
    }

    #[test]
    fn totals_sum_per_arm_and_cost_none_if_any_unknown() {
        let rs = vec![
            res("a", Arm::RunAhead, 3, Some(0.5)),
            res("b", Arm::RunAhead, 2, Some(0.25)),
            res("a", Arm::Baseline, 9, Some(1.0)),
        ];
        let ra = totals(&rs, Arm::RunAhead);
        assert_eq!((ra.runs, ra.calls, ra.passed, ra.cost_usd), (2, 5, 2, Some(0.75)));
        assert_eq!(totals(&rs, Arm::Baseline).calls, 9);
        let rs = vec![res("a", Arm::RunAhead, 3, Some(0.5)), res("b", Arm::RunAhead, 2, None)];
        assert_eq!(totals(&rs, Arm::RunAhead).cost_usd, None);
    }

    #[test]
    fn render_shows_tasks_totals_and_deltas() {
        let rs = vec![
            res("fix-bug", Arm::RunAhead, 3, Some(0.1)),
            res("fix-bug", Arm::Baseline, 4, Some(0.2)),
        ];
        let out = render(&rs);
        for want in ["fix-bug", "run-ahead", "baseline", "1/1", "-25%"] {
            assert!(out.contains(want), "missing {want}: {out}");
        }
    }

    fn find_delta(out: &str) -> Option<&str> {
        out.lines().find(|l| l.starts_with("delta"))
    }

    #[test]
    fn one_arm_has_no_delta_and_no_empty_arm_row() {
        let rs = vec![res("fix-bug", Arm::Baseline, 4, Some(0.2)), res("csv", Arm::Baseline, 2, Some(0.1))];
        let out = render(&rs);
        assert!(find_delta(&out).is_none(), "{out}");
        assert!(!out.contains("-100%"), "{out}");
        assert!(!out.contains("run-ahead"), "{out}");
        assert!(!out.contains("0/0"), "{out}");
        assert!(out.contains("no comparison"), "{out}");
        assert!(out.contains("2/2"), "{out}");
    }

    #[test]
    fn delta_covers_only_comparable_tasks() {
        let mut errored = res("csv", Arm::RunAhead, 0, None);
        errored.outcome = "error: model unavailable".into();
        errored.passed = false;
        errored.wall_ms = 10;
        let mut censored = res("snake", Arm::Baseline, 20, Some(5.0));
        censored.outcome = "max-calls".into();
        let rs = vec![
            res("fix-bug", Arm::RunAhead, 3, Some(0.1)),
            res("fix-bug", Arm::Baseline, 4, Some(0.2)),
            errored,
            res("csv", Arm::Baseline, 6, Some(0.3)),
            res("snake", Arm::RunAhead, 2, Some(0.1)),
            censored,
        ];
        let out = render(&rs);
        let delta = find_delta(&out).unwrap_or_else(|| panic!("no delta line: {out}"));
        assert!(delta.contains("over 1/3 tasks"), "{delta}");
        assert!(delta.contains("calls -25%"), "{delta}");
        assert!(delta.contains("cost -50%"), "{delta}");
        assert!(delta.contains("time +0%"), "{delta}");
    }

    #[test]
    fn no_comparable_task_explains_instead_of_delta() {
        let mut timed_out = res("fix-bug", Arm::RunAhead, 3, Some(0.1));
        timed_out.outcome = "timeout".into();
        let rs = vec![timed_out, res("fix-bug", Arm::Baseline, 4, Some(0.2))];
        let out = render(&rs);
        assert!(find_delta(&out).is_none(), "{out}");
        assert!(out.contains("no comparison"), "{out}");
    }

    #[test]
    fn cost_delta_only_when_both_arms_know_it() {
        let rs = vec![res("fix-bug", Arm::RunAhead, 3, None), res("fix-bug", Arm::Baseline, 4, Some(0.2))];
        let delta = render(&rs);
        let delta = find_delta(&delta).unwrap();
        assert!(delta.contains("over 1/1 tasks") && !delta.contains("cost"), "{delta}");
    }

    #[test]
    fn cells_show_outcome_tokens_and_cost() {
        let mut timed_out = res("fix-bug", Arm::RunAhead, 3, None);
        timed_out.outcome = "timeout".into();
        timed_out.input_tokens = 12_345;
        let mut censored = res("fix-bug", Arm::Baseline, 20, Some(0.25));
        censored.outcome = "max-calls".into();
        censored.passed = false;
        let out = render(&[timed_out, censored]);
        for want in ["PASS (timeout)", "FAIL (max-calls)", "12.3k", "$0.2500", "in", "cached", "out", "cost"] {
            assert!(out.contains(want), "missing {want}: {out}");
        }
        let finished = render(&[res("a", Arm::RunAhead, 1, Some(0.1))]);
        assert!(finished.contains("PASS") && !finished.contains("(finished)"), "{finished}");
    }

    #[test]
    fn verdict_names_every_outcome_but_finished() {
        let mut r = res("a", Arm::RunAhead, 1, None);
        assert_eq!(verdict(&r), "passed");
        r.outcome = "timeout".into();
        assert_eq!(verdict(&r), "passed (timeout)");
        r.passed = false;
        r.outcome = "max-calls".into();
        assert_eq!(verdict(&r), "failed (max-calls)");
    }
}
