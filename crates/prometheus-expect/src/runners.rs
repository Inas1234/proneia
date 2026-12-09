//! Test-runner output parsers for the `tests` predicate: pytest, Python
//! unittest, Jest, Vitest, `go test` (`-v` and `-json`) and JUnit XML.
//!
//! Every parser is line based and runs over the whole output, so a command
//! that runs several runners (`make test`) still yields all of their results.

use std::collections::HashMap;
use std::sync::LazyLock;

use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::text::clean;

/// The runner whose output produced (most of) the results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runner {
    Pytest,
    Unittest,
    Jest,
    Vitest,
    #[serde(rename = "go")]
    GoTest,
    #[serde(rename = "junit")]
    JUnit,
}

impl Runner {
    pub fn as_str(self) -> &'static str {
        match self {
            Runner::Pytest => "pytest",
            Runner::Unittest => "unittest",
            Runner::Jest => "jest",
            Runner::Vitest => "vitest",
            Runner::GoTest => "go test",
            Runner::JUnit => "junit",
        }
    }
}

/// Totals printed by the runner's own summary line(s), when present.
/// Useful when names are missing (e.g. `pytest -q` prints only failures).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCounts {
    pub passed: u32,
    pub failed: u32,
    pub skipped: u32,
}

/// Parsed results of one test run. Each test id appears in exactly one list;
/// a test reported both passing and failing counts as failed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRun {
    /// `None` when nothing runner-like was recognized.
    pub runner: Option<Runner>,
    pub passed: Vec<String>,
    pub failed: Vec<String>,
    pub skipped: Vec<String>,
    /// Sum of the runners' summary lines, if any were printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totals: Option<TestCounts>,
    /// Problems met while parsing (e.g. malformed JUnit XML).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl TestRun {
    /// True when no individual test result was recognized.
    pub fn is_empty(&self) -> bool {
        self.passed.is_empty() && self.failed.is_empty() && self.skipped.is_empty()
    }

    /// All ids with their status, in the order: failed, passed, skipped.
    pub fn all(&self) -> impl Iterator<Item = (&str, TestStatus)> {
        let f = self.failed.iter().map(|s| (s.as_str(), TestStatus::Failed));
        let p = self.passed.iter().map(|s| (s.as_str(), TestStatus::Passed));
        let s = self
            .skipped
            .iter()
            .map(|s| (s.as_str(), TestStatus::Skipped));
        f.chain(p).chain(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TestStatus {
    Skipped,
    Passed,
    Failed,
}

/// Parses test results from a step's full output plus the contents of any
/// JUnit XML reports it produced.
pub fn parse_test_results(output: &str, junit_xml: &[String]) -> TestRun {
    let text = clean(output);
    let mut c = Collector::default();
    parse_pytest(&text, &mut c);
    parse_unittest(&text, &mut c);
    parse_js(&text, &mut c);
    parse_go(&text, &mut c);
    for (i, xml) in junit_xml.iter().enumerate() {
        if let Err(e) = parse_junit(xml, &mut c) {
            c.warnings
                .push(format!("JUnit report {} is not valid XML: {e}", i + 1));
        }
    }
    c.finish()
}

// ---------------------------------------------------------------------------
// Name matching

/// Forgiving match between a test name the model listed and a parsed test id.
///
/// Matches when the two are equal, or when one ends with the other at a
/// segment boundary (`::`, `.`, `/`, ` > `), so `test_login` matches
/// `tests/test_auth.py::test_login` and `Auth > logs in` matches
/// `src/auth.test.ts > Auth > logs in`. Unless the listed name has its own
/// `[params]`, they are stripped from the id first, so `test_add` matches
/// `test_add[1-2]`. A pytest node id (`tests/a.py::T::t`) also matches its
/// dotted JUnit form (`tests.a.T.t`).
pub fn test_name_matches(listed: &str, id: &str) -> bool {
    let listed = normalize(listed);
    let id = normalize(id);
    if listed.is_empty() || id.is_empty() {
        return false;
    }
    let id = if has_params(&listed) {
        id
    } else {
        strip_params(&id).to_owned()
    };
    if loose_eq(&listed, &id) {
        return true;
    }
    if listed.contains("::") {
        let dotted = listed
            .replace(".py::", ".")
            .replace("::", ".")
            .replace('/', ".");
        if loose_eq(&dotted, &id) {
            return true;
        }
    }
    false
}

fn loose_eq(a: &str, b: &str) -> bool {
    a == b || ends_at_boundary(a, b) || ends_at_boundary(b, a)
}

fn normalize(s: &str) -> String {
    s.trim().replace('\\', "/").replace(" › ", " > ")
}

fn has_params(s: &str) -> bool {
    s.ends_with(']') && s.contains('[')
}

fn strip_params(s: &str) -> &str {
    match s.find('[') {
        Some(i) if i > 0 && s.ends_with(']') => s[..i].trim_end(),
        _ => s,
    }
}

/// `hay` ends with `needle`, and what precedes it ends with a separator.
fn ends_at_boundary(hay: &str, needle: &str) -> bool {
    if hay.len() <= needle.len() || !hay.ends_with(needle) {
        return false;
    }
    let prefix = &hay[..hay.len() - needle.len()];
    ["::", ".", "/", " > "]
        .iter()
        .any(|sep| prefix.ends_with(sep))
}

// ---------------------------------------------------------------------------
// Collector

#[derive(Default)]
struct Collector {
    order: Vec<String>,
    status: HashMap<String, TestStatus>,
    per_runner: Vec<(Runner, usize)>,
    detected: Vec<Runner>,
    totals: Option<TestCounts>,
    warnings: Vec<String>,
}

impl Collector {
    fn record(&mut self, runner: Runner, id: &str, status: TestStatus) {
        let id = id.trim();
        if id.is_empty() {
            return;
        }
        match self.status.get_mut(id) {
            // Failed beats passed beats skipped: never hide a failure.
            Some(old) => *old = (*old).max(status),
            None => {
                self.order.push(id.to_owned());
                self.status.insert(id.to_owned(), status);
            }
        }
        match self.per_runner.iter_mut().find(|(r, _)| *r == runner) {
            Some((_, n)) => *n += 1,
            None => self.per_runner.push((runner, 1)),
        }
    }

    fn detect(&mut self, runner: Runner) {
        if !self.detected.contains(&runner) {
            self.detected.push(runner);
        }
    }

    fn add_totals(&mut self, runner: Runner, counts: TestCounts) {
        self.detect(runner);
        let t = self.totals.get_or_insert_with(TestCounts::default);
        t.passed += counts.passed;
        t.failed += counts.failed;
        t.skipped += counts.skipped;
    }

    fn finish(self) -> TestRun {
        // The runner with the most results wins; ties go to the first seen.
        let mut runner = None;
        let mut best = 0;
        for (r, n) in &self.per_runner {
            if *n > best {
                best = *n;
                runner = Some(*r);
            }
        }
        let runner = runner.or_else(|| self.detected.first().copied());
        let mut run = TestRun {
            runner,
            totals: self.totals,
            warnings: self.warnings,
            ..TestRun::default()
        };
        for id in self.order {
            match self.status[&id] {
                TestStatus::Passed => run.passed.push(id),
                TestStatus::Failed => run.failed.push(id),
                TestStatus::Skipped => run.skipped.push(id),
            }
        }
        run
    }
}

fn re(pattern: &str) -> Regex {
    // Static patterns, all exercised by the unit tests below.
    Regex::new(pattern).expect("built-in test parser regex is valid")
}

fn count_words(s: &str) -> TestCounts {
    static COUNT: LazyLock<Regex> = LazyLock::new(|| {
        re(r"(\d+) (passed|failed|errors?|skipped|xfailed|xpassed|todo|pending)\b")
    });
    let mut t = TestCounts::default();
    for cap in COUNT.captures_iter(s) {
        let n: u32 = cap[1].parse().unwrap_or(0);
        match &cap[2] {
            "passed" | "xpassed" => t.passed += n,
            "failed" | "error" | "errors" => t.failed += n,
            _ => t.skipped += n,
        }
    }
    t
}

// ---------------------------------------------------------------------------
// pytest

fn pytest_status(word: &str) -> Option<TestStatus> {
    Some(match word {
        "PASSED" | "XPASS" => TestStatus::Passed,
        "FAILED" | "ERROR" => TestStatus::Failed,
        "SKIPPED" | "XFAIL" => TestStatus::Skipped,
        _ => return None,
    })
}

fn parse_pytest(text: &str, c: &mut Collector) {
    // `tests/a.py::test_x PASSED  [ 50%]` (-v)
    static VERBOSE: LazyLock<Regex> =
        LazyLock::new(|| re(r"^(\S+?::\S.*?)\s+(PASSED|FAILED|ERROR|SKIPPED|XFAIL|XPASS)(?:\s|$)"));
    // `[gw0] [ 50%] PASSED tests/a.py::test_x` (pytest-xdist -v)
    static XDIST: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r"^\[gw\d+\]\s+\[\s*\d+%\]\s+(PASSED|FAILED|ERROR|SKIPPED|XFAIL|XPASS)\s+(\S+?::.+?)\s*$",
        )
    });
    // `FAILED tests/a.py::test_y - assert 1 == 2` (short summary / -rA)
    static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
        re(r"^(PASSED|FAILED|ERROR|SKIPPED|XFAIL|XPASS)\s+(\S+?::.+?)(?:\s+-\s.*)?$")
    });
    // `________ TestX.test_y[1] ________` (FAILURES / ERRORS sections)
    static BANNER: LazyLock<Regex> = LazyLock::new(|| re(r"^_{3,} (.+?) _{3,}$"));
    // `==== 1 failed, 2 passed, 1 warning in 0.12s ====` or `-q` form
    static TOTALS: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r"^=*\s*((?:\d+ (?:passed|failed|errors?|skipped|xfailed|xpassed|deselected|warnings?|rerun)(?:, )?)+)\s+in\s+[\d.]+s\b",
        )
    });
    static NO_TESTS: LazyLock<Regex> = LazyLock::new(|| re(r"^=*\s*no tests ran in [\d.]+s"));
    static SESSION: LazyLock<Regex> = LazyLock::new(|| re(r"^=+ test session starts =+$"));

    for line in text.lines() {
        let line = line.trim_end();
        if let Some(cap) = VERBOSE.captures(line) {
            if let Some(st) = pytest_status(&cap[2]) {
                c.record(Runner::Pytest, &cap[1], st);
            }
        } else if let Some(cap) = XDIST.captures(line) {
            if let Some(st) = pytest_status(&cap[1]) {
                c.record(Runner::Pytest, &cap[2], st);
            }
        } else if let Some(cap) = SUMMARY.captures(line) {
            if let Some(st) = pytest_status(&cap[1]) {
                c.record(Runner::Pytest, &cap[2], st);
            }
        } else if let Some(cap) = BANNER.captures(line) {
            let name = &cap[1];
            if name.starts_with("ERROR collecting")
                || name.contains(' ') && !name.starts_with("ERROR at ")
            {
                continue;
            }
            let name = name
                .strip_prefix("ERROR at setup of ")
                .or_else(|| name.strip_prefix("ERROR at teardown of "))
                .unwrap_or(name);
            c.record(Runner::Pytest, name, TestStatus::Failed);
        } else if let Some(cap) = TOTALS.captures(line) {
            c.add_totals(Runner::Pytest, count_words(&cap[1]));
        } else if NO_TESTS.is_match(line) {
            c.add_totals(Runner::Pytest, TestCounts::default());
        } else if SESSION.is_match(line) {
            c.detect(Runner::Pytest);
        }
    }
}

