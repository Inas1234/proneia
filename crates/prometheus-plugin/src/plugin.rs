//! `PluginExtension`: one out-of-process plugin seen through the
//! `Extension` trait.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use prometheus_protocol::chain::Chain;
use prometheus_protocol::event::Event;
use prometheus_protocol::expect::{Observation, PredicateResult};
use prometheus_protocol::extension::{
    Extension, HookDecision, PredicateSpec, ToolOutput, ToolSpec,
};
use serde_json::{Map, Value, json};

use crate::connection::Connection;
use crate::error::PluginError;
use crate::host::Timeouts;
use crate::wire::{self, CommandDecl, WireObservation};

/// What a plugin declared in its `initialize` answer, after the host
/// dropped anything that clashed.
#[derive(Debug, Clone, Default)]
pub struct PluginInfo {
    /// Name from the config (the plugin's own `name` is in `reported_name`).
    pub name: String,
    pub reported_name: Option<String>,
    pub version: Option<String>,
    pub tools: Vec<ToolSpec>,
    pub predicates: Vec<PredicateSpec>,
    /// `(name, description)`; description may be empty.
    pub commands: Vec<(String, String)>,
    pub system_prompt: Option<String>,
    /// Event names it receives; `*` means all.
    pub events: Vec<String>,
    /// `Some(hooks)` if the plugin declared them, `None` if unknown.
    pub hooks: Option<Vec<String>>,
    pub fail_closed: bool,
}

impl PluginInfo {
    pub(crate) fn from_result(name: &str, r: wire::InitializeResult) -> (PluginInfo, Vec<String>) {
        let mut problems = Vec::new();
        let tools = r
            .tools
            .into_iter()
            .filter_map(|t| t.into_spec().map_err(|e| problems.push(e)).ok())
            .collect();
        let info = PluginInfo {
            name: name.to_string(),
            reported_name: r.name,
            version: r.version,
            tools,
            predicates: r.predicates,
            commands: r
                .commands
                .iter()
                .map(|c: &CommandDecl| (c.name().to_string(), c.description().to_string()))
                .collect(),
            system_prompt: r.system_prompt.filter(|s| !s.trim().is_empty()),
            events: r.events,
            hooks: r.hooks,
            fail_closed: r.fail_closed,
        };
        (info, problems)
    }

    fn subscribed(&self, event_name: &str) -> bool {
        self.events.iter().any(|e| e == "*" || e == event_name)
    }
}

/// A running plugin. Cheap to clone behind `Arc`; every method fails soft.
pub struct PluginExtension {
    info: PluginInfo,
    conn: Arc<Connection>,
    timeouts: Timeouts,
    workspace: std::path::PathBuf,
    /// Set after the plugin answered "method not found" to `before_chain`.
    no_before_chain: AtomicBool,
}

impl std::fmt::Debug for PluginExtension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginExtension")
            .field("info", &self.info)
            .field("alive", &self.is_alive())
            .finish()
    }
}

impl PluginExtension {
    pub(crate) fn new(
        info: PluginInfo,
        conn: Arc<Connection>,
        timeouts: Timeouts,
        workspace: &Path,
    ) -> Self {
        Self {
            info,
            conn,
            timeouts,
            workspace: workspace.to_path_buf(),
            no_before_chain: AtomicBool::new(false),
        }
    }

    pub fn info(&self) -> &PluginInfo {
        &self.info
    }

    pub fn version(&self) -> Option<&str> {
        self.info.version.as_deref()
    }

    /// False once the plugin crashed, hung, or was shut down.
    pub fn is_alive(&self) -> bool {
        self.conn.is_alive()
    }

    /// Why the plugin is disabled, if it is.
    pub fn disabled_reason(&self) -> Option<String> {
        self.conn.disabled_reason()
    }

    /// Send a raw request to the plugin (for methods beyond the `Extension`
    /// trait). Uses the hook timeout unless one is given.
    pub async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, PluginError> {
        self.conn
            .request(method, params, timeout.unwrap_or(self.timeouts.hook))
            .await
    }

    pub(crate) async fn shutdown(&self) {
        self.conn.shutdown(self.timeouts.shutdown).await
    }

    pub(crate) fn kill(&self) {
        self.conn.kill()
    }

    fn protocol_err(&self, method: &str, detail: String) -> PluginError {
        PluginError::Protocol {
            plugin: self.info.name.clone(),
            method: method.into(),
            detail,
        }
    }

    fn implements_before_chain(&self) -> bool {
        match &self.info.hooks {
            Some(h) => h.iter().any(|h| h == "before_chain"),
            None => !self.no_before_chain.load(Ordering::Relaxed),
        }
    }

