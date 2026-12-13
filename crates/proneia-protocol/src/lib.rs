//! Shared vocabulary of the Proneia run-ahead harness.
//!
//! Every other crate depends on this one and on nothing else inside the
//! workspace (except the `proneia-cli` binary, which wires them together).
//! Changing a public item here is a cross-crate change: keep it additive.

pub mod chain;
pub mod checkpoint;
pub mod config;
pub mod event;
pub mod expect;
pub mod extension;
pub mod model;
pub mod report;
pub mod runner;
pub mod schema;
pub mod side_effect;
pub mod validate;

pub use chain::{Action, Background, Chain, EditPair, LineRange, Ready, Step, StepKind};
pub use checkpoint::{CheckpointBackend, CheckpointId, RestoreSummary};
pub use config::{Config, ModeCell};
pub use event::{Event, EventSink, SessionStats};
pub use expect::{Expect, FileExists, Observation, PredicateResult, StrOrList, TestsExpect};
pub use extension::{Extension, HookDecision, PredicateSpec, ToolOutput, ToolSpec};
pub use model::{
    Image, Message, MessageContent, ModelAdapter, ModelError, ModelOutput, ModelRequest, ModelResponse,
    NullSink, Role, StreamSink, Tier, Usage, UsageLimit,
};
pub use report::{ChainOutcome, ChainReport, StepOutput, StepReport, StepStatus};
pub use runner::{
    Approver, AutoApprove, Cancel, ChainRunner, ExpectationChecker, FeedItem, RunContext, StepFeed,
    StreamedRun,
};
pub use side_effect::{Classifier, SideEffect};
