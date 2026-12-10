//! The run-ahead agent loop.
//!
//! [`Agent`] drives a session: it renders the stable system prefix once,
//! calls the injected [`ModelAdapter`](prometheus_protocol::ModelAdapter),
//! turns its output into a [`Chain`](prometheus_protocol::Chain), runs the
//! chain through the injected [`ChainRunner`](prometheus_protocol::ChainRunner)
//! and appends both to an append-only log. Around that loop it adapts the
//! chain length per model, writes surprise notes, masks old observations,
//! keeps session stats, and persists every event for resume and replay.

pub mod adaptive;
pub mod agent;
pub mod config;
pub mod generate;
pub mod instructions;
pub mod masking;
pub mod meter;
pub mod notes;
pub mod prompt;
pub mod savings;
pub mod session;
pub mod skills;
pub mod stream;

pub use adaptive::{Adjustment, CapMode, ChainLength, ModelRecord, ModelsStore};
pub use agent::{
    Agent, AgentBuilder, ChainParser, RetryPolicy, RunOutcome, UndoOutcome, default_parser,
    looks_like_chain,
};
pub use generate::GenerateTool;
pub use skills::SkillsExtension;
pub use meter::{SideCall, UsageMeter};
pub use stream::StepExtractor;
pub use config::{
    AgentOptions, Settings, WebOptions, load_config, load_settings, load_settings_from, prometheus_home,
};
pub use session::{
    SessionHeader, SessionRecord, list_sessions, read_events, read_records, session_path,
};
