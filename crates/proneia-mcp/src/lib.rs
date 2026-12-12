//! MCP connectors: Model Context Protocol servers whose tools the agent can
//! call as steps.
//!
//! Servers are listed in `.mcp.json` files ([`config`]): the project's
//! `<ws>/.mcp.json` (the file Claude Code and other MCP clients read) and the
//! user's `~/.proneia/mcp.json`. [`McpHub::connect`] starts every enabled
//! server (a stdio child process or a streamable HTTP endpoint), and the hub
//! is one [`Extension`]: each server tool becomes a step `<server>.<tool>`
//! whose `arguments` object goes to `tools/call`. Tools the server marks
//! read-only (or listed in `readOnly`) run freely; the others act outside
//! the workspace and are classed irreversible. `/mcp` lists, adds and
//! removes connectors.

pub mod client;
pub mod config;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use proneia_protocol::extension::{Extension, ToolOutput, ToolSpec};
use proneia_protocol::model::Image;
use proneia_protocol::side_effect::SideEffect;
use serde_json::{Map, Value, json};

use client::Client;
use config::{Scope, ServerConfig, ServerEntry, Transport};

/// The slash command, `/mcp`.
pub const COMMAND: &str = "mcp";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const CALL_TIMEOUT_SECS: u64 = 300;
/// Step fields that belong to the harness, not to the tool.
const STEP_KEYS: &[&str] = &["timeout_secs"];

const HELP: &str = "Commands:
  /mcp                                   list connectors and their status
  /mcp tools <name>                      list a connector's tools
  /mcp add <name> <command> [args...]    add a local (stdio) server to .mcp.json
  /mcp add <name> --url <url>            add a remote (streamable HTTP) server
      before the command: -g  save to ~/.proneia/mcp.json for every project
                          --env KEY=VALUE   --header \"Name: value\"   --read-only <tool|*>
  /mcp remove|enable|disable <name>
Example: /mcp add fs npx -y @modelcontextprotocol/server-filesystem .
Values may use ${VAR} for environment variables. Changes apply the next time Proneia starts.";

/// One tool of a connected server.
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    /// The step name, `<server>.<tool>`.
    pub step: String,
    /// The tool's name on its server.
    pub name: String,
    pub description: String,
    pub schema: Value,
    pub read_only: bool,
}

enum State {
    NotStarted,
    Disabled,
    Failed(String),
    Ready(Ready),
}

struct Ready {
    client: Arc<Client>,
    tools: Vec<McpTool>,
    instructions: Option<String>,
    server: String,
}

struct Server {
    entry: ServerEntry,
    state: State,
}

/// The configured MCP servers, offered to the agent as one extension.
pub struct McpHub {
    home: Option<PathBuf>,
    workspace: PathBuf,
    servers: Vec<Server>,
    warnings: Vec<String>,
}

impl McpHub {
    /// Start every enabled server concurrently. Never fails as a whole: a
    /// server that does not connect is kept with its error ([`Self::problems`]).
    pub async fn connect(home: Option<PathBuf>, workspace: &Path) -> Self {
        let (entries, warnings) = config::load(home.as_deref(), workspace);
        let tasks: Vec<_> = entries
            .into_iter()
            .map(|entry| {
                let ws = workspace.to_path_buf();
                tokio::spawn(async move {
                    let state = if entry.config.disabled {
                        State::Disabled
                    } else {
                        start(&entry, &ws).await
                    };
                    Server { entry, state }
                })
            })
            .collect();
        let mut servers = Vec::new();
        for t in tasks {
            if let Ok(s) = t.await {
                servers.push(s);
            }
        }
        Self {
            home,
            workspace: workspace.to_path_buf(),
            servers,
            warnings,
        }
    }

    /// The configured servers without starting any (for editing the config).
    pub fn offline(home: Option<PathBuf>, workspace: &Path) -> Self {
        let (entries, warnings) = config::load(home.as_deref(), workspace);
        let servers = entries
            .into_iter()
            .map(|entry| {
                let state = if entry.config.disabled {
                    State::Disabled
                } else {
                    State::NotStarted
                };
                Server { entry, state }
            })
            .collect();
        Self {
            home,
            workspace: workspace.to_path_buf(),
            servers,
            warnings,
        }
    }

