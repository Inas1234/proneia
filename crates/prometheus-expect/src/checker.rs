//! `BuiltinChecker`: checks the built-in predicates of an `Expect` against
//! the `Observation` of one finished step.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use prometheus_protocol::expect::predicate_kind_error;
use prometheus_protocol::{
    Expect, ExpectationChecker, FileExists, Observation, PredicateResult, StepKind, StrOrList,
    TestsExpect,
};
use regex::RegexBuilder;

use crate::runners::{Runner, TestRun, TestStatus, parse_test_results, test_name_matches};
use crate::text::{clean, join_and, join_quoted, line_at, line_count, quote, truncate};

/// Default cap on the compiled size of a `matches` regex (4 MiB). Large
/// enough for Unicode classes like `\w{50}`, small enough to refuse
/// patterns that would take seconds to compile.
pub const DEFAULT_REGEX_SIZE_LIMIT: usize = 4 << 20;

/// Most problems listed in one `tests` result before the rest are counted.
const MAX_LISTED_PROBLEMS: usize = 6;

/// Checks every built-in predicate in an [`Expect`]. Results come back in
/// the order the fields are declared in `Expect` (`exit`, `exit_nonzero`,
/// `contains`, `not_contains`, `matches`, `tests`, `applied`, `file_exists`,
/// `max_lines_changed`), one result per predicate present. `Expect::custom`
/// keys are ignored: extensions check those.
#[derive(Debug, Clone)]
pub struct BuiltinChecker {
    regex_size_limit: usize,
}

impl Default for BuiltinChecker {
    fn default() -> Self {
        Self {
            regex_size_limit: DEFAULT_REGEX_SIZE_LIMIT,
        }
    }
}

#[async_trait]
impl ExpectationChecker for BuiltinChecker {
    async fn check(&self, expect: &Expect, obs: &Observation) -> Vec<PredicateResult> {
        self.check_sync(expect, obs)
    }
}

impl BuiltinChecker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Caps the compiled size of `matches` regexes. The `regex` crate already
    /// matches in linear time; this bounds memory and compile time.
    pub fn with_regex_size_limit(mut self, bytes: usize) -> Self {
        self.regex_size_limit = bytes;
        self
    }

    /// The synchronous core of [`ExpectationChecker::check`]. It reads only
    /// the file system (`file_exists`, JUnit reports) and never blocks long.
    pub fn check_sync(&self, expect: &Expect, obs: &Observation) -> Vec<PredicateResult> {
        let text = Text::new(&obs.output);
        let mut out = Vec::new();
        if let Some(code) = expect.exit {
            out.push(check_exit(code, obs));
        }
        if let Some(flag) = expect.exit_nonzero {
            out.push(check_exit_nonzero(flag, obs));
        }
        if let Some(c) = &expect.contains {
            out.push(check_contains(c, obs, &text));
        }
        if let Some(c) = &expect.not_contains {
            out.push(check_not_contains(c, obs, &text));
        }
        if let Some(pattern) = &expect.matches {
            out.push(self.check_matches(pattern, obs, &text));
        }
        if let Some(t) = &expect.tests {
            out.push(check_tests(t, obs));
        }
        if let Some(n) = expect.applied {
            out.push(check_applied(n, obs));
        }
        if let Some(f) = &expect.file_exists {
            out.push(check_file_exists(f, obs));
        }
        if let Some(n) = expect.max_lines_changed {
            out.push(check_max_lines(n, obs));
        }
        out
    }

    fn check_matches(&self, pattern: &str, obs: &Observation, text: &Text<'_>) -> PredicateResult {
        const NAME: &str = "matches";
        let expected = format!("matches /{}/", truncate(pattern, 80));
        if let Some(r) = not_applicable(NAME, &expected, obs.kind) {
            return r;
        }
        let re = match RegexBuilder::new(pattern)
            .multi_line(true)
            .size_limit(self.regex_size_limit)
            .dfa_size_limit(self.regex_size_limit.saturating_mul(2))
            .nest_limit(100)
            .build()
        {
            Ok(re) => re,
            Err(e) => {
                return PredicateResult::fail(
                    NAME,
                    expected,
                    format!("invalid regex: {}", regex_error(&e)),
                );
            }
        };
        for v in text.variants() {
            if let Some(m) = re.find(v) {
                let (line, _) = line_at(v, m.start());
                let got = format!("matched {} at line {line}", quote(m.as_str()));
                return PredicateResult::pass(NAME, expected, got);
            }
        }
        PredicateResult::fail(NAME, expected, no_match(text))
    }
}

