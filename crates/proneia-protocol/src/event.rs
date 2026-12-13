//! Events emitted by the agent loop. The TUI renders them; plugins observe
//! them; the session log persists them. Serialized as `{"event": "...", ...}`.

use serde::{Deserialize, Serialize};

use crate::chain::{Chain, Step};
use crate::checkpoint::CheckpointId;
use crate::config::PermissionMode;
use crate::model::Usage;
use crate::report::{ChainReport, StepReport};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    SessionStarted { session_id: String, model: String, cwd: String, max_chain_len: u32 },
    /// The user submitted a task or follow-up message.
    UserMessage { text: String },
    /// An edit step's `find` text was located; `line` is 1-based.
    EditLocated { chain_id: String, step_id: String, line: u32 },
    /// Whether a write step's target file already exists (it overwrites).
    WriteLocated { chain_id: String, step_id: String, exists: bool },
    /// The permission mode was switched at runtime.
    PermissionModeChanged { mode: PermissionMode },
    /// A model call begins. `turn` counts model calls in the session.
    TurnStarted { turn: u32 },
    /// Streaming text from the model (raw chain JSON for text-tier models).
    ModelTextDelta { text: String },
    ModelThinkingDelta { text: String },
    TurnFinished { turn: u32, usage: Usage, latency_ms: u64 },
    /// Usage limits the provider reported during a model call (subscription
    /// windows, rate limits). Each replaces the one with its label.
    UsageLimits { limits: Vec<crate::model::UsageLimit> },
    /// The model answered in prose with no chain (a question or explanation).
    AssistantText { text: String },
    /// The whole chain, as it will be run. When steps stream in while the
    /// model is still writing (see `ChainStepParsed`), this follows once the
    /// model has finished, possibly after events for its first steps.
    ChainParsed { chain_id: String, chain: Chain },
    /// One step of a chain that is still being written, in order. Its
    /// `StepStarted` (if it runs early) follows; `ChainParsed` with the
    /// whole chain comes when the model is done.
    ChainStepParsed { chain_id: String, step: Box<Step> },
    ChainRejected { chain_id: String, errors: Vec<String> },
    /// The harness wants approval before running a chain.
    ApprovalRequested { request_id: String, chain_id: String, reason: String },
    ApprovalResolved { request_id: String, approved: bool },
    StepStarted { chain_id: String, step_id: String, summary: String },
    /// Live output from a running shell step (for display only).
    StepOutputDelta { chain_id: String, step_id: String, text: String },
    Checkpointed { chain_id: String, step_id: String, checkpoint: CheckpointId },
    StepFinished { chain_id: String, report: StepReport },
    Surprise { chain_id: String, step_id: String, expected: String, got: String },
    RolledBack { chain_id: String, to: CheckpointId, description: String },
    ChainFinished { report: ChainReport },
    ChainLengthAdjusted { from: u32, to: u32, clean_rate: f32 },
    NoteAdded { line: String },
    /// Old observe outputs were masked to keep the context small.
    ContextMasked { entries: u32, tokens_freed: u64 },
    StatsUpdated { stats: SessionStats },
    TaskFinished { summary: String, stats: SessionStats },
    Notice { level: NoticeLevel, message: String },
    Error { message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoticeLevel {
    Info,
    Warn,
}

/// Running totals for a session; what the footer shows.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionStats {
    /// Model calls, including rejected chains and repair requests.
    pub turns: u32,
    pub chains: u32,
    pub clean_chains: u32,
    pub surprise_chains: u32,
    pub steps_run: u32,
    /// Model calls a one-action-per-turn loop would have spent on top.
    pub turns_saved: u32,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
    pub wall_ms: u64,
    pub max_chain_len: u32,
}

impl SessionStats {
    /// Share of a baseline loop's calls this session avoided, 0.0..1.0.
    pub fn savings_ratio(&self) -> f32 {
        let baseline = self.turns + self.turns_saved;
        if baseline == 0 { 0.0 } else { self.turns_saved as f32 / baseline as f32 }
    }

    pub fn clean_rate(&self) -> f32 {
        if self.chains == 0 { 0.0 } else { self.clean_chains as f32 / self.chains as f32 }
    }
}

/// Anything that consumes events. Must be cheap and non-blocking.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: Event);
}

impl<F: Fn(Event) + Send + Sync> EventSink for F {
    fn emit(&self, event: Event) {
        self(event)
    }
}