    /// Unreadable config files and servers that did not connect.
    pub fn problems(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .warnings
            .iter()
            .map(|w| format!("MCP config: {w}"))
            .collect();
        for s in &self.servers {
            if let State::Failed(why) = &s.state {
                out.push(format!(
                    "MCP server `{}` did not connect: {why}",
                    s.entry.name
                ));
            }
        }
        out
    }

    /// Names of the configured servers that are not disabled.
    pub fn configured(&self) -> Vec<&str> {
        self.servers
            .iter()
            .filter(|s| !matches!(s.state, State::Disabled))
            .map(|s| s.entry.name.as_str())
            .collect()
    }

    /// Names of the servers that connected.
    pub fn connected(&self) -> Vec<&str> {
        self.ready().map(|(s, _)| s.entry.name.as_str()).collect()
    }

    pub fn tool_list(&self) -> Vec<&McpTool> {
        self.ready().flat_map(|(_, r)| r.tools.iter()).collect()
    }

    fn ready(&self) -> impl Iterator<Item = (&Server, &Ready)> {
        self.servers.iter().filter_map(|s| match &s.state {
            State::Ready(r) => Some((s, r)),
            _ => None,
        })
    }

    fn find(&self, step: &str) -> Option<(&Server, &Ready, &McpTool)> {
        self.ready()
            .find_map(|(s, r)| r.tools.iter().find(|t| t.step == step).map(|t| (s, r, t)))
    }

    /// Stop every server.
    pub async fn shutdown(&self) {
        let closing = self.ready().map(|(_, r)| r.client.close());
        futures::future::join_all(closing).await;
    }

    /// Run `/mcp <args>`.
    pub async fn command(&self, args: &str) -> Result<String> {
        self.command_words(&split_args(args)).await
    }

    /// Run `/mcp` with the arguments already split.
    pub async fn command_words(&self, words: &[String]) -> Result<String> {
        let rest = words.get(1..).unwrap_or(&[]);
        match words.first().map(String::as_str) {
            None | Some("list" | "ls" | "status") => Ok(self.panel()),
            Some("tools") => self.tools_panel(rest),
            Some("add") => self.add(rest).await,
            Some("remove" | "rm") => self.edit_entry(rest, Edit::Remove),
            Some("enable") => self.edit_entry(rest, Edit::Enable),
            Some("disable") => self.edit_entry(rest, Edit::Disable),
            Some("help" | "-h" | "--help") => Ok(HELP.to_string()),
            Some(other) => bail!("unknown /mcp command `{other}`.\n\n{HELP}"),
        }
    }

    fn panel(&self) -> String {
        if self.servers.is_empty() {
            return format!("No MCP connectors yet.\n\n{HELP}");
        }
        let w = self
            .servers
            .iter()
            .map(|s| s.entry.name.len())
            .max()
            .unwrap_or(0);
        let mut out = String::from("MCP connectors\n\n");
        for s in &self.servers {
            let mark = match &s.state {
                State::Ready(_) => "●",
                State::Disabled => "○",
                State::Failed(_) => "✕",
                State::NotStarted => "◌",
            };
            out.push_str(&format!(
                "{mark} {:<w$}  {}\n",
                s.entry.name,
                status_text(&s.state)
            ));
            out.push_str(&format!(
                "  {:<w$}  {} · {}\n",
                "",
                s.entry.config.summary(),
                scope_label(s.entry.scope)
            ));
        }
        out.push('\n');
        out.push_str(HELP);
        out
    }

