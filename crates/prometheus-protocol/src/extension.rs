//! Extension points. In-process Rust extensions implement `Extension`
//! directly; out-of-process plugins (any language, JSON-RPC over stdio) are
//! wrapped by `prometheus-plugin` into the same trait.

use std::path::Path;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::chain::{Chain, StepKind};
use crate::event::Event;
use crate::expect::{Observation, PredicateResult};
use crate::model::Image;
use crate::side_effect::SideEffect;

/// A custom step type, usable as `{"do": "<name>", ...}` in a chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    /// One line for the system prompt.
    pub description: String,
    /// JSON schema of the step's extra fields.
    #[serde(default)]
    pub args_schema: Value,
    pub side_effect: SideEffect,
    /// If true, its output is returned to the model like a `read`.
    #[serde(default)]
    pub observe: bool,
}

/// A custom predicate, usable as `"expect": {"<name>": <arg>}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredicateSpec {
    pub name: String,
    pub description: String,
    /// Step kinds it applies to; empty means all.
    #[serde(default)]
    pub applies_to: Vec<StepKind>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub output: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Images for the model (a screenshot, say), sent with the chain result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
}

impl ToolOutput {
    /// Text output with no exit code and no images.
    pub fn text(output: impl Into<String>) -> Self {
        Self { output: output.into(), exit_code: None, images: Vec::new() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum HookDecision {
    Continue,
    /// Replace the chain before validation (e.g. rewrite a command).
    Replace { chain: Chain },
    /// Refuse to run it; the reason goes back to the model.
    Block { reason: String },
}

#[async_trait]
pub trait Extension: Send + Sync {
    fn name(&self) -> &str;

    /// Text appended to the stable system prefix (cached).
    fn system_prompt(&self) -> Option<String> {
        None
    }
    fn tools(&self) -> Vec<ToolSpec> {
        Vec::new()
    }
    fn predicates(&self) -> Vec<PredicateSpec> {
        Vec::new()
    }
    /// Slash commands the extension handles in the CLI, e.g. `deploy`.
    fn commands(&self) -> Vec<String> {
        Vec::new()
    }

    /// Observe every event. Must not block for long.
    async fn on_event(&self, _event: &Event) {}

    /// Inspect, rewrite or block a chain before it is validated and run.
    async fn before_chain(&self, _chain: &Chain) -> HookDecision {
        HookDecision::Continue
    }

    /// Whether `before_chain` may rewrite or block chains. While any
    /// extension says yes, the executor waits for a whole chain before
    /// running its first step. Extensions whose `before_chain` always
    /// continues return `false` so steps can start while the model is still
    /// writing the rest of the chain.
    fn rewrites_chains(&self) -> bool {
        true
    }

    async fn run_tool(&self, tool: &str, _args: &Map<String, Value>, _workspace: &Path) -> anyhow::Result<ToolOutput> {
        anyhow::bail!("extension {} has no tool {tool}", self.name())
    }

    async fn check_predicate(&self, name: &str, _arg: &Value, _obs: &Observation) -> anyhow::Result<PredicateResult> {
        anyhow::bail!("extension {} has no predicate {name}", self.name())
    }

    async fn run_command(&self, name: &str, _args: &str) -> anyhow::Result<String> {
        anyhow::bail!("extension {} has no command {name}", self.name())
    }
}