// ---------------------------------------------------------------------------
// Output text

/// The full output, plus a cleaned copy (ANSI escapes stripped, line endings
/// normalized) that output predicates also accept.
struct Text<'a> {
    raw: &'a str,
    clean: Cow<'a, str>,
}

impl<'a> Text<'a> {
    fn new(raw: &'a str) -> Self {
        Self {
            raw,
            clean: clean(raw),
        }
    }

    /// Cleaned text first, then the raw text when it differs.
    fn variants(&self) -> impl Iterator<Item = &str> {
        let raw = matches!(self.clean, Cow::Owned(_)).then_some(self.raw);
        std::iter::once(self.clean.as_ref()).chain(raw)
    }

    fn contains(&self, needle: &str) -> bool {
        self.variants().any(|v| v.contains(needle))
    }

    /// Line number and text of the first occurrence of `needle`.
    fn locate(&self, needle: &str) -> Option<(usize, &str)> {
        self.variants()
            .find_map(|v| v.find(needle).map(|pos| line_at(v, pos)))
    }
}

fn no_match(text: &Text<'_>) -> String {
    match line_count(&text.clean) {
        0 => "output is empty".to_owned(),
        1 => "no match in 1 line of output".to_owned(),
        n => format!("no match in {n} lines of output"),
    }
}

// ---------------------------------------------------------------------------
// Applicability

fn with_article(kind: StepKind) -> String {
    let k = kind.as_str();
    let article = if k.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    };
    format!("{article} {k}")
}

/// A failed result when `name` does not apply to the step kind, e.g.
/// "`exit` applies to shell and custom steps, not to a read step". The rule
/// lives in `prometheus_protocol::expect`, shared with chain validation.
fn not_applicable(name: &str, expected: &str, kind: StepKind) -> Option<PredicateResult> {
    predicate_kind_error(name, kind).map(|got| PredicateResult::fail(name, expected, got))
}

// ---------------------------------------------------------------------------
// exit / exit_nonzero

fn missing_exit_code(kind: StepKind) -> String {
    match kind {
        StepKind::Shell => "no exit code (the process was killed or timed out)".to_owned(),
        k => format!("{} step reported no exit code", with_article(k)),
    }
}

fn check_exit(want: i32, obs: &Observation) -> PredicateResult {
    const NAME: &str = "exit";
    let expected = format!("exit {want}");
    if let Some(r) = not_applicable(NAME, &expected, obs.kind) {
        return r;
    }
    match obs.exit_code {
        Some(code) if code == want => PredicateResult::pass(NAME, expected, format!("exit {code}")),
        Some(code) => PredicateResult::fail(NAME, expected, format!("exit {code}")),
        None => PredicateResult::fail(NAME, expected, missing_exit_code(obs.kind)),
    }
}

/// `exit_nonzero: true` passes on any non-zero exit. `false` (which chain
/// validation rejects as checking nothing) is read as its plain meaning,
/// "exit code is 0", so it never passes for free.
fn check_exit_nonzero(flag: bool, obs: &Observation) -> PredicateResult {
    const NAME: &str = "exit_nonzero";
    let expected = if flag {
        "exit_nonzero".to_owned()
    } else {
        "exit_nonzero false (exit 0)".to_owned()
    };
    if let Some(r) = not_applicable(NAME, &expected, obs.kind) {
        return r;
    }
    match obs.exit_code {
        Some(code) if (code != 0) == flag => {
            PredicateResult::pass(NAME, expected, format!("exit {code}"))
        }
        Some(code) => PredicateResult::fail(NAME, expected, format!("exit {code}")),
        None => PredicateResult::fail(NAME, expected, missing_exit_code(obs.kind)),
    }
}