    fn tools_panel(&self, words: &[String]) -> Result<String> {
        let name = words
            .first()
            .context("give the connector's name: /mcp tools <name>")?;
        let server = self
            .servers
            .iter()
            .find(|s| &s.entry.name == name)
            .with_context(|| format!("no MCP connector named `{name}`"))?;
        let State::Ready(r) = &server.state else {
            return Ok(format!("`{name}`: {}", status_text(&server.state)));
        };
        if r.tools.is_empty() {
            return Ok(format!("`{name}` is connected but offers no tools."));
        }
        let mut out = format!("{} tools from `{name}` ({})\n\n", r.tools.len(), r.server);
        for t in &r.tools {
            let ro = if t.read_only { "  [read-only]" } else { "" };
            out.push_str(&format!("{}{ro}\n", t.step));
            let d = clip(&t.description, 160);
            if !d.is_empty() {
                out.push_str(&format!("    {d}\n"));
            }
        }
        Ok(out)
    }

    fn file_for(&self, scope: Scope) -> Result<PathBuf> {
        match scope {
            Scope::Project => Ok(config::project_file(&self.workspace)),
            Scope::User => self
                .home
                .as_deref()
                .map(config::user_file)
                .context("no home directory for user connectors"),
        }
    }

    async fn add(&self, words: &[String]) -> Result<String> {
        let spec = parse_add(words)?;
        let path = self.file_for(spec.scope)?;
        let mut file = config::read_file(&path)?;
        if file.servers.contains_key(&spec.name) {
            bail!(
                "`{}` is already in {}; /mcp remove {} first",
                spec.name,
                path.display(),
                spec.name
            );
        }
        file.servers.insert(spec.name.clone(), spec.config.clone());
        config::write_file(&path, &file)?;
        let mut msg = format!(
            "Added `{}` to {} ({}).",
            spec.name,
            path.display(),
            spec.config.summary()
        );
        if spec.check {
            let entry = ServerEntry {
                name: spec.name.clone(),
                scope: spec.scope,
                config: spec.config,
            };
            match start(&entry, &self.workspace).await {
                State::Ready(r) => {
                    msg.push_str(&format!("\nIt connects and offers {}.", plural(r.tools.len(), "tool")));
                    r.client.close().await;
                }
                State::Failed(why) => msg.push_str(&format!(
                    "\nIt did not connect: {why}\nFix the entry in the file, or /mcp remove {} and add it again.",
                    spec.name
                )),
                _ => {}
            }
        }
        msg.push_str("\nRestart Proneia to give the agent its tools.");
        Ok(msg)
    }

    fn edit_entry(&self, words: &[String], edit: Edit) -> Result<String> {
        let mut user_first = false;
        let mut name: Option<&String> = None;
        for w in words {
            match w.as_str() {
                "-g" | "--global" | "--user" => user_first = true,
                _ if name.is_none() => name = Some(w),
                _ => bail!("too many arguments; give one connector name"),
            }
        }
        let name = name.context("give the connector's name, e.g. /mcp remove github")?;
        let mut scopes = vec![Scope::Project, Scope::User];
        if user_first {
            scopes.reverse();
        }
        for scope in scopes {
            let Ok(path) = self.file_for(scope) else {
                continue;
            };
            let mut file = config::read_file(&path)?;
            if !file.servers.contains_key(name) {
                continue;
            }
            let what = match edit {
                Edit::Remove => {
                    file.servers.remove(name);
                    "Removed"
                }
                Edit::Enable | Edit::Disable => {
                    if let Some(c) = file.servers.get_mut(name) {
                        c.disabled = matches!(edit, Edit::Disable);
                    }
                    if matches!(edit, Edit::Disable) {
                        "Disabled"
                    } else {
                        "Enabled"
                    }
                }
            };
            config::write_file(&path, &file)?;
            return Ok(format!(
                "{what} `{name}` in {}. Restart Proneia to apply it.",
                path.display()
            ));
        }
        bail!("no MCP connector named `{name}`")
    }
}

#[derive(Clone, Copy)]
enum Edit {
    Remove,
    Enable,
    Disable,
}

fn log_file(workspace: &Path, name: &str) -> PathBuf {
    workspace
        .join(".proneia")
        .join("logs")
        .join("mcp")
        .join(format!("{}.log", file_safe(name)))
}

