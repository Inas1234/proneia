//! The expectation language: small JSON objects of predicates, all of which
//! must hold for a step to pass. Checked in plain code by `prometheus-expect`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chain::StepKind;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Expect {
    /// Exit code equals the value (`shell`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// Exit code is not 0 (`shell`, for expected failures).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_nonzero: Option<bool>,
    /// Output contains the string (or every string in the list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<StrOrList>,
    /// Output lacks the string (or every string in the list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_contains: Option<StrOrList>,
    /// Output matches the regex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matches: Option<String>,
    /// Named tests passed/failed as listed (pytest, Jest, Go test, JUnit XML).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests: Option<TestsExpect>,
    /// The `find` text of an edit matched exactly this many times.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<u32>,
    /// `true`/`false` for the step's own path, or a path that must exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_exists: Option<FileExists>,
    /// Diff of an edit/write stays within this many changed lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lines_changed: Option<u32>,
    /// Predicates registered by extensions, keyed by predicate name.
    #[serde(flatten)]
    pub custom: BTreeMap<String, Value>,
}

impl Expect {
    pub fn is_empty(&self) -> bool {
        self == &Expect::default()
    }

    /// Names of the built-in predicates that are set, in declaration order.
    pub fn builtin_names(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        let mut add = |set: bool, name: &'static str| {
            if set {
                v.push(name);
            }
        };
        add(self.exit.is_some(), "exit");
        add(self.exit_nonzero.is_some(), "exit_nonzero");
        add(self.contains.is_some(), "contains");
        add(self.not_contains.is_some(), "not_contains");
        add(self.matches.is_some(), "matches");
        add(self.tests.is_some(), "tests");
        add(self.applied.is_some(), "applied");
        add(self.file_exists.is_some(), "file_exists");
        add(self.max_lines_changed.is_some(), "max_lines_changed");
        v
    }
}

const OUTPUT_KINDS: &[StepKind] = &[StepKind::Shell, StepKind::Read, StepKind::Custom];
const EXIT_KINDS: &[StepKind] = &[StepKind::Shell, StepKind::Custom];
const EDIT_KINDS: &[StepKind] = &[StepKind::Edit];
const DIFF_KINDS: &[StepKind] = &[StepKind::Edit, StepKind::Write];

/// The step kinds a built-in predicate applies to, or `None` when it applies
/// to every kind (`file_exists`) or is not a built-in predicate. The one
/// source of truth for both chain validation and the checker.
pub fn predicate_step_kinds(name: &str) -> Option<&'static [StepKind]> {
    match name {
        "exit" | "exit_nonzero" | "tests" => Some(EXIT_KINDS),
        "contains" | "not_contains" | "matches" => Some(OUTPUT_KINDS),
        "applied" => Some(EDIT_KINDS),
        "max_lines_changed" => Some(DIFF_KINDS),
        _ => None,
    }
}

/// Why predicate `name` cannot be checked on a step of `kind`, e.g.
/// "`exit` applies to shell and custom steps, not to a read step"; `None`
/// when it applies.
pub fn predicate_kind_error(name: &str, kind: StepKind) -> Option<String> {
    let allowed = predicate_step_kinds(name)?;
    if allowed.contains(&kind) {
        return None;
    }
    let kinds: Vec<&str> = allowed.iter().map(|k| k.as_str()).collect();
    let kinds = match kinds.as_slice() {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    };
    let k = kind.as_str();
    let article = if k.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
    Some(format!("`{name}` applies to {kinds} steps, not to {article} {k} step"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StrOrList {
    One(String),
    Many(Vec<String>),
}

impl StrOrList {
    pub fn items(&self) -> Vec<&str> {
        match self {
            StrOrList::One(s) => vec![s.as_str()],
            StrOrList::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FileExists {
    /// Applies to the step's own `path`.
    Flag(bool),
    /// This path must exist.
    Path(String),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TestsExpect {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fail: Vec<String>,
}

/// Everything the checker may look at for one finished step.
#[derive(Debug, Clone)]
pub struct Observation {
    pub kind: StepKind,
    /// Full, untruncated output (stdout+stderr interleaved for shell, file
    /// content for read). Predicates always check the full output.
    pub output: String,
    pub exit_code: Option<i32>,
    /// Number of matches of `find` (edit).
    pub applied: Option<u32>,
    /// Lines added + removed by an edit/write.
    pub lines_changed: Option<u32>,
    /// Workspace root; relative paths resolve against it.
    pub workspace: PathBuf,
    /// The step's own path, if it has one.
    pub path: Option<PathBuf>,
    /// Paths to JUnit XML reports the step produced, if known.
    pub junit_reports: Vec<PathBuf>,
}

/// Outcome of one predicate, used in reports and the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredicateResult {
    /// Predicate name, e.g. `exit`, `contains`.
    pub name: String,
    /// Human form of the expectation, e.g. `exit 0`, `contains "passed"`.
    pub expected: String,
    /// What actually happened, e.g. `exit 1`. Empty when it passed trivially.
    pub got: String,
    pub passed: bool,
}

impl PredicateResult {
    pub fn pass(name: impl Into<String>, expected: impl Into<String>, got: impl Into<String>) -> Self {
        Self { name: name.into(), expected: expected.into(), got: got.into(), passed: true }
    }
    pub fn fail(name: impl Into<String>, expected: impl Into<String>, got: impl Into<String>) -> Self {
        Self { name: name.into(), expected: expected.into(), got: got.into(), passed: false }
    }
}
