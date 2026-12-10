//! `PluginHost`: starts the configured plugins, handshakes, resolves name
//! clashes, and hands each plugin out as an `Arc<dyn Extension>`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prometheus_protocol::config::{Config, PluginConfig};
use prometheus_protocol::event::{EventSink, NoticeLevel};
use prometheus_protocol::extension::Extension;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::connection::{Connection, PluginNotice};
use crate::error::PluginError;
use crate::plugin::{PluginExtension, PluginInfo};
use crate::wire::{self, HostInfo, InitializeParams, InitializeResult};

/// Step types the executor implements itself.
pub const BUILTIN_TOOLS: &[&str] = &["read", "shell", "edit", "write", "finish", "logs", "stop"];

/// Predicates `prometheus-expect` implements itself (the named fields of `Expect`).
pub const BUILTIN_PREDICATES: &[&str] = &[
    "exit",
    "exit_nonzero",
    "contains",
    "not_contains",
    "matches",
    "tests",
    "applied",
    "file_exists",
    "max_lines_changed",
];

/// Per-method time limits. A plugin that misses one is disabled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timeouts {
    /// `initialize`.
    pub handshake: Duration,
    /// `before_chain` and `check_predicate`.
    pub hook: Duration,
    /// `run_tool` (a step's `timeout_secs` arg may raise it).
    pub tool: Duration,
    /// `run_command`.
    pub command: Duration,
    /// How long `shutdown` waits for a plugin to exit before killing it.
    pub shutdown: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(10),
            hook: Duration::from_secs(10),
            tool: Duration::from_secs(300),
            command: Duration::from_secs(120),
            shutdown: Duration::from_secs(3),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HostOptions {
    pub timeouts: Timeouts,
    /// Where plugin stderr and logs go. Default `<ws>/.prometheus/logs/plugins`.
    pub log_dir: Option<PathBuf>,
    /// Per-plugin settings sent as `config` in `initialize`, keyed by plugin name.
    pub settings: BTreeMap<String, Value>,
    /// Tool names plugins may not register. Default: `BUILTIN_TOOLS`.
    pub reserved_tools: Vec<String>,
    /// Predicate names plugins may not register. Default: `BUILTIN_PREDICATES`.
    pub reserved_predicates: Vec<String>,
    /// Slash commands plugins may not register (the CLI's own). Default: none.
    pub reserved_commands: Vec<String>,
}

impl Default for HostOptions {
    fn default() -> Self {
        let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
        Self {
            timeouts: Timeouts::default(),
            log_dir: None,
            settings: BTreeMap::new(),
            reserved_tools: own(BUILTIN_TOOLS),
            reserved_predicates: own(BUILTIN_PREDICATES),
            reserved_commands: Vec::new(),
        }
    }
}

/// The set of running plugins.
pub struct PluginHost {
    plugins: Vec<Arc<PluginExtension>>,
    failed: Vec<(String, String)>,
    notices_tx: mpsc::UnboundedSender<PluginNotice>,
    notices_rx: Mutex<Option<mpsc::UnboundedReceiver<PluginNotice>>>,
}

impl std::fmt::Debug for PluginHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginHost")
            .field("plugins", &self.plugins)
            .field("failed", &self.failed)
            .finish()
    }
}