async fn start(entry: &ServerEntry, workspace: &Path) -> State {
    let log = log_file(workspace, &entry.name);
    match client::open(&entry.name, &entry.config, workspace, &log, STARTUP_TIMEOUT).await {
        Ok(s) => State::Ready(Ready {
            tools: tools_of(&entry.name, &s.tools, &entry.config.read_only),
            client: Arc::new(s.client),
            instructions: s.instructions,
            server: s.server,
        }),
        Err(e) => {
            let stdio = matches!(entry.config.transport(), Ok(Transport::Stdio { .. }));
            let rel = format!(".proneia/logs/mcp/{}.log", file_safe(&entry.name));
            State::Failed(if stdio {
                format!("{e:#} (log: {rel})")
            } else {
                format!("{e:#}")
            })
        }
    }
}

fn status_text(state: &State) -> String {
    match state {
        State::Ready(r) => format!("connected · {}", plural(r.tools.len(), "tool")),
        State::Disabled => "disabled".into(),
        State::Failed(why) => format!("failed: {}", clip(why, 200)),
        State::NotStarted => "not connected".into(),
    }
}

fn scope_label(scope: Scope) -> &'static str {
    match scope {
        Scope::Project => "project (.mcp.json)",
        Scope::User => "user (~/.proneia/mcp.json)",
    }
}

fn plural(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

/// Letters, digits, `_` and `-`; anything else becomes `_`.
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn step_prefix(server: &str) -> String {
    let s = sanitize(server);
    match s.chars().next() {
        None => "mcp".into(),
        Some(c) if c.is_ascii_alphabetic() || c == '_' => s,
        Some(_) => format!("_{s}"),
    }
}

pub(crate) fn file_safe(name: &str) -> String {
    sanitize(name)
}

/// Whitespace collapsed, cut to `max` characters with an ellipsis.
pub(crate) fn clip(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let mut t: String = flat.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

fn tools_of(server: &str, raw: &[Value], read_only_cfg: &[String]) -> Vec<McpTool> {
    let prefix = step_prefix(server);
    let mut seen = HashSet::new();
    raw.iter()
        .filter_map(|t| {
            let name = t.get("name")?.as_str()?.to_string();
            let step = format!("{prefix}.{}", sanitize(&name));
            if !seen.insert(step.clone()) {
                return None;
            }
            let description = t
                .get("description")
                .and_then(Value::as_str)
                .or_else(|| t.pointer("/annotations/title").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            let schema = t
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}));
            let hint = t
                .pointer("/annotations/readOnlyHint")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let read_only = hint || read_only_cfg.iter().any(|r| r == "*" || *r == name);
            Some(McpTool {
                step,
                name,
                description,
                schema,
                read_only,
            })
        })
        .collect()
}

/// `query: string, limit?: integer` from a JSON schema.
fn signature(schema: &Value) -> String {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return String::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut names: Vec<&String> = props.keys().collect();
    names.sort_by_key(|n| !required.contains(&n.as_str()));
    let parts: Vec<String> = names
        .iter()
        .map(|n| {
            let opt = if required.contains(&n.as_str()) {
                ""
            } else {
                "?"
            };
            format!("{n}{opt}: {}", type_of(&props[n.as_str()]))
        })
        .collect();
    clip(&parts.join(", "), 300)
}

fn type_of(v: &Value) -> String {
    if let Some(e) = v.get("enum").and_then(Value::as_array) {
        return e
            .iter()
            .take(6)
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("|");
    }
    match v.get("type") {
        Some(Value::String(t)) if t == "array" => {
            format!(
                "{}[]",
                v.get("items").map_or_else(|| "any".to_string(), type_of)
            )
        }
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(ts)) => ts
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("|"),
        _ => "any".into(),
    }
}

fn tool_spec(t: &McpTool) -> ToolSpec {
    let desc = clip(&t.description, 220);
    let mut description = if desc.is_empty() {
        format!("MCP tool `{}`.", t.name)
    } else {
        desc
    };
    description.push_str(&format!(" arguments: {{{}}}", signature(&t.schema)));
    let required = t
        .schema
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    ToolSpec {
        name: t.step.clone(),
        description,
        args_schema: json!({
            "type": "object",
            "properties": {"arguments": {"type": "object"}},
            "required": if required { json!(["arguments"]) } else { json!([]) },
        }),
        side_effect: if t.read_only {
            SideEffect::ReadOnly
        } else {
            SideEffect::Irreversible
        },
        observe: true,
    }
}

