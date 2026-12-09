use std::path::PathBuf;

use prometheus_protocol::{Expect, ExpectationChecker, Observation, PredicateResult, StepKind};

use super::BuiltinChecker;

fn obs(kind: StepKind, output: &str, exit: Option<i32>) -> Observation {
    Observation {
        kind,
        output: output.to_owned(),
        exit_code: exit,
        applied: None,
        lines_changed: None,
        workspace: PathBuf::from("."),
        path: None,
        junit_reports: Vec::new(),
    }
}

fn shell(output: &str, exit: i32) -> Observation {
    obs(StepKind::Shell, output, Some(exit))
}

fn check_with(checker: &BuiltinChecker, expect: &str, o: &Observation) -> Vec<PredicateResult> {
    let e: Expect = serde_json::from_str(expect).expect("test expect parses");
    checker.check_sync(&e, o)
}

fn check(expect: &str, o: &Observation) -> Vec<PredicateResult> {
    check_with(&BuiltinChecker::new(), expect, o)
}

/// The single result of a one-predicate expectation.
fn one(expect: &str, o: &Observation) -> PredicateResult {
    let mut r = check(expect, o);
    assert_eq!(r.len(), 1, "{r:?}");
    r.remove(0)
}

fn assert_pass(r: &PredicateResult) {
    assert!(r.passed, "expected pass: {r:?}");
}

fn assert_fail(r: &PredicateResult, expected: &str, got: &str) {
    assert!(!r.passed, "expected failure: {r:?}");
    assert_eq!(r.expected, expected);
    assert_eq!(r.got, got);
}

// --- the spec's surprise report ------------------------------------------