// ---------------------------------------------------------------------------
// Python unittest (`python -m unittest -v`)

fn parse_unittest(text: &str, c: &mut Collector) {
    // `test_add (tests.test_math.TestMath) ... ok`
    // `test_add (tests.test_math.TestMath.test_add) ... ok` (3.11+)
    static LINE: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r"^(\w+) \(([\w.]+)\)(?:\s+\S.*?)?\s+\.\.\.\s+(ok|FAIL|ERROR|skipped|expected failure|unexpected success)\b",
        )
    });
    static HEADER: LazyLock<Regex> = LazyLock::new(|| re(r"^(FAIL|ERROR): (\w+) \(([\w.]+)\)"));
    static RAN: LazyLock<Regex> = LazyLock::new(|| re(r"^Ran (\d+) tests? in [\d.]+s$"));
    static RESULT: LazyLock<Regex> = LazyLock::new(|| re(r"^(OK|FAILED)(?: \((.*)\))?$"));
    static KV: LazyLock<Regex> = LazyLock::new(|| re(r"(\w+(?: \w+)?)=(\d+)"));

    let id = |name: &str, paren: &str| {
        if paren.ends_with(&format!(".{name}")) {
            paren.to_owned()
        } else {
            format!("{paren}.{name}")
        }
    };
    let mut ran: Option<u32> = None;
    for line in text.lines() {
        let line = line.trim_end();
        if let Some(cap) = LINE.captures(line) {
            let st = match &cap[3] {
                "ok" | "unexpected success" => TestStatus::Passed,
                "FAIL" | "ERROR" => TestStatus::Failed,
                _ => TestStatus::Skipped,
            };
            c.record(Runner::Unittest, &id(&cap[1], &cap[2]), st);
        } else if let Some(cap) = HEADER.captures(line) {
            c.record(Runner::Unittest, &id(&cap[2], &cap[3]), TestStatus::Failed);
        } else if let Some(cap) = RAN.captures(line) {
            ran = cap[1].parse().ok();
        } else if let (Some(total), Some(cap)) = (ran, RESULT.captures(line)) {
            let mut failed = 0;
            let mut skipped = 0;
            if let Some(kv) = cap.get(2) {
                for m in KV.captures_iter(kv.as_str()) {
                    let n: u32 = m[2].parse().unwrap_or(0);
                    match &m[1] {
                        "failures" | "errors" | "unexpected successes" => failed += n,
                        "skipped" | "expected failures" => skipped += n,
                        _ => {}
                    }
                }
            }
            let passed = total.saturating_sub(failed + skipped);
            c.add_totals(
                Runner::Unittest,
                TestCounts {
                    passed,
                    failed,
                    skipped,
                },
            );
            ran = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Jest / Vitest

const PASS_MARKS: [char; 3] = ['✓', '✔', '√'];
const FAIL_MARKS: [char; 5] = ['✕', '✖', '×', '✗', '✘'];
const SKIP_MARKS: [char; 3] = ['○', '↓', '✎'];

fn parse_js(text: &str, c: &mut Collector) {
    // ` PASS  src/a.test.js (5.2 s)` / ` FAIL  src/a.test.ts > Auth > rejects`
    static HEADER: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*(PASS|FAIL)\s+(\S.*?)\s*$"));
    static PAREN_TIME: LazyLock<Regex> =
        LazyLock::new(|| re(r"\s*\(\s*\d+(?:\.\d+)?\s*(?:ms|s|m)\s*\)$"));
    static BARE_TIME: LazyLock<Regex> = LazyLock::new(|| re(r"\s+(?:\d+ms|\d+\.\d+s)$"));
    // `src/a.test.ts (3 tests | 1 failed)` or `Auth (2)` (vitest suites/files)
    static SUITE_COUNT: LazyLock<Regex> =
        LazyLock::new(|| re(r"^(.*?)\s+\(\d+(?: tests?)?(?: \|[^)]*)?\)$"));
    static TOTALS: LazyLock<Regex> =
        LazyLock::new(|| re(r"^\s*Tests(:?)\s+(.*\d+ (?:passed|failed|skipped|todo|total).*)$"));

    let vitest = text.contains("vitest")
        || text
            .lines()
            .any(|l| l.trim_start().starts_with("Test Files "));
    let runner = if vitest { Runner::Vitest } else { Runner::Jest };
    let strip_time = |s: &str| -> String {
        let s = BARE_TIME.replace(s, "");
        PAREN_TIME.replace(&s, "").trim().to_owned()
    };

    // (indent, name) of the enclosing describe blocks / suites.
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        let line = line.trim_end();
        let body = line.trim_start();
        let indent = line.len() - body.len();
        if body.is_empty() {
            stack.clear();
            in_block = false;
            continue;
        }
        if let Some(cap) = HEADER.captures(line) {
            let rest = &cap[2];
            if &cap[1] == "FAIL" && rest.contains(" > ") {
                // Vitest failure detail header names a single test.
                c.record(runner, &strip_time(rest), TestStatus::Failed);
            } else if looks_like_file(rest) {
                c.detect(runner);
                stack.clear();
                in_block = true;
            }
            continue;
        }
        if let Some(cap) = TOTALS.captures(line) {
            let r = if cap[1].is_empty() {
                Runner::Vitest
            } else {
                Runner::Jest
            };
            c.add_totals(r, count_words(&cap[2]));
            in_block = false;
            continue;
        }
        let Some(first) = body.chars().next() else {
            continue;
        };
        if first == '❯' {
            // Vitest marks a file with failures with `❯ file (N tests | M failed)`.
            let rest = strip_time(body[first.len_utf8()..].trim());
            if let Some(cap) = SUITE_COUNT.captures(&rest) {
                while stack.last().is_some_and(|(i, _)| *i >= indent) {
                    stack.pop();
                }
                stack.push((indent, cap[1].to_owned()));
            }
            continue;
        }
        let status = if PASS_MARKS.contains(&first) {
            Some(TestStatus::Passed)
        } else if FAIL_MARKS.contains(&first) {
            Some(TestStatus::Failed)
        } else if SKIP_MARKS.contains(&first) {
            Some(TestStatus::Skipped)
        } else {
            None
        };
        if let Some(status) = status {
            let rest = body[first.len_utf8()..].trim();
            if rest.is_empty() {
                continue;
            }
            let mut name = strip_time(rest);
            if status == TestStatus::Skipped {
                for p in ["skipped ", "todo "] {
                    if let Some(n) = name.strip_prefix(p) {
                        name = n.to_owned();
                    }
                }
                if let Some(n) = name.strip_suffix("[skipped]") {
                    name = n.trim_end().to_owned();
                }
            }
            while stack.last().is_some_and(|(i, _)| *i >= indent) {
                stack.pop();
            }
            if let Some(cap) = SUITE_COUNT.captures(&name) {
                // A suite or file line with a count: it encloses tests.
                stack.push((indent, cap[1].to_owned()));
                c.detect(runner);
                continue;
            }
            let id = join_stack(&stack, &name);
            c.record(runner, &id, status);
            continue;
        }
        if let Some(name) = body.strip_prefix("● ") {
            let name = name.trim();
            if !(name.starts_with("Test suite failed to run") || name.starts_with("Console")) {
                c.record(runner, &name.replace(" › ", " > "), TestStatus::Failed);
            }
            continue;
        }
        if in_block && indent >= 2 {
            // An unmarked line inside a file block is a describe() title.
            while stack.last().is_some_and(|(i, _)| *i >= indent) {
                stack.pop();
            }
            stack.push((indent, body.to_owned()));
        }
    }
}

fn looks_like_file(s: &str) -> bool {
    let s = s.split_whitespace().next().unwrap_or("");
    [
        ".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs", ".mts", ".cts", ".vue", ".svelte",
    ]
    .iter()
    .any(|ext| s.ends_with(ext))
}

fn join_stack(stack: &[(usize, String)], name: &str) -> String {
    let mut parts: Vec<&str> = stack.iter().map(|(_, n)| n.as_str()).collect();
    parts.push(name);
    parts.join(" > ")
}

// ---------------------------------------------------------------------------
// go test

fn parse_go(text: &str, c: &mut Collector) {
    static RESULT: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*--- (PASS|FAIL|SKIP): (\S+)"));
    static PKG: LazyLock<Regex> =
        LazyLock::new(|| re(r"^(?:ok|FAIL|\?)\s+\S+\s+(?:[\d.]+s|\(cached\)|\[no test files\])"));

    for line in text.lines() {
        let line = line.trim_end();
        if let Some(cap) = RESULT.captures(line) {
            let st = match &cap[1] {
                "PASS" => TestStatus::Passed,
                "FAIL" => TestStatus::Failed,
                _ => TestStatus::Skipped,
            };
            c.record(Runner::GoTest, &cap[2], st);
        } else if PKG.is_match(line) {
            c.detect(Runner::GoTest);
        } else if line.starts_with('{') && line.contains("\"Action\"") {
            parse_go_json_line(line, c);
        }
    }
}

fn parse_go_json_line(line: &str, c: &mut Collector) {
    #[derive(Deserialize)]
    struct GoEvent {
        #[serde(rename = "Action")]
        action: String,
        #[serde(rename = "Test")]
        test: Option<String>,
    }
    let Ok(ev) = serde_json::from_str::<GoEvent>(line) else {
        return;
    };
    c.detect(Runner::GoTest);
    let Some(test) = ev.test else { return };
    let st = match ev.action.as_str() {
        "pass" => TestStatus::Passed,
        "fail" => TestStatus::Failed,
        "skip" => TestStatus::Skipped,
        _ => return,
    };
    c.record(Runner::GoTest, &test, st);
}

// ---------------------------------------------------------------------------
// JUnit XML

fn attr(e: &BytesStart<'_>, key: &[u8]) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == key)
        .and_then(|a| a.unescape_value().ok().map(|v| v.trim().to_owned()))
}

fn junit_id(e: &BytesStart<'_>) -> String {
    let name = attr(e, b"name").unwrap_or_default();
    match attr(e, b"classname") {
        // jest-junit repeats the suite in both; keep the readable one.
        Some(class) if !class.is_empty() && !name.contains(&class) => format!("{class}.{name}"),
        _ => name,
    }
}

fn parse_junit(xml: &str, c: &mut Collector) -> Result<(), String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut found_any = false;
    // (id, status) of the <testcase> being read.
    let mut current: Option<(String, TestStatus)> = None;
    let mut results: Vec<(String, TestStatus)> = Vec::new();
    loop {
        let ev = reader.read_event().map_err(|e| e.to_string())?;
        match ev {
            Event::Start(e) => match e.local_name().as_ref() {
                b"testcase" => current = Some((junit_id(&e), TestStatus::Passed)),
                b"testsuite" | b"testsuites" => found_any = true,
                tag => mark_junit_child(tag, &mut current),
            },
            Event::Empty(e) => match e.local_name().as_ref() {
                b"testcase" => results.push((junit_id(&e), TestStatus::Passed)),
                b"testsuite" | b"testsuites" => found_any = true,
                tag => mark_junit_child(tag, &mut current),
            },
            Event::End(e) if e.local_name().as_ref() == b"testcase" => {
                results.extend(current.take())
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !found_any && results.is_empty() {
        return Err("no <testsuite> or <testcase> elements".into());
    }
    c.detect(Runner::JUnit);
    for (id, st) in results {
        c.record(Runner::JUnit, &id, st);
    }
    Ok(())
}

fn mark_junit_child(tag: &[u8], current: &mut Option<(String, TestStatus)>) {
    if let Some((_, st)) = current {
        match tag {
            b"failure" | b"error" => *st = TestStatus::Failed,
            b"skipped" if *st != TestStatus::Failed => *st = TestStatus::Skipped,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(output: &str) -> TestRun {
        parse_test_results(output, &[])
    }

    // --- pytest -------------------------------------------------------------

    const PYTEST_V: &str = "\
============================= test session starts ==============================
platform linux -- Python 3.12.1, pytest-8.0.0, pluggy-1.4.0 -- /usr/bin/python3
cachedir: .pytest_cache
rootdir: /home/u/proj
collected 6 items

tests/test_auth.py::test_login PASSED                                    [ 16%]
tests/test_auth.py::test_logout FAILED                                   [ 33%]
tests/test_auth.py::TestSession::test_refresh PASSED                     [ 50%]
tests/test_math.py::test_add[1-2-3] PASSED                               [ 66%]
tests/test_math.py::test_add[2-2-5] FAILED                               [ 83%]
tests/test_math.py::test_slow SKIPPED (needs network)                    [100%]

=================================== FAILURES ===================================
_________________________________ test_logout __________________________________

    def test_logout():
>       assert logout() is True
E       assert False is True

tests/test_auth.py:12: AssertionError
_______________________________ test_add[2-2-5] ________________________________
E       assert 4 == 5
=========================== short test summary info ============================
FAILED tests/test_auth.py::test_logout - assert False is True
FAILED tests/test_math.py::test_add[2-2-5] - assert 4 == 5
=================== 2 failed, 3 passed, 1 skipped in 0.12s ====================
";

    #[test]
    fn pytest_verbose() {
        let r = run(PYTEST_V);
        assert_eq!(r.runner, Some(Runner::Pytest));
        assert_eq!(
            r.passed,
            vec![
                "tests/test_auth.py::test_login",
                "tests/test_auth.py::TestSession::test_refresh",
                "tests/test_math.py::test_add[1-2-3]",
            ]
        );
        assert!(
            r.failed
                .contains(&"tests/test_auth.py::test_logout".to_string())
        );
        assert!(
            r.failed
                .contains(&"tests/test_math.py::test_add[2-2-5]".to_string())
        );
        assert_eq!(r.skipped, vec!["tests/test_math.py::test_slow"]);
        assert_eq!(
            r.totals,
            Some(TestCounts {
                passed: 3,
                failed: 2,
                skipped: 1
            })
        );
    }

    #[test]
    fn pytest_quiet_has_only_failures_and_totals() {
        let out = "\
..F.s                                                                    [100%]
=================================== FAILURES ===================================
________________________________ test_logout ___________________________________
E       assert False is True
=========================== short test summary info ============================
FAILED tests/test_auth.py::test_logout - assert False is True
1 failed, 3 passed, 1 skipped in 0.05s
";
        let r = run(out);
        assert_eq!(r.runner, Some(Runner::Pytest));
        assert!(r.passed.is_empty());
        assert!(
            r.failed
                .contains(&"tests/test_auth.py::test_logout".to_string())
        );
        assert_eq!(
            r.totals,
            Some(TestCounts {
                passed: 3,
                failed: 1,
                skipped: 1
            })
        );
    }

    #[test]
    fn pytest_ra_summary_and_errors() {
        let out = "\
..E
==================================== ERRORS ====================================
_________________________ ERROR at setup of test_db __________________________
E   fixture 'db' not found
=========================== short test summary info ============================
PASSED tests/test_a.py::test_one
PASSED tests/test_a.py::test_two[case with spaces]
ERROR tests/test_a.py::test_db - fixture 'db' not found
XFAIL tests/test_a.py::test_known - bug #12
SKIPPED [1] tests/test_a.py:40: no gpu
2 passed, 1 xfailed, 1 error in 0.30s
";
        let r = run(out);
        assert_eq!(
            r.passed,
            vec![
                "tests/test_a.py::test_one",
                "tests/test_a.py::test_two[case with spaces]"
            ]
        );
        assert!(r.failed.contains(&"test_db".to_string()));
        assert!(r.failed.contains(&"tests/test_a.py::test_db".to_string()));
        assert_eq!(r.skipped, vec!["tests/test_a.py::test_known"]);
        assert_eq!(
            r.totals,
            Some(TestCounts {
                passed: 2,
                failed: 1,
                skipped: 1
            })
        );
    }

    #[test]
    fn pytest_xdist() {
        let out = "\
[gw0] [ 50%] PASSED tests/test_a.py::test_one
[gw1] [100%] FAILED tests/test_a.py::test_two
";
        let r = run(out);
        assert_eq!(r.passed, vec!["tests/test_a.py::test_one"]);
        assert_eq!(r.failed, vec!["tests/test_a.py::test_two"]);
    }

    #[test]
    fn pytest_with_ansi_colors() {
        let out = "\x1b[32mtests/test_a.py::test_one \x1b[32mPASSED\x1b[0m\x1b[32m [100%]\x1b[0m\r\n\x1b[32m==== \x1b[32m\x1b[1m1 passed\x1b[0m\x1b[32m in 0.01s\x1b[0m\x1b[32m ====\x1b[0m\r\n";
        let r = run(out);
        assert_eq!(r.passed, vec!["tests/test_a.py::test_one"]);
        assert_eq!(
            r.totals,
            Some(TestCounts {
                passed: 1,
                failed: 0,
                skipped: 0
            })
        );
    }

    #[test]
    fn pytest_no_tests_ran() {
        let r = run(
            "collected 0 items\n\n============================ no tests ran in 0.01s =============================\n",
        );
        assert_eq!(r.runner, Some(Runner::Pytest));
        assert!(r.is_empty());
    }

    // --- unittest -----------------------------------------------------------

    #[test]
    fn unittest_verbose() {
        let out = "\
test_add (tests.test_math.TestMath) ... ok
test_sub (tests.test_math.TestMath.test_sub) ... FAIL
test_div (tests.test_math.TestMath) ... skipped 'no reason'
test_mul (tests.test_math.TestMath) ... ERROR

======================================================================
FAIL: test_sub (tests.test_math.TestMath.test_sub)
----------------------------------------------------------------------
AssertionError: 1 != 2

----------------------------------------------------------------------
Ran 4 tests in 0.001s

FAILED (failures=1, errors=1, skipped=1)
";
        let r = run(out);
        assert_eq!(r.runner, Some(Runner::Unittest));
        assert_eq!(r.passed, vec!["tests.test_math.TestMath.test_add"]);
        assert_eq!(
            r.failed,
            vec![
                "tests.test_math.TestMath.test_sub",
                "tests.test_math.TestMath.test_mul"
            ]
        );
        assert_eq!(r.skipped, vec!["tests.test_math.TestMath.test_div"]);
        assert_eq!(
            r.totals,
            Some(TestCounts {
                passed: 1,
                failed: 2,
                skipped: 1
            })
        );
    }

    // --- Jest / Vitest ------------------------------------------------------

    const JEST_VERBOSE: &str = "\
 PASS  src/sum.test.js
  sum
    ✓ adds 1 + 2 to equal 3 (2 ms)
    ✓ adds negatives (1 ms)

 FAIL  src/auth.test.js (5.123 s)
  Auth
    login
      ✓ logs in (3 ms)
      ✕ rejects bad password (4 ms)
    ○ skipped pending thing
    ✎ todo write more tests
  ✓ top level test

  ● Auth › login › rejects bad password

    expect(received).toBe(expected) // Object.is equality

    Expected: 401
    Received: 200

      12 |   it('rejects bad password', async () => {

Test Suites: 1 failed, 1 passed, 2 total
Tests:       1 failed, 2 skipped, 4 passed, 7 total
Snapshots:   0 total
Time:        6.2 s
Ran all test suites.
";

    #[test]
    fn jest_verbose_tracks_describe_blocks() {
        let r = run(JEST_VERBOSE);
        assert_eq!(r.runner, Some(Runner::Jest));
        assert_eq!(
            r.passed,
            vec![
                "sum > adds 1 + 2 to equal 3",
                "sum > adds negatives",
                "Auth > login > logs in",
                "top level test"
            ]
        );
        assert_eq!(r.failed, vec!["Auth > login > rejects bad password"]);
        assert_eq!(
            r.skipped,
            vec!["Auth > pending thing", "Auth > write more tests"]
        );
        assert_eq!(
            r.totals,
            Some(TestCounts {
                passed: 4,
                failed: 1,
                skipped: 2
            })
        );
    }

    #[test]
    fn jest_windows_marks() {
        let out = " PASS  src\\a.test.js\n  √ works (1 ms)\n  × breaks (2 ms)\n";
        let r = run(out);
        assert_eq!(r.passed, vec!["works"]);
        assert_eq!(r.failed, vec!["breaks"]);
    }

    #[test]
    fn jest_non_verbose_failure_headers_only() {
        let out = "\
 FAIL  src/auth.test.js
  ● Auth › rejects bad password

    expect(received).toBe(expected)

  ● Test suite failed to run

 PASS  src/sum.test.js

Tests:       1 failed, 9 passed, 10 total
";
        let r = run(out);
        assert_eq!(r.failed, vec!["Auth > rejects bad password"]);
        assert!(r.passed.is_empty());
        assert_eq!(
            r.totals,
            Some(TestCounts {
                passed: 9,
                failed: 1,
                skipped: 0
            })
        );
    }

    #[test]
    fn vitest_default_reporter() {
        let out = "\
 RUN  v1.6.0 /home/u/proj

 ✓ src/utils.test.ts (3 tests) 5ms
 ❯ src/auth.test.ts (2 tests | 1 failed) 8ms
   ✓ Auth > logs in 1ms
   × Auth > rejects bad password 4ms
     → expected 200 to be 401

⎯⎯⎯⎯⎯⎯⎯ Failed Tests 1 ⎯⎯⎯⎯⎯⎯⎯

 FAIL  src/auth.test.ts > Auth > rejects bad password
AssertionError: expected 200 to be 401

 Test Files  1 failed | 1 passed (2)
      Tests  1 failed | 4 passed (5)
";
        let r = run(out);
        assert_eq!(r.runner, Some(Runner::Vitest));
        assert_eq!(r.passed, vec!["src/auth.test.ts > Auth > logs in"]);
        assert_eq!(
            r.failed,
            vec!["src/auth.test.ts > Auth > rejects bad password"]
        );
        assert_eq!(
            r.totals,
            Some(TestCounts {
                passed: 4,
                failed: 1,
                skipped: 0
            })
        );
    }

    #[test]
    fn vitest_verbose_tree() {
        let out = "\
 ✓ src/basic.test.ts (3)
   ✓ suite (2)
     ✓ adds
     ↓ later [skipped]
   ✓ standalone
";
        let r = run(out);
        assert_eq!(
            r.passed,
            vec![
                "src/basic.test.ts > suite > adds",
                "src/basic.test.ts > standalone"
            ]
        );
        assert_eq!(r.skipped, vec!["src/basic.test.ts > suite > later"]);
    }

    // --- go test ------------------------------------------------------------

    const GO_V: &str = "\
=== RUN   TestAdd
--- PASS: TestAdd (0.00s)
=== RUN   TestSub
=== RUN   TestSub/positive
=== RUN   TestSub/negative
    sub_test.go:12: got 1 want 2
--- FAIL: TestSub (0.00s)
    --- PASS: TestSub/positive (0.00s)
    --- FAIL: TestSub/negative (0.00s)
=== RUN   TestNet
    net_test.go:5: no network
--- SKIP: TestNet (0.00s)
FAIL
FAIL\texample.com/calc\t0.004s
ok  \texample.com/calc/util\t(cached)
";

    #[test]
    fn go_verbose_with_subtests() {
        let r = run(GO_V);
        assert_eq!(r.runner, Some(Runner::GoTest));
        assert_eq!(r.passed, vec!["TestAdd", "TestSub/positive"]);
        assert_eq!(r.failed, vec!["TestSub", "TestSub/negative"]);
        assert_eq!(r.skipped, vec!["TestNet"]);
    }

    #[test]
    fn go_non_verbose_is_detected() {
        let r = run("ok  \texample.com/calc\t0.004s\n");
        assert_eq!(r.runner, Some(Runner::GoTest));
        assert!(r.is_empty());
    }

    #[test]
    fn go_json() {
        let out = r#"{"Time":"2026-01-01T00:00:00Z","Action":"run","Package":"m","Test":"TestA"}
{"Time":"2026-01-01T00:00:00Z","Action":"output","Package":"m","Test":"TestA","Output":"--- PASS: TestA (0.00s)\n"}
{"Time":"2026-01-01T00:00:00Z","Action":"pass","Package":"m","Test":"TestA","Elapsed":0}
{"Time":"2026-01-01T00:00:00Z","Action":"fail","Package":"m","Test":"TestB/sub","Elapsed":0}
{"Time":"2026-01-01T00:00:00Z","Action":"fail","Package":"m","Elapsed":0}
"#;
        let r = run(out);
        assert_eq!(r.runner, Some(Runner::GoTest));
        assert_eq!(r.passed, vec!["TestA"]);
        assert_eq!(r.failed, vec!["TestB/sub"]);
    }

    // --- JUnit --------------------------------------------------------------

    const JUNIT_PYTEST: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites><testsuite name="pytest" errors="0" failures="1" skipped="1" tests="4">
  <testcase classname="tests.test_auth" name="test_login" time="0.01"/>
  <testcase classname="tests.test_auth" name="test_logout" time="0.01">
    <failure message="assert False">def test_logout(): &lt;...&gt;</failure>
  </testcase>
  <testcase classname="tests.test_auth.TestSession" name="test_refresh[a&amp;b]" time="0.01"></testcase>
  <testcase classname="tests.test_auth" name="test_slow"><skipped message="slow"/></testcase>
  <testcase classname="tests.test_auth" name="test_err"><error message="boom"/></testcase>
</testsuite></testsuites>"#;

    #[test]
    fn junit_xml() {
        let r = parse_test_results("", &[JUNIT_PYTEST.to_string()]);
        assert_eq!(r.runner, Some(Runner::JUnit));
        assert_eq!(
            r.passed,
            vec![
                "tests.test_auth.test_login",
                "tests.test_auth.TestSession.test_refresh[a&b]"
            ]
        );
        assert_eq!(
            r.failed,
            vec!["tests.test_auth.test_logout", "tests.test_auth.test_err"]
        );
        assert_eq!(r.skipped, vec!["tests.test_auth.test_slow"]);
    }

    #[test]
    fn junit_jest_style_classname() {
        let xml = r#"<testsuites><testsuite name="Auth">
<testcase classname="Auth logs in" name="Auth logs in" time="0.003"/>
</testsuite></testsuites>"#;
        let r = parse_test_results("", &[xml.to_string()]);
        assert_eq!(r.passed, vec!["Auth logs in"]);
    }

    #[test]
    fn junit_invalid_xml_warns() {
        let r = parse_test_results(
            "",
            &["<testsuite><testcase name=\"a\"></testsuite>".to_string()],
        );
        assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
        let r = parse_test_results("", &["not xml at all".to_string()]);
        assert_eq!(r.warnings.len(), 1);
    }

    #[test]
    fn junit_merges_with_output_and_failure_wins() {
        let xml = r#"<testsuite><testcase classname="pkg" name="TestA"><failure/></testcase></testsuite>"#;
        let r = parse_test_results("--- PASS: TestA (0.00s)\n", &[xml.to_string()]);
        assert_eq!(r.passed, vec!["TestA"]);
        assert_eq!(r.failed, vec!["pkg.TestA"]);
        // Same id reported twice with different results: failure wins.
        let r = parse_test_results("--- PASS: TestA (0.00s)\n--- FAIL: TestA (0.00s)\n", &[]);
        assert!(r.passed.is_empty());
        assert_eq!(r.failed, vec!["TestA"]);
    }

    #[test]
    fn unrelated_output_has_no_runner() {
        let r = run("Compiling foo v0.1.0\nFinished dev profile\nhello world\n");
        assert_eq!(r.runner, None);
        assert!(r.is_empty());
        assert_eq!(r.totals, None);
    }

    // --- name matching ------------------------------------------------------

    #[test]
    fn name_matching_rules() {
        let m = test_name_matches;
        // equal
        assert!(m("tests/a.py::test_x", "tests/a.py::test_x"));
        // last segment for each separator
        assert!(m("test_x", "tests/a.py::test_x"));
        assert!(m("test_x", "tests.a.test_x"));
        assert!(m("negative", "TestSub/negative"));
        assert!(m("logs in", "Auth > logs in"));
        assert!(m("logs in", "Auth › logs in"));
        // longer suffixes
        assert!(m(
            "TestSession::test_refresh",
            "tests/a.py::TestSession::test_refresh"
        ));
        assert!(m("Auth > logs in", "src/a.test.ts > Auth > logs in"));
        assert!(m("TestSub/negative", "TestSub/negative"));
        // params
        assert!(m("test_add", "tests/m.py::test_add[1-2-3]"));
        assert!(m("test_add[1-2-3]", "tests/m.py::test_add[1-2-3]"));
        assert!(!m("test_add[1-2-3]", "tests/m.py::test_add[2-2-5]"));
        // listed id is more specific than a short parsed id
        assert!(m("tests/a.py::test_x", "test_x"));
        // pytest node id vs JUnit dotted id
        assert!(m(
            "tests/test_auth.py::TestSession::test_refresh",
            "tests.test_auth.TestSession.test_refresh"
        ));
        // windows separators
        assert!(m("tests\\a.py::test_x", "tests/a.py::test_x"));
        // non-matches
        assert!(!m("test_x", "tests/a.py::test_xy"));
        assert!(!m("test_x", "tests/a.py::my_test_x"));
        assert!(!m("TestSub", "TestSub/negative"));
        assert!(!m("tests/a.py::test_x", "tests/b.py::test_x"));
        assert!(!m("", "x"));
    }
}