/// The tool's arguments: the step's `arguments` object, or else its other
/// fields.
fn call_arguments(args: &Map<String, Value>) -> Result<Value> {
    match args.get("arguments") {
        Some(Value::Object(m)) => Ok(Value::Object(m.clone())),
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(v @ Value::Object(_)) => Ok(v),
            _ => bail!("`arguments` must be a JSON object"),
        },
        Some(Value::Null) | None => Ok(Value::Object(
            args.iter()
                .filter(|(k, _)| k.as_str() != "arguments" && !STEP_KEYS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )),
        Some(_) => bail!("`arguments` must be a JSON object"),
    }
}

/// A `tools/call` result as step output: text parts joined, images passed
/// on, exit code 1 when the tool reports an error.
fn render_result(result: &Value) -> ToolOutput {
    let mut text: Vec<String> = Vec::new();
    let mut images = Vec::new();
    let parts = result
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for c in &parts {
        let s = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("");
        match s("type") {
            "text" => text.push(s("text").to_string()),
            "image" => {
                let mime = s("mimeType");
                let img =
                    serde_json::from_value::<Image>(json!({"media_type": mime, "data": s("data")}));
                if let Ok(img) = img {
                    images.push(img);
                }
                text.push(format!("[image {mime}]"));
            }
            "resource" => {
                let r = c.get("resource").cloned().unwrap_or(Value::Null);
                let uri = r.get("uri").and_then(Value::as_str).unwrap_or("");
                match r.get("text").and_then(Value::as_str) {
                    Some(t) => text.push(format!("[resource {uri}]\n{t}")),
                    None => text.push(format!("[resource {uri}]")),
                }
            }
            "resource_link" => text.push(format!("[link {} {}]", s("name"), s("uri"))),
            "audio" => text.push("[audio omitted]".into()),
            _ => text.push(c.to_string()),
        }
    }
    if text.is_empty()
        && let Some(sc) = result.get("structuredContent")
    {
        text.push(serde_json::to_string_pretty(sc).unwrap_or_default());
    }
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut output = text.join("\n");
    if output.is_empty() {
        output = if is_error {
            "the tool reported an error".into()
        } else {
            "(no output)".into()
        };
    } else if is_error {
        output = format!("error: {output}");
    }
    ToolOutput {
        output,
        exit_code: Some(if is_error { 1 } else { 0 }),
        images,
    }
}

struct AddSpec {
    name: String,
    scope: Scope,
    config: ServerConfig,
    check: bool,
}

