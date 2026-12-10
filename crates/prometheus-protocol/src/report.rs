//! What the executor hands back after running a chain.

use serde::{Deserialize, Serialize};

use crate::chain::StepKind;
use crate::checkpoint::CheckpointId;
use crate::expect::PredicateResult;
use crate::model::Image;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    /// Every predicate held.
    Passed,
    /// An observe step with no expectation ran; its output is buffered.
    Observed,
    /// A predicate failed (or the step errored/timed out).
    Surprised,
    /// Not run because an earlier step surprised.
    Skipped,
    /// Rolled back after running (atomic chain or restore past it).
    RolledBack,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepOutput {
    /// Output as shown to the model: first `head` + last `tail` lines.
    pub shown: String,
    pub total_lines: usize,
    pub truncated: bool,
    /// Full output on disk: `.prometheus/logs/<chain>-<step>.log`.
    pub log_path: Option<String>,
    pub exit_code: Option<i32>,
    /// Images the step produced, on their way to the model. Never
    /// serialized, so events and session logs stay small; their paths are
    /// in `shown`.
    #[serde(default, skip_serializing)]
    pub images: Vec<Image>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepReport {
    pub id: String,
    pub kind: StepKind,
    /// `do` verb as written (differs from kind for custom tools).
    pub verb: String,
    /// e.g. `edit src/auth.py`.
    pub summary: String,
    pub status: StepStatus,
    pub predicates: Vec<PredicateResult>,
    pub duration_ms: u64,
    pub checkpoint: Option<CheckpointId>,
    pub output: Option<StepOutput>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChainOutcome {
    /// Every step ran as expected.
    Clean,
    /// A predicate failed at `step_id`; later steps were skipped.
    Surprise {
        step_id: String,
        /// e.g. `restored to before s2 (s1 edit kept)`.
        workspace: String,
    },
    /// The chain was rejected before running anything.
    Rejected { errors: Vec<String> },
    /// A `finish` step ran the task's final checks.
    Finished { summary: String, checks_passed: bool },
    /// The user (or a hook) declined to run the chain.
    Declined { reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChainReport {
    /// `c1`, `c2`, ... in session order.
    pub chain_id: String,
    pub note: String,
    pub atomic: bool,
    pub steps: Vec<StepReport>,
    pub outcome: ChainOutcome,
    pub duration_ms: u64,
    /// The compact text returned to the model for its next turn.
    pub model_text: String,
}

impl ChainReport {
    /// Steps that actually ran (passed, observed or surprised).
    pub fn steps_run(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| matches!(s.status, StepStatus::Passed | StepStatus::Observed | StepStatus::Surprised | StepStatus::RolledBack))
            .count()
    }

    /// Model calls a one-action-per-turn loop would have spent beyond this one.
    pub fn turns_saved(&self) -> usize {
        self.steps_run().saturating_sub(1)
    }

    pub fn is_clean(&self) -> bool {
        matches!(self.outcome, ChainOutcome::Clean | ChainOutcome::Finished { checks_passed: true, .. })
    }
}