// ---------------------------------------------------------------------------
// contains / not_contains

fn check_contains(c: &StrOrList, obs: &Observation, text: &Text<'_>) -> PredicateResult {
    const NAME: &str = "contains";
    let items = c.items();
    let expected = format!("contains {}", join_quoted(&items));
    if let Some(r) = not_applicable(NAME, &expected, obs.kind) {
        return r;
    }
    let missing: Vec<&str> = items
        .iter()
        .copied()
        .filter(|n| !text.contains(n))
        .collect();
    if missing.is_empty() {
        PredicateResult::pass(NAME, expected, format!("found {}", join_quoted(&items)))
    } else if text.clean.trim().is_empty() {
        PredicateResult::fail(NAME, expected, "output is empty")
    } else {
        PredicateResult::fail(
            NAME,
            expected,
            format!("output lacks {}", join_quoted(&missing)),
        )
    }
}

fn check_not_contains(c: &StrOrList, obs: &Observation, text: &Text<'_>) -> PredicateResult {
    const NAME: &str = "not_contains";
    let items = c.items();
    let expected = format!("not_contains {}", join_quoted(&items));
    if let Some(r) = not_applicable(NAME, &expected, obs.kind) {
        return r;
    }
    let found: Vec<String> = items
        .iter()
        .filter_map(|n| {
            text.locate(n).map(|(line, content)| {
                format!("{} (line {line}: {})", quote(n), truncate(content, 100))
            })
        })
        .collect();
    if found.is_empty() {
        PredicateResult::pass(
            NAME,
            expected,
            format!("output lacks {}", join_quoted(&items)),
        )
    } else {
        PredicateResult::fail(
            NAME,
            expected,
            format!("output contains {}", join_and(&found)),
        )
    }
}