impl PluginHost {
    /// A host with no plugins.
    pub fn empty() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            plugins: Vec::new(),
            failed: Vec::new(),
            notices_tx: tx,
            notices_rx: Mutex::new(Some(rx)),
        }
    }

    /// Start the enabled plugins of `config.plugins` with default options.
    pub async fn from_config(config: &Config, workspace: &Path) -> Self {
        Self::start(&config.plugins, workspace, HostOptions::default()).await
    }

    /// Start every enabled plugin (concurrently) and handshake with it.
    ///
    /// Never fails as a whole: a plugin that cannot start, fails its
    /// handshake or speaks another protocol version is left out with a
    /// warning notice. Names that clash with built-ins or with an earlier
    /// plugin (config order wins) are dropped with a warning.
    pub async fn start(plugins: &[PluginConfig], workspace: &Path, opts: HostOptions) -> Self {
        let mut host = Self::empty();
        let log_dir = opts
            .log_dir
            .clone()
            .unwrap_or_else(|| workspace.join(".prometheus").join("logs").join("plugins"));
        let mut names = HashSet::new();
        let mut starting = Vec::new();
        for cfg in plugins.iter().filter(|p| p.enabled) {
            if !names.insert(cfg.name.clone()) {
                host.notice(
                    &cfg.name,
                    NoticeLevel::Warn,
                    "a plugin with this name is already configured; this one is ignored".into(),
                );
                continue;
            }
            let settings = opts
                .settings
                .get(&cfg.name)
                .cloned()
                .unwrap_or_else(|| json!({}));
            let task = tokio::spawn(start_one(
                cfg.clone(),
                workspace.to_path_buf(),
                log_dir.clone(),
                settings,
                opts.timeouts,
                host.notices_tx.clone(),
            ));
            starting.push((cfg.name.clone(), task));
        }

        let mut taken = Taken::new(&opts);
        for (name, task) in starting {
            let result = task.await.unwrap_or_else(|e| {
                Err(PluginError::Spawn {
                    plugin: name.clone(),
                    reason: format!("startup task failed: {e}"),
                })
            });
            match result {
                Ok((info, conn, problems)) => {
                    for p in problems {
                        host.notice(&name, NoticeLevel::Warn, p);
                    }
                    let info =
                        taken.claim(info, &mut |msg| host.notice(&name, NoticeLevel::Warn, msg));
                    host.plugins.push(Arc::new(PluginExtension::new(
                        info,
                        conn,
                        opts.timeouts,
                        workspace,
                    )));
                }
                Err(e) => {
                    let log = log_dir.join(format!("{name}.log"));
                    host.notice(
                        &name,
                        NoticeLevel::Warn,
                        format!("not loaded: {e} (log: {})", log.display()),
                    );
                    host.failed.push((name, e.to_string()));
                }
            }
        }
        host
    }

    fn notice(&self, plugin: &str, level: NoticeLevel, message: String) {
        if level == NoticeLevel::Warn {
            tracing::warn!(plugin, "{message}");
        }
        let _ = self.notices_tx.send(PluginNotice {
            plugin: plugin.into(),
            level,
            message,
        });
    }

    /// Every loaded plugin as an extension, in config order.
    pub fn extensions(&self) -> Vec<Arc<dyn Extension>> {
        self.plugins
            .iter()
            .map(|p| p.clone() as Arc<dyn Extension>)
            .collect()
    }

    /// Loaded plugins with their concrete type (handshake info, liveness).
    pub fn plugins(&self) -> &[Arc<PluginExtension>] {
        &self.plugins
    }

    pub fn get(&self, name: &str) -> Option<&Arc<PluginExtension>> {
        self.plugins.iter().find(|p| p.info().name == name)
    }

    /// Plugins that never started, with the reason.
    pub fn failed(&self) -> &[(String, String)] {
        &self.failed
    }

    /// The stream of plugin notices and host warnings (crashes, hangs,
    /// clashes). Can be taken once; notices queue up until it is.
    pub fn take_notices(&self) -> Option<mpsc::UnboundedReceiver<PluginNotice>> {
        self.notices_rx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// Forward every notice to `sink` as an `Event::Notice`. Uses
    /// `take_notices`, so returns `None` if they were already taken.
    pub fn forward_notices(&self, sink: Arc<dyn EventSink>) -> Option<JoinHandle<()>> {
        let mut rx = self.take_notices()?;
        Some(tokio::spawn(async move {
            while let Some(n) = rx.recv().await {
                sink.emit(n.to_event());
            }
        }))
    }

    /// Ask every plugin to shut down, wait briefly, then kill stragglers.
    pub async fn shutdown(&self) {
        let tasks: Vec<_> = self
            .plugins
            .iter()
            .map(|p| {
                let p = p.clone();
                tokio::spawn(async move { p.shutdown().await })
            })
            .collect();
        for t in tasks {
            let _ = t.await;
        }
    }
}

impl Drop for PluginHost {
    fn drop(&mut self) {
        for p in &self.plugins {
            p.kill();
        }
    }
}

async fn start_one(
    cfg: PluginConfig,
    workspace: PathBuf,
    log_dir: PathBuf,
    settings: Value,
    timeouts: Timeouts,
    notices: mpsc::UnboundedSender<PluginNotice>,
) -> Result<(PluginInfo, Arc<Connection>, Vec<String>), PluginError> {
    let conn = Connection::spawn(&cfg, &workspace, &log_dir, notices)?;
    conn.set_quiet(true);
    let params = InitializeParams {
        protocol: wire::PROTOCOL_VERSION,
        workspace: &workspace,
        config: &settings,
        host: HostInfo {
            name: "prometheus",
            version: env!("CARGO_PKG_VERSION"),
        },
    };
    let fail = |conn: &Connection, e: PluginError| {
        conn.disable(e.to_string());
        Err(e)
    };
    let params = serde_json::to_value(&params).unwrap_or(Value::Null);
    let raw = match conn.request("initialize", params, timeouts.handshake).await {
        Ok(v) => v,
        Err(e) => return fail(&conn, e),
    };
    let result: InitializeResult = match serde_json::from_value(raw) {
        Ok(r) => r,
        Err(e) => {
            let e = PluginError::Protocol {
                plugin: cfg.name.clone(),
                method: "initialize".into(),
                detail: e.to_string(),
            };
            return fail(&conn, e);
        }
    };
    if let Some(v) = result.protocol.filter(|v| *v != wire::PROTOCOL_VERSION) {
        let detail = format!(
            "speaks protocol {v}; this host speaks {}",
            wire::PROTOCOL_VERSION
        );
        return fail(
            &conn,
            PluginError::Protocol {
                plugin: cfg.name.clone(),
                method: "initialize".into(),
                detail,
            },
        );
    }
    conn.set_quiet(false);
    let (info, problems) = PluginInfo::from_result(&cfg.name, result);
    Ok((info, conn, problems))
}