/// `[-g] [--env K=V] [--header "N: v"] [--read-only t] <name> (<command> [args...] | --url <url>)`.
/// Options go before the command; everything after it is its arguments.
fn parse_add(words: &[String]) -> Result<AddSpec> {
    let mut scope = Scope::Project;
    let mut check = true;
    let mut name: Option<String> = None;
    let mut cfg = ServerConfig::default();
    let mut it = words.iter();
    while let Some(w) = it.next() {
        if cfg.command.is_some() {
            cfg.args.push(w.clone());
            continue;
        }
        match w.as_str() {
            "-g" | "--global" | "--user" => scope = Scope::User,
            "--no-check" => check = false,
            "--url" => cfg.url = Some(it.next().context("--url needs a URL")?.clone()),
            "--env" | "-e" => {
                let kv = it.next().context("--env needs KEY=VALUE")?;
                let (k, v) = kv.split_once('=').context("--env needs KEY=VALUE")?;
                cfg.env.insert(k.trim().to_string(), v.to_string());
            }
            "--header" | "-H" => {
                let kv = it.next().context("--header needs \"Name: value\"")?;
                let (k, v) = kv
                    .split_once(':')
                    .or_else(|| kv.split_once('='))
                    .context("--header needs \"Name: value\"")?;
                cfg.headers
                    .insert(k.trim().to_string(), v.trim().to_string());
            }
            "--read-only" => cfg.read_only.push(
                it.next()
                    .context("--read-only needs a tool name or *")?
                    .clone(),
            ),
            "--timeout" => {
                let n = it.next().context("--timeout needs seconds")?;
                cfg.timeout_secs = Some(
                    n.parse()
                        .with_context(|| format!("`{n}` is not a number of seconds"))?,
                );
            }
            "--" => {}
            _ if w.starts_with('-') => bail!("unknown option `{w}`.\n\n{HELP}"),
            _ if name.is_none() => name = Some(w.clone()),
            _ => {
                if cfg.url.is_some() {
                    bail!("give either a command or --url, not both");
                }
                cfg.command = Some(w.clone());
            }
        }
    }
    let name = name.with_context(|| format!("give the connector a name.\n\n{HELP}"))?;
    if !config::valid_server_name(&name) {
        bail!("`{name}` is not a valid connector name (letters, digits, - and _)");
    }
    if cfg.command.is_some() && cfg.url.is_some() {
        bail!("give either a command or --url, not both");
    }
    if cfg.command.is_none() && cfg.url.is_none() {
        bail!("give the command that starts the server, or --url <url>.\n\n{HELP}");
    }
    if cfg.url.is_some() {
        cfg.kind = Some("http".into());
    }
    Ok(AddSpec {
        name,
        scope,
        config: cfg,
        check,
    })
}

/// Split on whitespace, keeping `"..."` and `'...'` together. Backslashes
/// are literal, so Windows paths survive.
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut quoted = false;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                quoted = true;
            }
            None if c.is_whitespace() => {
                if quoted || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    quoted = false;
                }
            }
            None => cur.push(c),
        }
    }
    if quoted || !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[async_trait]
impl Extension for McpHub {
    fn name(&self) -> &str {
        "mcp"
    }

    fn system_prompt(&self) -> Option<String> {
        let first = self.tool_list().first().map(|t| t.step.clone())?;
        let mut out = String::from("MCP connectors:\n");
        out.push_str(&format!(
            "- Steps named `<server>.<tool>` call a tool on a connected MCP server. Put the tool's arguments in one `arguments` object: `{{\"id\": \"s1\", \"do\": \"{first}\", \"arguments\": {{...}}}}`.\n"
        ));
        out.push_str(
            "- The result comes back to you with exit code 0, or 1 when the tool reports an error, so `{\"exit\": 0}` checks that the call worked.\n",
        );
        out.push_str(
            "- Tools that are not read-only act on systems outside the workspace that restoring files cannot undo: send each such step as a chain of its own.\n",
        );
        for (s, r) in self.ready() {
            if let Some(i) = &r.instructions {
                out.push_str(&format!(
                    "- About the `{}` server: {}\n",
                    s.entry.name,
                    clip(i, 1500)
                ));
            }
        }
        Some(out)
    }

    fn tools(&self) -> Vec<ToolSpec> {
        self.tool_list().into_iter().map(tool_spec).collect()
    }

    fn commands(&self) -> Vec<String> {
        vec![COMMAND.to_string()]
    }

    fn rewrites_chains(&self) -> bool {
        false
    }

    async fn run_tool(
        &self,
        tool: &str,
        args: &Map<String, Value>,
        _workspace: &Path,
    ) -> anyhow::Result<ToolOutput> {
        let (server, ready, t) = self
            .find(tool)
            .with_context(|| format!("no connected MCP server offers `{tool}`"))?;
        let arguments = call_arguments(args)?;
        let timeout = Duration::from_secs(
            server
                .entry
                .config
                .timeout_secs
                .unwrap_or(CALL_TIMEOUT_SECS)
                .max(1),
        );
        let result = ready
            .client
            .request(
                "tools/call",
                json!({"name": t.name, "arguments": arguments}),
                timeout,
            )
            .await
            .with_context(|| format!("MCP server `{}`", server.entry.name))?;
        Ok(render_result(&result))
    }