fn regex_error(e: &regex::Error) -> String {
    match e {
        // Syntax errors render as several lines with a caret diagram; the
        // last line carries the reason ("error: unclosed group").
        regex::Error::Syntax(s) => s
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| l.trim_start_matches("error:").trim().to_owned())
            .unwrap_or_else(|| s.clone()),
        regex::Error::CompiledTooBig(limit) => {
            format!("pattern is too large (compiled size limit is {limit} bytes)")
        }
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// tests

fn describe_tests(t: &TestsExpect) -> String {
    let mut parts = Vec::new();
    if !t.pass.is_empty() {
        parts.push(format!("pass [{}]", t.pass.join(", ")));
    }
    if !t.fail.is_empty() {
        parts.push(format!("fail [{}]", t.fail.join(", ")));
    }
    if parts.is_empty() {
        "tests all pass".to_owned()
    } else {
        format!("tests {}", parts.join(", "))
    }
}

/// "3 passed, 1 failed, 1 skipped" (zero counts other than passed omitted).
fn counts_text(passed: usize, failed: usize, skipped: usize) -> String {
    let mut parts = vec![format!("{passed} passed")];
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    if skipped > 0 {
        parts.push(format!("{skipped} skipped"));
    }
    parts.join(", ")
}

/// "pytest: 3 passed, 1 failed", from names or else from the runner's totals.
fn summarize(run: &TestRun) -> String {
    let counts = match (run.is_empty(), run.totals) {
        (true, Some(t)) => counts_text(t.passed as usize, t.failed as usize, t.skipped as usize),
        _ => counts_text(run.passed.len(), run.failed.len(), run.skipped.len()),
    };
    match run.runner {
        Some(r) => format!("{}: {counts}", r.as_str()),
        None => counts,
    }
}

/// Why listed names may be missing, for runners that hide passing names.
fn missing_names_hint(run: &TestRun) -> Option<String> {
    let Some(runner) = run.runner else {
        return Some(
            "no test results recognized in output (supported: pytest, unittest, Jest, Vitest, go test, JUnit XML)"
                .to_owned(),
        );
    };
    if !run.passed.is_empty() {
        return None;
    }
    let flag = match runner {
        Runner::Pytest => "-v or -rA",
        Runner::Unittest => "-v",
        Runner::Jest => "--verbose",
        Runner::Vitest => "--reporter=verbose",
        Runner::GoTest => "-v",
        Runner::JUnit => return None,
    };
    let name = runner.as_str();
    let reported = match run.totals {
        Some(t) => format!(
            "{name} reported {}; ",
            counts_text(t.passed as usize, t.failed as usize, t.skipped as usize)
        ),
        None => String::new(),
    };
    Some(format!(
        "{reported}{name} prints passing test names only with {flag}"
    ))
}

/// " (as tests/a.py::test_x[2])" when the matched id is not the listed name.
fn as_id(name: &str, id: &str) -> String {
    if name.trim() == id {
        String::new()
    } else {
        format!(" (as {id})")
    }
}

fn check_tests(t: &TestsExpect, obs: &Observation) -> PredicateResult {
    const NAME: &str = "tests";
    let expected = describe_tests(t);
    if let Some(r) = not_applicable(NAME, &expected, obs.kind) {
        return r;
    }
    let (xml, mut warnings) = read_junit_reports(obs);
    let run = parse_test_results(&obs.output, &xml);
    warnings.extend(run.warnings.iter().cloned());

    let mut problems: Vec<String> = Vec::new();
    let mut missing = false;
    if t.pass.is_empty() && t.fail.is_empty() {
        // `{"tests": {}}`: every recognized test passed, and there was at least one.
        if run.is_empty() {
            missing = true;
            problems.push("no individual test results found".to_owned());
        } else if !run.failed.is_empty() {
            let shown: Vec<&str> = run
                .failed
                .iter()
                .take(MAX_LISTED_PROBLEMS)
                .map(String::as_str)
                .collect();
            let more = run.failed.len().saturating_sub(shown.len());
            let tail = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            problems.push(format!("failed: {}{tail}", shown.join(", ")));
        }
    }
    for name in &t.pass {
        let hits: Vec<(&str, TestStatus)> = run
            .all()
            .filter(|(id, _)| test_name_matches(name, id))
            .collect();
        if hits.is_empty() {
            missing = true;
            problems.push(format!("{name} not found in output"));
        } else if let Some((id, _)) = hits.iter().find(|(_, s)| *s == TestStatus::Failed) {
            problems.push(format!("{name} failed{}", as_id(name, id)));
        } else if hits.iter().all(|(_, s)| *s == TestStatus::Skipped) {
            problems.push(format!("{name} was skipped"));
        }
    }
    for name in &t.fail {
        let hits: Vec<(&str, TestStatus)> = run
            .all()
            .filter(|(id, _)| test_name_matches(name, id))
            .collect();
        if hits.is_empty() {
            missing = true;
            problems.push(format!("{name} not found in output"));
        } else if hits.iter().any(|(_, s)| *s == TestStatus::Failed) {
            // At least one matching test (e.g. one parametrized case) failed.
        } else if let Some((id, _)) = hits.iter().find(|(_, s)| *s == TestStatus::Passed) {
            problems.push(format!(
                "{name} passed{} but was expected to fail",
                as_id(name, id)
            ));
        } else {
            problems.push(format!("{name} was skipped"));
        }
    }

    if problems.is_empty() {
        return PredicateResult::pass(NAME, expected, format!("as listed ({})", summarize(&run)));
    }
    let extra = problems.len().saturating_sub(MAX_LISTED_PROBLEMS);
    problems.truncate(MAX_LISTED_PROBLEMS);
    if extra > 0 {
        problems.push(format!("and {extra} more"));
    }
    problems.extend(missing.then(|| missing_names_hint(&run)).flatten());
    problems.extend(warnings);
    PredicateResult::fail(NAME, expected, problems.join("; "))
}

fn resolve(workspace: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        workspace.join(p)
    }
}