/// Names already claimed, by built-ins or by earlier plugins.
struct Taken {
    tools: HashMap<String, String>,
    predicates: HashMap<String, String>,
    commands: HashMap<String, String>,
}

const BUILTIN: &str = "\u{0}builtin";

impl Taken {
    fn new(opts: &HostOptions) -> Self {
        let builtin = |v: &[String]| v.iter().map(|n| (n.clone(), BUILTIN.to_string())).collect();
        Self {
            tools: builtin(&opts.reserved_tools),
            predicates: builtin(&opts.reserved_predicates),
            commands: builtin(&opts.reserved_commands),
        }
    }

    fn claim(&mut self, mut info: PluginInfo, warn: &mut dyn FnMut(String)) -> PluginInfo {
        let owner = info.name.clone();
        info.tools
            .retain(|t| claim_one(&mut self.tools, "tool", &t.name, &owner, warn));
        info.predicates
            .retain(|p| claim_one(&mut self.predicates, "predicate", &p.name, &owner, warn));
        info.commands
            .retain(|(c, _)| claim_one(&mut self.commands, "command", c, &owner, warn));
        info
    }
}

fn claim_one(
    taken: &mut HashMap<String, String>,
    what: &str,
    name: &str,
    owner: &str,
    warn: &mut dyn FnMut(String),
) -> bool {
    if !valid_name(name) {
        warn(format!(
            "{what} `{name}` has an invalid name (use letters, digits, `_`, `-`, `.`); ignored"
        ));
        return false;
    }
    match taken.get(name) {
        Some(other) if other == BUILTIN => {
            warn(format!(
                "{what} `{name}` clashes with a built-in {what}; ignored"
            ));
            false
        }
        Some(other) => {
            warn(format!(
                "{what} `{name}` is already provided by plugin {other}; ignored"
            ));
            false
        }
        None => {
            taken.insert(name.to_string(), owner.to_string());
            true
        }
    }
}

/// Letters, digits, `_`, `-`, `.`; must start with a letter or `_`.
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c))
}

/// Check a full extension set (in-process extensions and plugins together)
/// for tool, predicate and command names that clash with built-ins or with
/// each other. Returns one message per clash; empty means all clear.
pub fn find_name_clashes(extensions: &[Arc<dyn Extension>]) -> Vec<String> {
    let mut out = Vec::new();
    let mut taken = Taken::new(&HostOptions::default());
    for ext in extensions {
        let info = PluginInfo {
            name: ext.name().to_string(),
            tools: ext.tools(),
            predicates: ext.predicates(),
            commands: ext
                .commands()
                .into_iter()
                .map(|c| (c, String::new()))
                .collect(),
            ..PluginInfo::default()
        };
        let name = info.name.clone();
        taken.claim(info, &mut |m| out.push(format!("{name}: {m}")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus_protocol::extension::{PredicateSpec, ToolSpec};
    use prometheus_protocol::side_effect::SideEffect;

    struct Fake(&'static str, Vec<&'static str>, Vec<&'static str>);
    #[async_trait::async_trait]
    impl Extension for Fake {
        fn name(&self) -> &str {
            self.0
        }
        fn tools(&self) -> Vec<ToolSpec> {
            self.1
                .iter()
                .map(|n| ToolSpec {
                    name: n.to_string(),
                    description: String::new(),
                    args_schema: Value::Null,
                    side_effect: SideEffect::ReadOnly,
                    observe: false,
                })
                .collect()
        }
        fn predicates(&self) -> Vec<PredicateSpec> {
            self.2
                .iter()
                .map(|n| PredicateSpec {
                    name: n.to_string(),
                    description: String::new(),
                    applies_to: vec![],
                })
                .collect()
        }
    }

    #[test]
    fn names() {
        assert!(valid_name("json_valid"));
        assert!(valid_name("http.get"));
        assert!(!valid_name("1x"));
        assert!(!valid_name("a b"));
        assert!(!valid_name(""));
    }

    #[test]
    fn clashes_are_found() {
        let exts: Vec<Arc<dyn Extension>> = vec![
            Arc::new(Fake("a", vec!["lint", "read"], vec!["json_valid"])),
            Arc::new(Fake("b", vec!["lint"], vec!["exit", "json_valid", "ok"])),
        ];
        let c = find_name_clashes(&exts);
        assert_eq!(c.len(), 4, "{c:?}");
        assert!(
            c.iter()
                .any(|m| m.contains("`read` clashes with a built-in"))
        );
        assert!(
            c.iter()
                .any(|m| m.starts_with("b:") && m.contains("already provided by plugin a"))
        );
    }
}