    /// `before_chain` with the error surfaced (the trait method maps errors
    /// to a decision).
    pub async fn try_before_chain(&self, chain: &Chain) -> Result<HookDecision, PluginError> {
        let v = self
            .conn
            .request(
                "before_chain",
                json!({ "chain": chain }),
                self.timeouts.hook,
            )
            .await?;
        wire::parse_hook_decision(v).map_err(|e| self.protocol_err("before_chain", e))
    }

    pub async fn try_run_tool(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        workspace: &Path,
    ) -> Result<ToolOutput, PluginError> {
        // A step may raise its own limit with `timeout_secs`, like `shell`.
        let timeout = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .map(Duration::from_secs)
            .map_or(self.timeouts.tool, |t| t.max(self.timeouts.tool));
        let v = self
            .conn
            .request(
                "run_tool",
                wire::tool_params(tool, args, workspace),
                timeout,
            )
            .await?;
        wire::parse_tool_output(v).map_err(|e| self.protocol_err("run_tool", e))
    }

    pub async fn try_check_predicate(
        &self,
        name: &str,
        arg: &Value,
        obs: &Observation,
    ) -> Result<PredicateResult, PluginError> {
        let params = json!({ "name": name, "arg": arg, "observation": WireObservation::from(obs) });
        let v = self
            .conn
            .request("check_predicate", params, self.timeouts.hook)
            .await?;
        wire::parse_predicate_result(name, arg, v)
            .map_err(|e| self.protocol_err("check_predicate", e))
    }

    pub async fn try_run_command(&self, name: &str, args: &str) -> Result<String, PluginError> {
        let v = self
            .conn
            .request(
                "run_command",
                json!({ "name": name, "args": args }),
                self.timeouts.command,
            )
            .await?;
        wire::parse_command_output(v).map_err(|e| self.protocol_err("run_command", e))
    }

    /// The workspace the plugin was started in.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }
}

#[async_trait]
impl Extension for PluginExtension {
    fn name(&self) -> &str {
        &self.info.name
    }

    fn system_prompt(&self) -> Option<String> {
        self.info.system_prompt.clone()
    }

    fn tools(&self) -> Vec<ToolSpec> {
        self.info.tools.clone()
    }

    fn predicates(&self) -> Vec<PredicateSpec> {
        self.info.predicates.clone()
    }

    fn commands(&self) -> Vec<String> {
        self.info.commands.iter().map(|(n, _)| n.clone()).collect()
    }

    async fn on_event(&self, event: &Event) {
        if self.info.events.is_empty() || !self.is_alive() {
            return;
        }
        let Ok(value) = serde_json::to_value(event) else {
            return;
        };
        let name = value
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if self.info.subscribed(name) {
            self.conn.notify("event", &json!({ "event": value }));
        }
    }

    /// Only a plugin that implements `before_chain` (or has not said whether
    /// it does) can rewrite or block a chain.
    fn rewrites_chains(&self) -> bool {
        self.implements_before_chain()
    }

    async fn before_chain(&self, chain: &Chain) -> HookDecision {
        if !self.implements_before_chain() {
            return HookDecision::Continue;
        }
        match self.try_before_chain(chain).await {
            Ok(d) => d,
            Err(e) if e.is_method_not_found() => {
                self.no_before_chain.store(true, Ordering::Relaxed);
                HookDecision::Continue
            }
            Err(e) => {
                if !matches!(
                    e,
                    PluginError::Disabled { .. }
                        | PluginError::Timeout { .. }
                        | PluginError::Crashed { .. }
                ) {
                    // Disabling already warned; a remote/protocol error has not.
                    self.conn.warn(format!("before_chain failed: {e}"));
                }
                if self.info.fail_closed {
                    HookDecision::Block {
                        reason: format!(
                            "guard plugin {} could not check this chain ({e})",
                            self.info.name
                        ),
                    }
                } else {
                    HookDecision::Continue
                }
            }
        }
    }

    async fn run_tool(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        workspace: &Path,
    ) -> anyhow::Result<ToolOutput> {
        Ok(self.try_run_tool(tool, args, workspace).await?)
    }

    async fn check_predicate(
        &self,
        name: &str,
        arg: &Value,
        obs: &Observation,
    ) -> anyhow::Result<PredicateResult> {
        Ok(self.try_check_predicate(name, arg, obs).await?)
    }

    async fn run_command(&self, name: &str, args: &str) -> anyhow::Result<String> {
        Ok(self.try_run_command(name, args).await?)
    }
}