/// Reads the JUnit reports named in the observation. A directory stands for
/// every `*.xml` file directly inside it.
fn read_junit_reports(obs: &Observation) -> (Vec<String>, Vec<String>) {
    let mut xml = Vec::new();
    let mut warnings = Vec::new();
    for p in &obs.junit_reports {
        let full = resolve(&obs.workspace, p);
        let files: Vec<PathBuf> = if full.is_dir() {
            match std::fs::read_dir(&full) {
                Ok(entries) => {
                    let mut v: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|f| f.extension().is_some_and(|x| x.eq_ignore_ascii_case("xml")))
                        .collect();
                    v.sort();
                    v
                }
                Err(e) => {
                    warnings.push(format!(
                        "could not read JUnit report folder {}: {e}",
                        p.display()
                    ));
                    continue;
                }
            }
        } else {
            vec![full]
        };
        for f in files {
            match std::fs::read_to_string(&f) {
                Ok(s) => xml.push(s),
                Err(e) => {
                    warnings.push(format!("could not read JUnit report {}: {e}", f.display()))
                }
            }
        }
    }
    (xml, warnings)
}

// ---------------------------------------------------------------------------
// applied / file_exists / max_lines_changed

fn check_applied(want: u32, obs: &Observation) -> PredicateResult {
    const NAME: &str = "applied";
    let expected = format!("applied {want}");
    if let Some(r) = not_applicable(NAME, &expected, obs.kind) {
        return r;
    }
    match obs.applied {
        Some(n) if n == want => PredicateResult::pass(NAME, expected, format!("applied {n}")),
        Some(0) => PredicateResult::fail(NAME, expected, "applied 0 (find text not found)"),
        Some(n) => PredicateResult::fail(
            NAME,
            expected,
            format!("applied {n} (find text matched {n} times)"),
        ),
        None => PredicateResult::fail(NAME, expected, "the edit reported no match count"),
    }
}

fn exists(p: &Path) -> bool {
    // A dangling symlink still counts as existing.
    p.exists() || p.symlink_metadata().is_ok()
}

fn check_file_exists(f: &FileExists, obs: &Observation) -> PredicateResult {
    const NAME: &str = "file_exists";
    let (want, shown, full) = match f {
        FileExists::Path(p) => (true, p.clone(), resolve(&obs.workspace, Path::new(p))),
        FileExists::Flag(want) => {
            let Some(p) = &obs.path else {
                let expected = format!("file_exists {want}");
                let got = format!(
                    "{} step has no path of its own; name the file instead, e.g. {{\"file_exists\": \"build/app.js\"}}",
                    with_article(obs.kind)
                );
                return PredicateResult::fail(NAME, expected, got);
            };
            let shown = p
                .strip_prefix(&obs.workspace)
                .unwrap_or(p)
                .display()
                .to_string();
            (*want, shown, resolve(&obs.workspace, p))
        }
    };
    let expected = if want {
        format!("file_exists {}", quote(&shown))
    } else {
        format!("file_exists false ({})", quote(&shown))
    };
    let present = exists(&full);
    let got = if present {
        format!("{} exists", quote(&shown))
    } else {
        format!("{} does not exist", quote(&shown))
    };
    if present == want {
        PredicateResult::pass(NAME, expected, got)
    } else {
        PredicateResult::fail(NAME, expected, got)
    }
}

fn check_max_lines(max: u32, obs: &Observation) -> PredicateResult {
    const NAME: &str = "max_lines_changed";
    let expected = format!("max_lines_changed {max}");
    if let Some(r) = not_applicable(NAME, &expected, obs.kind) {
        return r;
    }
    let lines = |n: u32| {
        if n == 1 {
            "1 line changed".to_owned()
        } else {
            format!("{n} lines changed")
        }
    };
    match obs.lines_changed {
        Some(n) if n <= max => PredicateResult::pass(NAME, expected, lines(n)),
        Some(n) => PredicateResult::fail(NAME, expected, lines(n)),
        None => PredicateResult::fail(NAME, expected, "no diff was recorded for this step"),
    }
}

#[cfg(test)]
mod tests;
