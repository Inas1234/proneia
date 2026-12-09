//! Model adapters. Each provider lives in its own module and exposes
//! `pub fn build(model: &str, cfg: &ProviderConfig) -> anyhow::Result<Arc<dyn ModelAdapter>>`.
//!
//! File ownership while building in parallel:
//! - `anthropic.rs`, `claude_code.rs`, `auth.rs`: claude session
//! - `openai.rs`, `gemini.rs`, `parse.rs`: openai-gemini session
//! - `lib.rs`, `registry.rs`: integration (keep signatures stable)

pub mod anthropic;
pub mod auth;
pub mod claude_code;
pub mod claude_oauth;
pub mod gemini;
pub mod openai;
pub mod parse;
pub mod registry;

pub use registry::build_adapter;
