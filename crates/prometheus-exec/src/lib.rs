//! The run-ahead executor. Owner: exec session.
//!
//! [`Executor`] implements [`prometheus_protocol::ChainRunner`]: it runs
//! `before_chain` hooks, validates, classifies and approves a chain, then runs
//! its steps in order in plain code. It checkpoints before every mutating
//! step, checks each step's expectation right after it runs, stops on the
//! first surprise and restores the workspace, and renders the compact text the
//! model sees next turn. It never calls a model.
//!
//! [`GlobClassifier`] is the side-effect classifier built from
//! `config.safety` patterns and extension tool specs.

mod classify;
mod edits;
mod executor;
mod output;
mod paths;
mod procs;
mod render;
mod shell;

pub use classify::GlobClassifier;
pub use executor::{Executor, READ_MAX_LINES};
pub use output::{clean_line, head_tail, strip_ansi};
pub use procs::{LOGS_TOOL, ProcInfo, Processes, STOP_TOOL};