#[test]
fn spec_surprise_report() {
    let out = "============================= test session starts ==============================\n\
               collected 0 items / 1 error\n\
               E   ImportError: cannot import name 'refresh' from 'src.session'\n";
    let r = check(r#"{"exit": 0, "contains": "passed"}"#, &shell(out, 1));
    assert_eq!(r.len(), 2);
    assert_eq!(r[0].name, "exit");
    assert_fail(&r[0], "exit 0", "exit 1");
    assert_eq!(r[1].name, "contains");
    assert_fail(&r[1], "contains \"passed\"", "output lacks \"passed\"");
}

#[test]
fn results_follow_field_order_and_custom_keys_are_ignored() {
    let mut o = obs(StepKind::Edit, "", None);
    o.applied = Some(1);
    o.lines_changed = Some(3);
    let r = check(
        r#"{"max_lines_changed": 5, "applied": 1, "http_ok": true, "lint": {"rule": "x"}}"#,
        &o,
    );
    let names: Vec<&str> = r.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["applied", "max_lines_changed"]);
    assert!(r.iter().all(|p| p.passed));
    assert!(check(r#"{"http_ok": true}"#, &o).is_empty());
}

#[tokio::test]
async fn async_trait_matches_sync() {
    let checker = BuiltinChecker::new();
    let e: Expect = serde_json::from_str(r#"{"exit": 0, "contains": "ok"}"#).unwrap();
    let o = shell("all ok\n", 0);
    let dynamic: &dyn ExpectationChecker = &checker;
    assert_eq!(dynamic.check(&e, &o).await, checker.check_sync(&e, &o));
}

// --- exit / exit_nonzero ---------------------------------------------------

#[test]
fn exit_pass_and_fail() {
    let r = one(r#"{"exit": 0}"#, &shell("", 0));
    assert_pass(&r);
    assert_eq!((r.expected.as_str(), r.got.as_str()), ("exit 0", "exit 0"));
    assert_fail(&one(r#"{"exit": 0}"#, &shell("", 2)), "exit 0", "exit 2");
    assert_pass(&one(r#"{"exit": 2}"#, &shell("", 2)));
    assert_fail(&one(r#"{"exit": 2}"#, &shell("", 0)), "exit 2", "exit 0");
}

#[test]
fn exit_without_code() {
    let r = one(r#"{"exit": 0}"#, &obs(StepKind::Shell, "", None));
    assert_fail(
        &r,
        "exit 0",
        "no exit code (the process was killed or timed out)",
    );
    let r = one(r#"{"exit": 0}"#, &obs(StepKind::Custom, "", None));
    assert_fail(&r, "exit 0", "a custom step reported no exit code");
}

#[test]
fn exit_on_custom_step_with_code() {
    assert_pass(&one(r#"{"exit": 0}"#, &obs(StepKind::Custom, "", Some(0))));
}

#[test]
fn exit_does_not_apply_to_read() {
    let r = one(r#"{"exit": 0}"#, &obs(StepKind::Read, "file text", None));
    assert_fail(
        &r,
        "exit 0",
        "`exit` applies to shell and custom steps, not to a read step",
    );
    let r = one(r#"{"exit_nonzero": true}"#, &obs(StepKind::Edit, "", None));
    assert_fail(
        &r,
        "exit_nonzero",
        "`exit_nonzero` applies to shell and custom steps, not to an edit step",
    );
}

#[test]
fn exit_nonzero() {
    let r = one(r#"{"exit_nonzero": true}"#, &shell("boom", 1));
    assert_pass(&r);
    assert_eq!(r.got, "exit 1");
    assert_fail(
        &one(r#"{"exit_nonzero": true}"#, &shell("", 0)),
        "exit_nonzero",
        "exit 0",
    );
    // `false` means exit 0 rather than "no check".
    assert_pass(&one(r#"{"exit_nonzero": false}"#, &shell("", 0)));
    assert_fail(
        &one(r#"{"exit_nonzero": false}"#, &shell("", 3)),
        "exit_nonzero false (exit 0)",
        "exit 3",
    );
}

// --- contains / not_contains ---------------------------------------------

#[test]
fn contains_string() {
    let r = one(
        r#"{"contains": "3 passed"}"#,
        &shell("===== 3 passed in 0.1s =====\n", 0),
    );
    assert_pass(&r);
    assert_eq!(r.expected, "contains \"3 passed\"");
    assert_eq!(r.got, "found \"3 passed\"");
    assert_fail(
        &one(
            r#"{"contains": "3 passed"}"#,
            &shell("2 passed, 1 failed\n", 1),
        ),
        "contains \"3 passed\"",
        "output lacks \"3 passed\"",
    );
}

#[test]
fn contains_list_reports_only_missing() {
    let r = one(
        r#"{"contains": ["alpha", "beta", "gamma"]}"#,
        &shell("alpha\ngamma\n", 0),
    );
    assert_fail(
        &r,
        "contains \"alpha\", \"beta\" and \"gamma\"",
        "output lacks \"beta\"",
    );
    let r = one(r#"{"contains": ["alpha", "beta"]}"#, &shell("nothing\n", 0));
    assert_fail(
        &r,
        "contains \"alpha\" and \"beta\"",
        "output lacks \"alpha\" and \"beta\"",
    );
    assert_pass(&one(
        r#"{"contains": ["alpha", "gamma"]}"#,
        &shell("alpha\ngamma\n", 0),
    ));
}

#[test]
fn contains_empty_output() {
    assert_fail(
        &one(r#"{"contains": "x"}"#, &shell("", 0)),
        "contains \"x\"",
        "output is empty",
    );
}

#[test]
fn contains_checks_full_untruncated_output() {
    let mut out = String::from("MARKER at the very top\n");
    for i in 0..20_000 {
        out.push_str(&format!("noise line {i}\n"));
    }
    out.push_str("TAIL marker\n");
    assert_pass(&one(
        r#"{"contains": ["MARKER at the very top", "TAIL marker"]}"#,
        &shell(&out, 0),
    ));
    let r = one(r#"{"not_contains": "MARKER"}"#, &shell(&out, 0));
    assert!(!r.passed);
    assert!(r.got.contains("line 1:"), "{}", r.got);
}

#[test]
fn contains_sees_through_ansi_and_crlf() {
    let out = "\x1b[32m3 \x1b[1mpassed\x1b[0m in 0.1s\r\nline two\r\n";
    assert_pass(&one(r#"{"contains": "3 passed"}"#, &shell(out, 0)));
    assert_pass(&one(r#"{"contains": "0.1s\nline two"}"#, &shell(out, 0)));
    // Raw text still counts too.
    assert_pass(&one(r#"{"contains": "\u001b[32m3"}"#, &shell(out, 0)));
}

#[test]
fn contains_applies_to_read_and_custom_not_edit() {
    assert_pass(&one(
        r#"{"contains": "def main"}"#,
        &obs(StepKind::Read, "def main():\n", None),
    ));
    assert_pass(&one(
        r#"{"contains": "200"}"#,
        &obs(StepKind::Custom, "status 200", None),
    ));
    let r = one(r#"{"contains": "x"}"#, &obs(StepKind::Edit, "", None));
    assert_fail(
        &r,
        "contains \"x\"",
        "`contains` applies to shell, read and custom steps, not to an edit step",
    );
    let r = one(r#"{"not_contains": "x"}"#, &obs(StepKind::Write, "", None));
    assert!(r.got.contains("not to a write step"), "{}", r.got);
}

#[test]
fn not_contains_pass_and_fail_with_line() {
    let r = one(r#"{"not_contains": "FAILED"}"#, &shell("5 passed\n", 0));
    assert_pass(&r);
    assert_eq!(r.expected, "not_contains \"FAILED\"");
    let out = "collected 2 items\n..F\nFAILED tests/test_a.py::test_y - assert 1 == 2\n1 failed, 1 passed\n";
    assert_fail(
        &one(r#"{"not_contains": "FAILED"}"#, &shell(out, 1)),
        "not_contains \"FAILED\"",
        "output contains \"FAILED\" (line 3: FAILED tests/test_a.py::test_y - assert 1 == 2)",
    );
}

#[test]
fn not_contains_list() {
    let out = "Traceback (most recent call last):\n  File \"x.py\"\nKeyError: 'a'\n";
    let r = one(
        r#"{"not_contains": ["Traceback", "Error", "panic"]}"#,
        &shell(out, 1),
    );
    assert_fail(
        &r,
        "not_contains \"Traceback\", \"Error\" and \"panic\"",
        "output contains \"Traceback\" (line 1: Traceback (most recent call last):) and \"Error\" (line 3: KeyError: 'a')",
    );
}

#[test]
fn not_contains_truncates_long_lines() {
    let out = format!("{}FAILED{}\n", "x".repeat(50), "y".repeat(200));
    let r = one(r#"{"not_contains": "FAILED"}"#, &shell(&out, 1));
    assert!(r.got.ends_with("…)"), "{}", r.got);
    assert!(r.got.len() < 200);
}

// --- matches ---------------------------------------------------------------

#[test]
fn matches_pass_and_fail() {
    let out = "running 4 tests\n===== 3 passed, 1 skipped in 0.2s =====\n";
    let r = one(r#"{"matches": "\\d+ passed"}"#, &shell(out, 0));
    assert_pass(&r);
    assert_eq!(r.expected, "matches /\\d+ passed/");
    assert_eq!(r.got, "matched \"3 passed\" at line 2");
    assert_fail(
        &one(r#"{"matches": "\\d+ failed"}"#, &shell(out, 0)),
        "matches /\\d+ failed/",
        "no match in 2 lines of output",
    );
    assert_fail(
        &one(r#"{"matches": "x"}"#, &shell("", 0)),
        "matches /x/",
        "output is empty",
    );
}

#[test]
fn matches_is_multiline() {
    let out = "header\nok\nfooter\n";
    assert_pass(&one(r#"{"matches": "^ok$"}"#, &shell(out, 0)));
    assert!(!one(r#"{"matches": "^ok footer$"}"#, &shell(out, 0)).passed);
}

#[test]
fn matches_ignores_ansi_codes() {
    let out = "\x1b[32m12\x1b[0m passed\n";
    assert_pass(&one(r#"{"matches": "^12 passed$"}"#, &shell(out, 0)));
}

#[test]
fn matches_invalid_regex_fails_clearly() {
    let r = one(r#"{"matches": "(unclosed"}"#, &shell("anything", 0));
    assert_fail(&r, "matches /(unclosed/", "invalid regex: unclosed group");
    let r = one(r#"{"matches": "a{2,1}"}"#, &shell("aa", 0));
    assert!(!r.passed);
    assert!(r.got.starts_with("invalid regex: "), "{}", r.got);
    assert!(!r.got.contains('\n'), "{}", r.got);
}

#[test]
fn matches_size_limit() {
    let checker = BuiltinChecker::new().with_regex_size_limit(1000);
    let r = check_with(&checker, r#"{"matches": "\\w{500}"}"#, &shell("abc", 0));
    assert_eq!(r.len(), 1);
    assert!(!r[0].passed);
    assert_eq!(
        r[0].got,
        "invalid regex: pattern is too large (compiled size limit is 1000 bytes)"
    );
    // The default limit accepts ordinary patterns and refuses huge ones.
    assert_pass(&one(
        r#"{"matches": "\\w{50}"}"#,
        &shell(&"a".repeat(60), 0),
    ));
    let r = one(r#"{"matches": "\\w{1000}"}"#, &shell("abc", 0));
    assert!(
        r.got.starts_with("invalid regex: pattern is too large"),
        "{}",
        r.got
    );
}

#[test]
fn matches_does_not_apply_to_edit() {
    let r = one(r#"{"matches": "x"}"#, &obs(StepKind::Edit, "", None));
    assert!(!r.passed);
    assert!(
        r.got
            .contains("`matches` applies to shell, read and custom steps"),
        "{}",
        r.got
    );
}

#[test]
fn matches_on_large_output_is_fast() {
    let out = "a".repeat(2_000_000);
    let start = std::time::Instant::now();
    let r = one(r#"{"matches": "(a|aa)*b"}"#, &shell(&out, 0));
    assert!(!r.passed);
    assert!(
        start.elapsed().as_secs() < 5,
        "regex took {:?}",
        start.elapsed()
    );
}

// --- applied ---------------------------------------------------------------

fn edit(applied: Option<u32>) -> Observation {
    let mut o = obs(StepKind::Edit, "", None);
    o.applied = applied;
    o
}

#[test]
fn applied() {
    let r = one(r#"{"applied": 1}"#, &edit(Some(1)));
    assert_pass(&r);
    assert_eq!(
        (r.expected.as_str(), r.got.as_str()),
        ("applied 1", "applied 1")
    );
    assert_fail(
        &one(r#"{"applied": 1}"#, &edit(Some(0))),
        "applied 1",
        "applied 0 (find text not found)",
    );
    assert_fail(
        &one(r#"{"applied": 1}"#, &edit(Some(3))),
        "applied 1",
        "applied 3 (find text matched 3 times)",
    );
    assert_pass(&one(r#"{"applied": 3}"#, &edit(Some(3))));
    assert_fail(
        &one(r#"{"applied": 1}"#, &edit(None)),
        "applied 1",
        "the edit reported no match count",
    );
}

#[test]
fn applied_only_for_edit() {
    let r = one(r#"{"applied": 1}"#, &shell("", 0));
    assert_fail(
        &r,
        "applied 1",
        "`applied` applies to edit steps, not to a shell step",
    );
    let mut w = obs(StepKind::Write, "", None);
    w.applied = Some(1);
    assert!(!one(r#"{"applied": 1}"#, &w).passed);
}

// --- file_exists -------------------------------------------------------------

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    std::fs::write(dir.path().join("build/app.js"), "x").unwrap();
    dir
}

fn in_ws(ws: &tempfile::TempDir, kind: StepKind, path: Option<&str>) -> Observation {
    let mut o = obs(kind, "", Some(0));
    o.workspace = ws.path().to_path_buf();
    o.path = path.map(PathBuf::from);
    o
}

#[test]
fn file_exists_path_resolves_against_workspace() {
    let ws = workspace();
    let o = in_ws(&ws, StepKind::Shell, None);
    let r = one(r#"{"file_exists": "build/app.js"}"#, &o);
    assert_pass(&r);
    assert_eq!(r.expected, "file_exists \"build/app.js\"");
    assert_eq!(r.got, "\"build/app.js\" exists");
    assert_fail(
        &one(r#"{"file_exists": "build/missing.js"}"#, &o),
        "file_exists \"build/missing.js\"",
        "\"build/missing.js\" does not exist",
    );
    // A directory exists too.
    assert_pass(&one(r#"{"file_exists": "build"}"#, &o));
}

#[test]
fn file_exists_absolute_path() {
    let ws = workspace();
    let abs = ws.path().join("build").join("app.js");
    let o = in_ws(&ws, StepKind::Finish, None);
    let e = format!(
        r#"{{"file_exists": {}}}"#,
        serde_json::to_string(&abs.display().to_string()).unwrap()
    );
    assert_pass(&one(&e, &o));
}

#[test]
fn file_exists_flag_uses_step_path() {
    let ws = workspace();
    // Relative step path.
    let o = in_ws(&ws, StepKind::Write, Some("build/app.js"));
    let r = one(r#"{"file_exists": true}"#, &o);
    assert_pass(&r);
    assert_eq!(r.expected, "file_exists \"build/app.js\"");
    let r = one(r#"{"file_exists": false}"#, &o);
    assert_fail(
        &r,
        "file_exists false (\"build/app.js\")",
        "\"build/app.js\" exists",
    );
    // Absolute step path is shown relative to the workspace.
    let o = in_ws(&ws, StepKind::Edit, None);
    let mut o2 = o.clone();
    o2.path = Some(ws.path().join("gone.txt"));
    let r = one(r#"{"file_exists": false}"#, &o2);
    assert_pass(&r);
    assert_eq!(r.got, "\"gone.txt\" does not exist");
    let r = one(r#"{"file_exists": true}"#, &o2);
    assert_fail(
        &r,
        "file_exists \"gone.txt\"",
        "\"gone.txt\" does not exist",
    );
}

#[test]
fn file_exists_flag_without_step_path() {
    let ws = workspace();
    let r = one(
        r#"{"file_exists": true}"#,
        &in_ws(&ws, StepKind::Shell, None),
    );
    assert!(!r.passed);
    assert_eq!(r.expected, "file_exists true");
    assert!(
        r.got.starts_with("a shell step has no path of its own"),
        "{}",
        r.got
    );
}

// --- max_lines_changed -----------------------------------------------------

#[test]
fn max_lines_changed() {
    let mut o = obs(StepKind::Edit, "", None);
    o.lines_changed = Some(12);
    let r = one(r#"{"max_lines_changed": 20}"#, &o);
    assert_pass(&r);
    assert_eq!(
        (r.expected.as_str(), r.got.as_str()),
        ("max_lines_changed 20", "12 lines changed")
    );
    assert_pass(&one(r#"{"max_lines_changed": 12}"#, &o));
    assert_fail(
        &one(r#"{"max_lines_changed": 5}"#, &o),
        "max_lines_changed 5",
        "12 lines changed",
    );
    o.kind = StepKind::Write;
    o.lines_changed = Some(1);
    assert_pass(&one(r#"{"max_lines_changed": 1}"#, &o));
    o.lines_changed = None;
    assert_fail(
        &one(r#"{"max_lines_changed": 1}"#, &o),
        "max_lines_changed 1",
        "no diff was recorded for this step",
    );
    let r = one(r#"{"max_lines_changed": 1}"#, &shell("", 0));
    assert_fail(
        &r,
        "max_lines_changed 1",
        "`max_lines_changed` applies to edit and write steps, not to a shell step",
    );
}

// --- tests -------------------------------------------------------------------

const PYTEST_V: &str = "\
============================= test session starts ==============================
collected 5 items

tests/test_auth.py::test_login PASSED                                    [ 20%]
tests/test_auth.py::test_logout FAILED                                   [ 40%]
tests/test_math.py::test_add[1-2-3] PASSED                               [ 60%]
tests/test_math.py::test_add[2-2-5] FAILED                               [ 80%]
tests/test_math.py::test_slow SKIPPED (needs network)                    [100%]

=========================== short test summary info ============================
FAILED tests/test_auth.py::test_logout - assert False is True
FAILED tests/test_math.py::test_add[2-2-5] - assert 4 == 5
=================== 2 failed, 2 passed, 1 skipped in 0.12s ====================
";

#[test]
fn tests_pass_list_satisfied() {
    let r = one(
        r#"{"tests": {"pass": ["test_login", "test_add[1-2-3]"]}}"#,
        &shell(PYTEST_V, 1),
    );
    assert_pass(&r);
    assert_eq!(r.expected, "tests pass [test_login, test_add[1-2-3]]");
    assert_eq!(r.got, "as listed (pytest: 2 passed, 2 failed, 1 skipped)");
}

#[test]
fn tests_failed_and_skipped_and_missing() {
    let r = one(
        r#"{"tests": {"pass": ["test_logout", "test_add", "test_slow", "test_x"]}}"#,
        &shell(PYTEST_V, 1),
    );
    assert_fail(
        &r,
        "tests pass [test_logout, test_add, test_slow, test_x]",
        "test_logout failed (as tests/test_auth.py::test_logout); \
         test_add failed (as tests/test_math.py::test_add[2-2-5]); \
         test_slow was skipped; test_x not found in output",
    );
}

#[test]
fn tests_fail_list() {
    let r = one(
        r#"{"tests": {"pass": ["test_login"], "fail": ["test_logout", "test_add"]}}"#,
        &shell(PYTEST_V, 1),
    );
    assert_pass(&r);
    assert_eq!(
        r.expected,
        "tests pass [test_login], fail [test_logout, test_add]"
    );
    let r = one(
        r#"{"tests": {"fail": ["test_login", "test_slow", "test_nope"]}}"#,
        &shell(PYTEST_V, 1),
    );
    assert_fail(
        &r,
        "tests fail [test_login, test_slow, test_nope]",
        "test_login passed (as tests/test_auth.py::test_login) but was expected to fail; \
         test_slow was skipped; test_nope not found in output",
    );
}

#[test]
fn tests_not_found_with_pytest_quiet_hint() {
    let out =
        "....F\nFAILED tests/test_a.py::test_y - assert 1 == 2\n1 failed, 4 passed in 0.05s\n";
    let r = one(r#"{"tests": {"pass": ["test_x"]}}"#, &shell(out, 1));
    assert_fail(
        &r,
        "tests pass [test_x]",
        "test_x not found in output; pytest reported 4 passed, 1 failed; pytest prints passing test names only with -v or -rA",
    );
}

#[test]
fn tests_not_found_hint_uses_totals_when_no_names() {
    let out = ".....\n5 passed in 0.05s\n";
    let r = one(r#"{"tests": {"pass": ["test_x"]}}"#, &shell(out, 0));
    assert_fail(
        &r,
        "tests pass [test_x]",
        "test_x not found in output; pytest reported 5 passed; pytest prints passing test names only with -v or -rA",
    );
}

#[test]
fn tests_unrecognized_output() {
    let r = one(
        r#"{"tests": {"pass": ["test_x"]}}"#,
        &shell("hello world\n", 0),
    );
    assert_fail(
        &r,
        "tests pass [test_x]",
        "test_x not found in output; no test results recognized in output \
         (supported: pytest, unittest, Jest, Vitest, go test, JUnit XML)",
    );
}

#[test]
fn tests_go_verbose() {
    let out = "\
=== RUN   TestAdd
--- PASS: TestAdd (0.00s)
=== RUN   TestSub
=== RUN   TestSub/negative
--- FAIL: TestSub (0.00s)
    --- FAIL: TestSub/negative (0.00s)
        sub_test.go:12: got 1 want 2
FAIL
FAIL\texample.com/calc\t0.004s
";
    assert_pass(&one(
        r#"{"tests": {"pass": ["TestAdd"], "fail": ["negative", "TestSub"]}}"#,
        &shell(out, 1),
    ));
    let r = one(
        r#"{"tests": {"pass": ["TestSub/negative"]}}"#,
        &shell(out, 1),
    );
    assert_fail(
        &r,
        "tests pass [TestSub/negative]",
        "TestSub/negative failed",
    );
}

#[test]
fn tests_go_non_verbose_hint() {
    let out = "ok  \texample.com/calc\t0.004s\n";
    let r = one(r#"{"tests": {"pass": ["TestAdd"]}}"#, &shell(out, 0));
    assert_fail(
        &r,
        "tests pass [TestAdd]",
        "TestAdd not found in output; go test prints passing test names only with -v",
    );
}

#[test]
fn tests_jest() {
    let out = "\
 FAIL  src/auth.test.js
  Auth
    ✓ logs in (3 ms)
    ✕ rejects bad password (4 ms)

  ● Auth › rejects bad password

    Expected: 401

Tests:       1 failed, 1 passed, 2 total
";
    assert_pass(&one(
        r#"{"tests": {"pass": ["logs in", "Auth > logs in", "Auth › logs in"], "fail": ["rejects bad password"]}}"#,
        &shell(out, 1),
    ));
    let r = one(
        r#"{"tests": {"pass": ["rejects bad password"]}}"#,
        &shell(out, 1),
    );
    assert_fail(
        &r,
        "tests pass [rejects bad password]",
        "rejects bad password failed (as Auth > rejects bad password)",
    );
}

#[test]
fn tests_all_pass_when_no_names_listed() {
    let ok = "tests/a.py::test_one PASSED\ntests/a.py::test_two PASSED\n";
    let r = one(r#"{"tests": {}}"#, &shell(ok, 0));
    assert_pass(&r);
    assert_eq!(r.expected, "tests all pass");
    let r = one(r#"{"tests": {}}"#, &shell(PYTEST_V, 1));
    assert_fail(
        &r,
        "tests all pass",
        "failed: tests/test_auth.py::test_logout, tests/test_math.py::test_add[2-2-5]",
    );
    let r = one(r#"{"tests": {}}"#, &shell("5 passed in 0.1s\n", 0));
    assert!(!r.passed);
    assert!(
        r.got
            .starts_with("no individual test results found; pytest reported 5 passed"),
        "{}",
        r.got
    );
}

#[test]
fn tests_too_many_problems_are_capped() {
    let names: Vec<String> = (0..10).map(|i| format!("\"t{i}\"")).collect();
    let e = format!(r#"{{"tests": {{"pass": [{}]}}}}"#, names.join(","));
    let r = one(&e, &shell("tests/a.py::other PASSED\n", 0));
    assert!(!r.passed);
    assert!(
        r.got.contains("t5 not found in output; and 4 more"),
        "{}",
        r.got
    );
    assert!(!r.got.contains("t6 not found"), "{}", r.got);
}

#[test]
fn tests_reads_junit_files_and_folders() {
    let ws = tempfile::tempdir().unwrap();
    let reports = ws.path().join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    std::fs::write(
        reports.join("a.xml"),
        r#"<testsuite><testcase classname="pkg.Mod" name="test_a"/><testcase classname="pkg.Mod" name="test_b"><failure message="x"/></testcase></testsuite>"#,
    )
    .unwrap();
    std::fs::write(
        reports.join("b.xml"),
        r#"<testsuite><testcase classname="pkg.Other" name="test_c"/></testsuite>"#,
    )
    .unwrap();
    std::fs::write(reports.join("notes.txt"), "ignored").unwrap();
    std::fs::write(
        ws.path().join("single.xml"),
        r#"<testsuite><testcase name="test_d"/></testsuite>"#,
    )
    .unwrap();

    let mut o = obs(StepKind::Shell, "build finished\n", Some(1));
    o.workspace = ws.path().to_path_buf();
    o.junit_reports = vec![PathBuf::from("reports"), ws.path().join("single.xml")];
    let r = one(
        r#"{"tests": {"pass": ["test_a", "test_c", "Mod.test_a", "test_d"], "fail": ["test_b"]}}"#,
        &o,
    );
    assert_pass(&r);
    assert_eq!(r.got, "as listed (junit: 3 passed, 1 failed)");
}

#[test]
fn tests_reports_unreadable_junit() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("bad.xml"),
        "<testsuite><testcase></testsuite>",
    )
    .unwrap();
    let mut o = obs(StepKind::Shell, "--- PASS: TestA (0.00s)\n", Some(0));
    o.workspace = ws.path().to_path_buf();
    o.junit_reports = vec![PathBuf::from("missing.xml"), PathBuf::from("bad.xml")];
    // Still passes on what could be read...
    assert_pass(&one(r#"{"tests": {"pass": ["TestA"]}}"#, &o));
    // ...and mentions the broken reports when it fails.
    let r = one(r#"{"tests": {"pass": ["TestB"]}}"#, &o);
    assert!(!r.passed);
    assert!(
        r.got
            .starts_with("TestB not found in output; could not read JUnit report "),
        "{}",
        r.got
    );
    assert!(
        r.got.contains("JUnit report 1 is not valid XML"),
        "{}",
        r.got
    );
}

#[test]
fn tests_apply_to_shell_and_custom_only() {
    assert_pass(&one(
        r#"{"tests": {"pass": ["TestA"]}}"#,
        &obs(StepKind::Custom, "--- PASS: TestA (0.00s)\n", None),
    ));
    let r = one(
        r#"{"tests": {"pass": ["TestA"]}}"#,
        &obs(StepKind::Read, "--- PASS: TestA (0.00s)\n", None),
    );
    assert_fail(
        &r,
        "tests pass [TestA]",
        "`tests` applies to shell and custom steps, not to a read step",
    );
}

#[test]
fn many_predicates_together() {
    let r = check(
        r#"{"exit": 0, "contains": ["2 passed"], "not_contains": "FAILED", "matches": "in \\d+\\.\\d+s",
            "tests": {"pass": ["test_one", "test_two"]}}"#,
        &shell(
            "tests/a.py::test_one PASSED\ntests/a.py::test_two PASSED\n==== 2 passed in 0.03s ====\n",
            0,
        ),
    );
    assert_eq!(r.len(), 5);
    assert!(r.iter().all(|p| p.passed), "{r:?}");
}
