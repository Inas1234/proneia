//! Built-in expectation predicates and test-runner parsers.
//!
//! [`BuiltinChecker`] implements [`prometheus_protocol::ExpectationChecker`]
//! for every built-in predicate of [`prometheus_protocol::Expect`]. Keys in
//! `Expect::custom` belong to extensions; the executor routes those, so this
//! checker ignores them.
//!
//! [`parse_test_results`] turns runner output (pytest, unittest, Jest,
//! Vitest, `go test`) and JUnit XML into a [`TestRun`] for the `tests`
//! predicate; [`test_name_matches`] is its forgiving name matcher.

mod checker;
mod runners;
mod text;

pub use checker::{BuiltinChecker, DEFAULT_REGEX_SIZE_LIMIT};
pub use runners::{Runner, TestCounts, TestRun, TestStatus, parse_test_results, test_name_matches};