    async fn run_command(&self, name: &str, args: &str) -> anyhow::Result<String> {
        if name != COMMAND {
            bail!("extension mcp has no command {name}");
        }
        self.command(args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_args() {
        assert_eq!(
            split_args(r#"add gh --header "Authorization: Bearer x" npx -y 'a b' C:\x\y"#),
            vec![
                "add",
                "gh",
                "--header",
                "Authorization: Bearer x",
                "npx",
                "-y",
                "a b",
                r"C:\x\y"
            ]
        );
        assert_eq!(split_args(r#"x """#), vec!["x", ""]);
    }

    #[test]
    fn parses_add() {
        let a = parse_add(&split_args("fs -e KEY=v npx -y pkg --flag .")).unwrap();
        assert_eq!(a.name, "fs");
        assert_eq!(a.scope, Scope::Project);
        assert_eq!(a.config.command.as_deref(), Some("npx"));
        assert_eq!(a.config.args, vec!["-y", "pkg", "--flag", "."]);
        assert_eq!(a.config.env["KEY"], "v");
        let b = parse_add(&split_args(
            r#"-g docs --url https://x/mcp -H "Authorization: Bearer t""#,
        ))
        .unwrap();
        assert_eq!(b.scope, Scope::User);
        assert_eq!(b.config.kind.as_deref(), Some("http"));
        assert_eq!(b.config.headers["Authorization"], "Bearer t");
        assert!(parse_add(&split_args("'bad name' x")).is_err());
        assert!(parse_add(&split_args("only")).is_err());
        assert!(parse_add(&split_args("x --url u cmd")).is_err());
    }

    #[test]
    fn tools_get_step_names_and_side_effects() {
        let raw = vec![
            json!({"name": "search-repos", "description": "Search\n  repos.",
                   "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}, "limit": {"type": "integer"}}, "required": ["query"]},
                   "annotations": {"readOnlyHint": true}}),
            json!({"name": "create.issue"}),
            json!({"name": "create.issue"}),
            json!({"name": "delete"}),
        ];
        let tools = tools_of("my gh", &raw, &["delete".into()]);
        let steps: Vec<_> = tools.iter().map(|t| t.step.as_str()).collect();
        assert_eq!(
            steps,
            vec!["my_gh.search-repos", "my_gh.create_issue", "my_gh.delete"]
        );
        assert!(tools[0].read_only && !tools[1].read_only && tools[2].read_only);
        let spec = tool_spec(&tools[0]);
        assert_eq!(
            spec.description,
            "Search repos. arguments: {query: string, limit?: integer}"
        );
        assert_eq!(spec.side_effect, SideEffect::ReadOnly);
        assert_eq!(tool_spec(&tools[1]).side_effect, SideEffect::Irreversible);
        assert_eq!(step_prefix("1x"), "_1x");
    }

    #[test]
    fn renders_results() {
        let out = render_result(
            &json!({"content": [{"type": "text", "text": "a"}, {"type": "image", "data": "QUJD", "mimeType": "image/png"}]}),
        );
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.output, "a\n[image image/png]");
        let out =
            render_result(&json!({"content": [{"type": "text", "text": "bad"}], "isError": true}));
        assert_eq!(out.exit_code, Some(1));
        assert_eq!(out.output, "error: bad");
        let out = render_result(&json!({"content": [], "structuredContent": {"n": 1}}));
        assert!(out.output.contains("\"n\": 1"), "{}", out.output);
    }

    #[test]
    fn call_arguments_nested_or_flat() {
        let m = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(
            call_arguments(&m(json!({"arguments": {"q": 1}}))).unwrap(),
            json!({"q": 1})
        );
        assert_eq!(
            call_arguments(&m(json!({"q": 1, "timeout_secs": 5}))).unwrap(),
            json!({"q": 1})
        );
        assert_eq!(
            call_arguments(&m(json!({"arguments": "{\"q\":2}"}))).unwrap(),
            json!({"q": 2})
        );
        assert!(call_arguments(&m(json!({"arguments": [1]}))).is_err());
    }
}
