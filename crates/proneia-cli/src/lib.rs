//! `proneia` / `pm`: the run-ahead coding agent.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use proneia_browser::ScreenshotTool;
use proneia_checkpoint::GitCheckpoints;
use proneia_core::{AgentBuilder, GenerateTool, RunOutcome, Settings, UsageMeter, load_settings};
use proneia_exec::Executor;
use proneia_expect::BuiltinChecker;
use proneia_models::auth;
use proneia_plugin::PluginHost;
use proneia_protocol::config::PermissionMode;
use proneia_protocol::event::NoticeLevel;
use proneia_protocol::{
    Approver, AutoApprove, Cancel, Classifier, Event, EventSink, Extension, ModeCell,
    ModelAdapter, SideEffect, Step,
};
use proneia_models::display::{display_name, route_label};
use proneia_tui::{
    CommandSpec, LastTask, PickItem, Theme, Tui, TuiOptions, UiCommand, UserInput,
};

mod bench;
mod session_info;

#[derive(Parser, Debug)]
#[command(
    name = "proneia",
    version,
    about = "A run-ahead coding agent: the model states what it expects, the harness checks it in code.",
    after_help = "Examples:\n  proneia                          start an interactive session here\n  proneia \"fix the failing test\"   run one task, then keep the session open\n  proneia -p \"add a --json flag\"   run one task and exit\n  proneia login                    sign in (Claude subscription or API keys)\n  proneia demo                     watch a scripted run, no model needed"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,

    /// Task to start with.
    task: Option<String>,

    /// Run the task without the interactive prompt and exit when it ends.
    #[arg(short = 'p', long = "print")]
    print: bool,

    /// Model as provider:model, e.g. claude-code:opus, anthropic:claude-opus-5-5,
    /// openai:gpt-5, openrouter:qwen/qwen3-coder, gemini:gemini-3-pro, ollama:qwen3:8b.
    #[arg(short, long, env = "PRONEIA_MODEL")]
    model: Option<String>,

    /// Workspace directory (default: current directory).
    #[arg(short = 'C', long = "cwd")]
    cwd: Option<PathBuf>,

    /// Start with this chain cap (steps per chain).
    #[arg(long)]
    cap: Option<u32>,

    /// Baseline mode: one step per model call, for A/B comparisons.
    #[arg(long)]
    baseline: bool,

    /// Never ask for approval. Use inside a sandbox.
    #[arg(long)]
    yolo: bool,

    /// Resume a previous session by id (see `proneia sessions`).
    #[arg(long)]
    resume: Option<String>,

    /// Plain line output instead of the live UI.
    #[arg(long)]
    plain: bool,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Sign in: Claude subscription (OAuth) or API keys.
    Login {
        /// anthropic, openai, openrouter, gemini, ... (default: interactive menu)
        provider: Option<String>,
    },
    /// Show what Proneia can use right now.
    Status,
    /// Play a scripted session through the real UI. No model, no changes.
    Demo {
        #[arg(long, default_value_t = 1.0)]
        speed: f32,
    },
    /// List saved sessions for this workspace.
    Sessions,
    /// Print the effective configuration (as JSON).
    Config {
        /// Write a starter `.proneia/config.toml` in the workspace.
        #[arg(long)]
        init: bool,
    },
    /// List skills, show one, or create one: `skills`, `skills show <name>`,
    /// `skills new [--global] <name> [description]`.
    Skills {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// MCP connectors: `mcp` lists them (and tries to connect), `mcp tools <name>`,
    /// `mcp add [-g] <name> <command> [args...]`, `mcp add [-g] <name> --url <url>`,
    /// `mcp remove|enable|disable <name>`. Saved in `.mcp.json` (or `~/.proneia/mcp.json` with -g).
    Mcp {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run a fixed task suite with and without run-ahead and compare calls, tokens and cost.
    Bench {
        /// Comma-separated task names (default: all).
        #[arg(long)]
        tasks: Option<String>,
        /// Run only one arm.
        #[arg(long, value_parser = ["run-ahead", "baseline"])]
        only: Option<String>,
        /// Seconds allowed per run.
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..))]
        timeout: u64,
        /// Model calls allowed per run.
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
        max_calls: u32,
    },
}

/// Entry point shared by the `proneia` and `pm` binaries.
pub fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(real_main(cli))
}

fn init_tracing() {
    if let Ok(filter) = std::env::var("PRONEIA_LOG") {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(std::io::stderr)
            .try_init();
    }
}

async fn real_main(cli: Cli) -> Result<()> {
    let workspace = match &cli.cwd {
        Some(p) => std::fs::canonicalize(p).with_context(|| format!("no such directory {}", p.display()))?,
        None => std::env::current_dir()?,
    };
    let workspace = strip_verbatim(workspace);
    match &cli.command {
        Some(Cmd::Login { provider }) => return login(provider.as_deref(), &workspace).await,
        Some(Cmd::Status) => return status(&cli, &workspace).await,
        Some(Cmd::Demo { speed }) => return demo(*speed),
        Some(Cmd::Sessions) => return sessions(&workspace),
        Some(Cmd::Skills { args }) => return skills_cmd(&workspace, args),
        Some(Cmd::Mcp { args }) => return mcp_cmd(&workspace, args).await,
        Some(Cmd::Config { init }) => return config_cmd(&workspace, *init),
        Some(Cmd::Bench { tasks, only, timeout, max_calls }) => {
            let limits = bench::run::Limits {
                timeout: std::time::Duration::from_secs(*timeout),
                max_calls: *max_calls,
            };
            let mut s = settings(&cli, &workspace)?;
            resolve_model(&mut s, &cli).await;
            return bench::cmd::bench_cmd(s, &workspace, tasks.as_deref(), only.as_deref(), limits).await;
        }
        None => {}
    }
    session(cli, workspace).await
}

/// `canonicalize` on Windows yields `\\?\C:\...`, which confuses git and shells.
fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => p,
    }
}

fn settings(cli: &Cli, workspace: &Path) -> Result<Settings> {
    let mut s = load_settings(workspace)?;
    if let Some(m) = &cli.model {
        s.config.model = m.clone();
    }
    if cli.yolo {
        s.config.safety.mode = PermissionMode::Autonomous;
    }
    if cli.baseline {
        s.agent.baseline = true;
    }
    apply_native_search(&mut s);
    Ok(s)
}

/// `[web]` decides about Claude's own web search too: `search = "off"`, a
/// named search provider or `enabled = false` turns it off on every
/// Claude API provider, unless a provider sets `web_search` itself.
fn apply_native_search(s: &mut Settings) {
    if s.agent.web.native_search() {
        return;
    }
    for name in ["anthropic", "claude-oauth"] {
        s.config.providers.entry(name.to_string()).or_default();
    }
    for cfg in s.config.providers.values_mut() {
        if matches!(cfg.kind.as_deref(), None | Some("anthropic" | "claude-oauth")) {
            cfg.web_search.get_or_insert(false);
        }
    }
}

/// Where the last model used is kept: `~/.proneia/last_model`.
fn last_model_file(home: Option<&Path>) -> Option<PathBuf> {
    home.map(|h| h.join("last_model"))
}

/// The level last chosen with `/think`, kept in `~/.proneia/last_thinking`.
fn read_last_thinking(home: Option<&Path>) -> Option<proneia_protocol::config::ThinkingEffort> {
    let text = std::fs::read_to_string(home?.join("last_thinking")).ok()?;
    proneia_protocol::config::ThinkingEffort::parse(&text)
}

fn save_last_thinking(home: Option<&Path>, e: proneia_protocol::config::ThinkingEffort) {
    let Some(home) = home else { return };
    let _ = std::fs::create_dir_all(home);
    let file = home.join("last_thinking");
    if let Err(e) = std::fs::write(&file, format!("{}\n", e.label())) {
        tracing::warn!("saving the thinking level to {}: {e}", file.display());
    }
}

fn read_last_model(home: Option<&Path>) -> Option<String> {
    let text = std::fs::read_to_string(last_model_file(home)?).ok()?;
    Some(text.trim().to_string()).filter(|s| s.contains(':'))
}

/// Remember `spec` as the model to start with next time.
fn save_last_model(home: Option<&Path>, spec: &str) {
    let Some(file) = last_model_file(home) else { return };
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&file, format!("{spec}\n")) {
        tracing::warn!("saving the last model to {}: {e}", file.display());
    }
}

/// The model to start with when neither `-m`, `PRONEIA_MODEL` nor a
/// config file names one: the last model used if its provider is still
/// signed in, else the first model of the first signed-in provider.
fn default_model(last: Option<&str>, ready: &[String]) -> Option<String> {
    let is_ready = |spec: &str| ready.iter().any(|p| p == provider_of(spec));
    if let Some(last) = last.filter(|l| is_ready(l)) {
        return Some(last.to_string());
    }
    MODELS.iter().find(|spec| is_ready(spec)).map(|s| s.to_string())
}

/// Apply [`default_model`] to `s` unless the model was chosen explicitly.
async fn resolve_model(s: &mut Settings, cli: &Cli) {
    if cli.model.is_some() || s.model_set {
        return;
    }
    let home = proneia_core::proneia_home();
    let last = read_last_model(home.as_deref());
    // Check the last model's provider alone first: the full scan runs the
    // Claude Code CLI, which is slow.
    if let Some(l) = &last
        && provider_configured(provider_of(l), &s.config).await
    {
        s.config.model = l.clone();
        return;
    }
    let ready = configured_providers(&s.config).await;
    if let Some(m) = default_model(None, &ready) {
        s.config.model = m;
    }
}

/// Classifies through the executor so approval prompts match what will run.
struct ExecClassifier(Arc<Executor>);
impl Classifier for ExecClassifier {
    fn classify(&self, step: &Step) -> SideEffect {
        self.0.classifier().classify(step)
    }
}

struct Parts {
    executor: Arc<Executor>,
    checkpoints: Arc<GitCheckpoints>,
    /// Plugin extensions and the built-in web steps (the agent also gets
    /// `generate` when it has a model).
    extensions: Vec<Arc<dyn Extension>>,
    /// The parallel `generate` step; `None` when turned off in the config or
    /// when a plugin already provides a `generate` tool. Registered with the
    /// executor for the whole session; its model follows the selected model.
    generate: Option<Arc<GenerateTool>>,
    /// The `screenshot` step; `None` when `[browser] screenshot = false` or
    /// a plugin already provides a `screenshot` tool.
    screenshot: Option<Arc<ScreenshotTool>>,
    /// The skills; each is also a slash command (`/name [task]`).
    skills: Option<Arc<proneia_core::SkillsExtension>>,
    /// Side model calls (generation), folded into the agent's stats.
    meter: Arc<UsageMeter>,
    /// The last task finished in this workspace before the session began,
    /// for the welcome card. Read once at startup.
    last_task: Option<LastTask>,
}

impl Parts {
    /// What the UI shows about the session right now.
    fn session_info(
        &self,
        settings: &Settings,
        agent: Option<&proneia_core::Agent>,
        workspace: &Path,
    ) -> proneia_tui::SessionInfo {
        session_info::session_info(settings, agent, workspace, self.last_task.as_ref())
    }
}

/// The built-in `fetch` and `search` steps, unless `[web] enabled = false`.
/// A tool a plugin already provides is left to the plugin.
fn web_extension(opts: &proneia_core::WebOptions, plugins: &[Arc<dyn Extension>]) -> Option<Arc<dyn Extension>> {
    use proneia_web::{FETCH, SEARCH, SearchOptions, WebConfig, WebExtension};
    if !opts.enabled {
        return None;
    }
    let search = proneia_web::search::resolve(
        &SearchOptions {
            provider: opts.search.clone(),
            api_key_env: opts.api_key_env.clone(),
            searxng_url: opts.searxng_url.clone(),
        },
        &|name| std::env::var(name).ok(),
    );
    let cfg = WebConfig {
        timeout: std::time::Duration::from_secs(opts.timeout_secs.max(1)),
        max_bytes: usize::try_from(opts.max_kb.max(1).saturating_mul(1024)).unwrap_or(usize::MAX),
        search,
        ..WebConfig::default()
    };
    let mut web = WebExtension::new(cfg).ok()?;
    for name in [FETCH, SEARCH] {
        if plugins.iter().any(|e| e.tools().iter().any(|t| t.name == name)) {
            web = web.without(name);
        }
    }
    (!web.is_empty()).then(|| Arc::new(web) as Arc<dyn Extension>)
}

/// `proneia skills ...`: the `/skills` command outside a session.
fn skills_cmd(workspace: &Path, args: &[String]) -> Result<()> {
    let ext = proneia_core::SkillsExtension::new(proneia_core::proneia_home(), workspace);
    println!("{}", ext.command(&args.join(" "))?);
    Ok(())
}

/// `proneia mcp ...`: the `/mcp` command outside a session. Listing connects
/// to the servers to show their status; edits only touch the files.
async fn mcp_cmd(workspace: &Path, args: &[String]) -> Result<()> {
    use proneia_mcp::McpHub;
    let home = proneia_core::proneia_home();
    let lists = matches!(args.first().map(String::as_str), None | Some("list" | "ls" | "status" | "tools"));
    let hub = if lists { McpHub::connect(home, workspace).await } else { McpHub::offline(home, workspace) };
    let out = hub.command_words(args).await;
    hub.shutdown().await;
    println!("{}", out?);
    Ok(())
}

/// The skills (`skill` step, prompt list, `/skills`), unless
/// `[agent] skills = false` or a plugin already provides a `skill` tool.
fn skills_extension(
    settings: &Settings,
    workspace: &Path,
    plugins: &[Arc<dyn Extension>],
) -> Option<Arc<proneia_core::SkillsExtension>> {
    use proneia_core::skills::TOOL;
    let taken = plugins.iter().any(|e| e.tools().iter().any(|t| t.name == TOOL));
    (settings.agent.skills && !taken)
        .then(|| Arc::new(proneia_core::SkillsExtension::new(proneia_core::proneia_home(), workspace)))
}

/// One slash command per skill, `/name [task]`, offered anywhere in a
/// message; skipped when a command already has the name.
fn skill_commands(skills: Option<&proneia_core::SkillsExtension>, taken: &[CommandSpec]) -> Vec<CommandSpec> {
    let Some(skills) = skills else { return Vec::new() };
    let builtins = proneia_tui::commands::builtins();
    skills
        .skills()
        .iter()
        .filter(|s| !builtins.iter().chain(taken).any(|c| c.name == s.name))
        .map(|s| {
            let about = if s.description.is_empty() { "(no description)" } else { s.description.as_str() };
            CommandSpec::new(&s.name, "[task]", &format!("skill: {about}")).inline()
        })
        .collect()
}

/// A skill's instructions, attached to the user's message.
fn skill_block(name: &str, text: &str) -> String {
    format!(
        "The user invoked the `{name}` skill. Its instructions follow, already loaded (no `skill` step needed):\n<skill name=\"{name}\">\n{}\n</skill>",
        text.trim()
    )
}

/// The skills `text` names as `/name` anywhere, once each, in order.
fn mentioned_skills(text: &str, names: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let Some(rest) = word.strip_prefix('/') else { continue };
        let rest = rest.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '"', '\'']);
        if names.contains(&rest) && !out.iter().any(|o| o == rest) {
            out.push(rest.to_string());
        }
    }
    out
}

impl Parts {
    /// `/name args` for a skill `name`: the request with the skill's
    /// instructions attached, so the model needn't load them first. `None`
    /// when `name` is no skill.
    fn skill_task(&self, name: &str, args: &str) -> Option<String> {
        let skills = self.skills.as_ref()?;
        if !skills.skills().iter().any(|s| s.name == name) {
            return None;
        }
        let text = skills.load(name).ok()?;
        let ask = match args.trim() {
            "" => format!("Use the `{name}` skill."),
            a => a.to_string(),
        };
        Some(format!("{ask}\n\n{}", skill_block(name, &text)))
    }

    /// `text` with the instructions of each skill it names as `/name`.
    fn with_mentioned_skills(&self, text: &str) -> String {
        let Some(skills) = &self.skills else { return text.to_string() };
        let names: Vec<&str> = skills.skills().iter().map(|s| s.name.as_str()).collect();
        let mut out = text.to_string();
        for name in mentioned_skills(text, &names) {
            if let Ok(t) = skills.load(&name) {
                out.push_str("\n\n");
                out.push_str(&skill_block(&name, &t));
            }
        }
        out
    }
}

fn build_parts(
    settings: &Settings,
    workspace: &Path,
    extensions: Vec<Arc<dyn Extension>>,
    mode: ModeCell,
) -> Result<Parts> {
    let mut extensions = extensions;
    if let Some(web) = web_extension(&settings.agent.web, &extensions) {
        extensions.push(web);
    }
    let skills = skills_extension(settings, workspace, &extensions);
    if let Some(s) = &skills {
        extensions.push(s.clone() as Arc<dyn Extension>);
    }
    let checkpoints = Arc::new(GitCheckpoints::new(workspace));
    let meter = Arc::new(UsageMeter::new());
    let taken = extensions.iter().any(|e| e.tools().iter().any(|t| t.name == proneia_core::generate::TOOL));
    let generate = (settings.agent.generate && !taken).then(|| {
        Arc::new(match settings.agent.max_output_tokens {
            Some(n) => GenerateTool::idle(meter.clone()).with_max_output_tokens(n),
            None => GenerateTool::idle(meter.clone()),
        })
    });
    let shot_taken = extensions.iter().any(|e| e.tools().iter().any(|t| t.name == proneia_browser::TOOL));
    let screenshot = (settings.config.browser.screenshot && !shot_taken)
        .then(|| Arc::new(ScreenshotTool::new(&settings.config.browser)));
    let mut exec_extensions = extensions.clone();
    if let Some(g) = &generate {
        exec_extensions.push(g.clone());
    }
    if let Some(s) = &screenshot {
        exec_extensions.push(s.clone());
    }
    let executor = Arc::new(
        Executor::new(
            workspace,
            settings.config.clone(),
            Arc::new(BuiltinChecker::new()),
            checkpoints.clone(),
            exec_extensions,
        )?
        .with_mode(mode),
    );
    Ok(Parts { executor, checkpoints, extensions, generate, screenshot, skills, meter, last_task: None })
}

/// Whether `spec`'s adapter turns a request without a chain schema into a
/// plain-text call. Only the Anthropic Messages adapters (API key and Claude
/// OAuth) do; the others would still send a chain tool or schema.
fn generation_supported(spec: &str, config: &proneia_protocol::Config) -> bool {
    let provider = provider_of(spec);
    let kind = config
        .providers
        .get(provider)
        .and_then(|p| p.kind.clone())
        .unwrap_or_else(|| provider.to_string());
    matches!(kind.as_str(), "anthropic" | "claude-oauth")
}

/// A second adapter instance for `generate`, separate from the conversation's
/// own (adapters keep per-conversation state), or `None` when generation is
/// off or the model cannot do it.
fn generation_model(settings: &Settings) -> Option<Arc<dyn ModelAdapter>> {
    if !settings.agent.generate || !generation_supported(&settings.config.model, &settings.config) {
        return None;
    }
    proneia_models::build_adapter(&settings.config.model, &settings.config).ok()
}

/// Also points `generate` at `settings.config.model` (or turns it off) and
/// offers it to the agent when it can run.
fn agent_builder(settings: &Settings, model: Arc<dyn ModelAdapter>, parts: &Parts, workspace: &Path) -> AgentBuilder {
    let mut builder = AgentBuilder::new(settings.config.clone(), model, parts.executor.clone())
        .options(settings.agent.clone())
        .workspace(workspace)
        .extensions(parts.extensions.clone())
        .checkpoints(parts.checkpoints.clone())
        .parser(proneia_models::parse::extract_chain_json)
        .usage_meter(parts.meter.clone());
    if let Some(s) = &parts.screenshot {
        builder = builder.extension(s.clone() as Arc<dyn Extension>);
    }
    if let Some(g) = &parts.generate {
        let generator = generation_model(settings);
        if generator.is_some() {
            builder = builder.extension(g.clone() as Arc<dyn Extension>);
        }
        g.set_model(generator);
    }
    builder
}

/// Build the model adapter and the agent for the current settings. The model
/// is configured in the app, so this can fail (no key, login needed, unknown
/// provider) without being fatal: the caller opens the UI anyway.
fn make_agent(
    settings: &Settings,
    parts: &Parts,
    workspace: &Path,
    resume: Option<&str>,
) -> Result<proneia_core::Agent> {
    let model = proneia_models::build_adapter(&settings.config.model, &settings.config)?;
    let previous = parts.generate.as_ref().map(|g| g.model());
    let builder = agent_builder(settings, model, parts, workspace);
    let built = match resume {
        Some(id) => builder.resume(id),
        None => builder.build(),
    };
    // A failed switch keeps the current agent, so keep its generator too.
    if built.is_err()
        && let (Some(g), Some(prev)) = (&parts.generate, previous)
    {
        g.set_model(prev);
    }
    built
}

async fn session(cli: Cli, workspace: PathBuf) -> Result<()> {
    let mut settings = settings(&cli, &workspace)?;
    resolve_model(&mut settings, &cli).await;
    // The level last chosen with /think is the default.
    if let Some(t) = read_last_thinking(proneia_core::proneia_home().as_deref()) {
        settings.config.thinking = t;
    }
    let config = settings.config.clone();

    // Plugins and MCP servers start side by side.
    let (host, mcp) = tokio::join!(
        PluginHost::from_config(&config, &workspace),
        proneia_mcp::McpHub::connect(proneia_core::proneia_home(), &workspace)
    );
    let mcp = Arc::new(mcp);
    let mut extensions = host.extensions();
    extensions.push(mcp.clone() as Arc<dyn Extension>);
    let mode = ModeCell::new(config.safety.mode);
    let mut parts = build_parts(&settings, &workspace, extensions, mode.clone())?;
    parts.last_task = session_info::last_task(&workspace);

    let cancel = Cancel::new();
    let mut opts = TuiOptions::from_config(&config.ui);
    opts.cancel = Some(cancel.clone());
    opts.classifier = Some(Arc::new(ExecClassifier(parts.executor.clone())) as Arc<dyn Classifier>);
    opts.safety = Some(config.safety.clone());
    opts.mode = Some(mode.clone());
    opts.extension_commands = extension_commands(&parts.extensions);
    let skill_cmds = skill_commands(parts.skills.as_deref(), &opts.extension_commands);
    opts.extension_commands.extend(skill_cmds);
    opts.history_file = proneia_core::proneia_home().map(|h| h.join("history"));
    opts.version = Some(env!("CARGO_PKG_VERSION").to_string());
    opts.plain = cli.plain || cli.print;
    let list = parts.executor.processes().lister();
    opts.background = Some(Arc::new(move || list().iter().map(|p| p.label()).collect()));
    let tui = Tui::new(Theme::from_config(&config.ui)?, opts)?;
    // Ctrl-C as a signal (line mode; the full UI reads it as a key): stop
    // the background processes before exiting. A Job Object already ends
    // them on Windows whenever Proneia exits; Unix needs this.
    let procs = parts.executor.processes().clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            procs.kill_all_now();
            std::process::exit(130);
        }
    });
    tui.set_model(&config.model);

    // The model is configured in the app. Try to bring it up, but if it is not
    // ready (no key, login needed, ...) still open the session: the user picks
    // or fixes a model with /model and /login.
    let (mut agent, not_ready) = match make_agent(&settings, &parts, &workspace, cli.resume.as_deref()) {
        Ok(mut a) => {
            if let Some(cap) = cli.cap {
                a.set_chain_cap(cap);
            }
            save_last_model(proneia_core::proneia_home().as_deref(), &settings.config.model);
            sync_agent(&tui, &a);
            (Some(a), None)
        }
        Err(e) => (None, Some(e)),
    };

    // Real model names everywhere, print mode included. The welcome card
    // comes first, before any notice and before the first prompt; print mode
    // keeps its old timing (the card on `SessionStarted`).
    tui.set_session_info(parts.session_info(&settings, agent.as_ref(), &workspace));
    if !cli.print {
        tui.welcome();
    }
    host.forward_notices(Arc::new(tui.clone()) as Arc<dyn EventSink>);
    for (name, why) in host.failed() {
        tui.notice(NoticeLevel::Warn, &format!("plugin {name} failed to start: {why}"));
    }
    for p in mcp.problems() {
        tui.notice(NoticeLevel::Warn, &format!("{p} (/mcp to manage connectors)"));
    }
    let up = mcp.connected();
    if !up.is_empty() {
        let tools = mcp.tool_list().len();
        tui.notice(NoticeLevel::Info, &format!("MCP connected: {} ({tools} tools). /mcp lists them.", up.join(", ")));
    }
    if let Some(e) = not_ready {
        tui.notice(
            NoticeLevel::Warn,
            &format!(
                "model `{}` is not ready: {e:#}. Use /model <provider:model> to choose one, or /login.",
                config.model
            ),
        );
    }

    let auto = AutoApprove;
    let approver: &dyn Approver = if cli.print && config.safety.mode != PermissionMode::Autonomous { &auto } else { &tui };
    let result = drive(&cli, &mut agent, &tui, approver, &cancel, &mut settings, &parts, &workspace).await;
    for line in parts.executor.stop_background().await {
        tracing::info!("session end: {line}");
    }

    if let Some(mut a) = agent
        && let Err(e) = a.end_session().await
    {
        tracing::warn!("ending session: {e:#}");
    }
    host.shutdown().await;
    mcp.shutdown().await;
    tui.shutdown();
    result
}

/// Tell the UI where a new or rebuilt agent's session stands: its running
/// totals (restored on resume, so the next Done card counts only the new
/// task) and its chain cap.
fn sync_agent(tui: &Tui, a: &proneia_core::Agent) {
    tui.emit(Event::StatsUpdated { stats: a.stats().clone() });
    tui.set_cap(a.chain_cap());
}

const NO_MODEL_HINT: &str =
    "No model is set. Use /model <provider:model> (e.g. /model anthropic:claude-opus-5-5), or /login to configure one.";

#[allow(clippy::too_many_arguments)]
async fn drive(
    cli: &Cli,
    agent: &mut Option<proneia_core::Agent>,
    tui: &Tui,
    approver: &dyn Approver,
    cancel: &Cancel,
    settings: &mut Settings,
    parts: &Parts,
    workspace: &Path,
) -> Result<()> {
    let mut pending = cli.task.clone();
    loop {
        let input = match pending.take() {
            Some(t) => UserInput::Text(t),
            None if cli.print => return Ok(()),
            None => tui.read_input().await,
        };
        match input {
            UserInput::Text(text) => {
                let Some(a) = agent.as_mut() else {
                    if cli.print {
                        anyhow::bail!("{NO_MODEL_HINT}");
                    }
                    tui.error(NO_MODEL_HINT);
                    continue;
                };
                let text = parts.with_mentioned_skills(&text);
                cancel.reset();
                match a.run(&text, tui, approver, cancel).await {
                    Ok(RunOutcome::Unparseable { error }) => {
                        tui.error(&format!("the model's reply could not be read as a chain: {error}"))
                    }
                    Ok(RunOutcome::MaxTurns { turns }) => tui.notice(
                        NoticeLevel::Warn,
                        &format!("stopped after {turns} model calls; send a message to continue"),
                    ),
                    Ok(_) => {}
                    // The agent has already shown it (an `Error` event).
                    Err(e) => tracing::debug!("task ended with an error: {e:#}"),
                }
                if cli.print {
                    return Ok(());
                }
                // The first call may have resolved the model, and the task may
                // have switched branches.
                tui.set_session_info(parts.session_info(settings, Some(&*a), workspace));
            }
            UserInput::Command(cmd) => {
                // `/<skill> [task]` runs as a task with the skill attached.
                if let UiCommand::Extension { name, args } = &cmd
                    && let Some(task) = parts.skill_task(name, args)
                {
                    pending = Some(task);
                    continue;
                }
                if !command(cmd, agent, tui, settings, parts, workspace).await? {
                    return Ok(());
                }
            }
        }
        if tui.quit_requested() {
            return Ok(());
        }
    }
}

/// Returns false to quit.
async fn command(
    cmd: UiCommand,
    agent: &mut Option<proneia_core::Agent>,
    tui: &Tui,
    settings: &mut Settings,
    parts: &Parts,
    workspace: &Path,
) -> Result<bool> {
    match cmd {
        UiCommand::Quit => return Ok(false),
        UiCommand::Help => {}
        // The TUI handles `/mode` itself (it writes the shared mode cell) and
        // never returns it; the arm only keeps the match exhaustive.
        UiCommand::Mode(_) => {}
        UiCommand::Cap(n) => match agent.as_mut() {
            Some(a) => {
                let c = a.set_chain_cap(n);
                tui.set_cap(c);
                tui.notice(NoticeLevel::Info, &format!("chain cap set to {c}"));
            }
            None => tui.error(NO_MODEL_HINT),
        },
        UiCommand::Notes => {
            let path = workspace.join(".proneia").join("notes.md");
            let body = std::fs::read_to_string(&path).unwrap_or_default();
            let body = if body.trim().is_empty() { "No notes yet. Every surprise adds one line here.".into() } else { body };
            tui.show_output("notes", &body);
        }
        UiCommand::Stats => match agent.as_ref() {
            Some(a) => {
                let s = a.stats();
                let body = format!(
                    "model calls     {}\nturns saved     {} ({:.0}% of a one-step loop)\nchains          {} ({} clean, {} surprised)\nsteps run       {}\nchain cap       {}\ntokens          {} in ({} cached), {} out\ncost            {}",
                    s.turns,
                    s.turns_saved,
                    s.savings_ratio() * 100.0,
                    s.chains,
                    s.clean_chains,
                    s.surprise_chains,
                    s.steps_run,
                    a.chain_cap(),
                    s.input_tokens,
                    s.cached_input_tokens,
                    s.output_tokens,
                    match s.cost_usd {
                        Some(c) if route_label(&a.config().model).1 == "subscription" => {
                            format!("${c:.4} at API rates (your plan is not billed per token)")
                        }
                        Some(c) => format!("${c:.4}"),
                        None => "unknown".into(),
                    },
                );
                tui.show_output("stats", &body);
            }
            None => tui.error(NO_MODEL_HINT),
        },
        UiCommand::New => new_session(agent, tui, settings, parts, workspace).await,
        UiCommand::Undo => match agent.as_mut() {
            Some(a) => match a.undo_last_chain(tui).await {
                Ok(Some(u)) => tui.notice(
                    NoticeLevel::Info,
                    &format!("rolled back chain {} ({} files restored, {} removed)", u.chain_id, u.summary.files_restored, u.summary.files_removed),
                ),
                Ok(None) => tui.notice(NoticeLevel::Info, "nothing to undo"),
                Err(e) => tui.error(&format!("undo failed: {e:#}")),
            },
            None => tui.error(NO_MODEL_HINT),
        },
        UiCommand::Login(arg) => login_command(arg, tui).await,
        UiCommand::Think(arg) => think_command(arg, agent, tui, settings, parts, workspace).await,
        UiCommand::Model(None) => {
            let current = agent.as_ref().map(|a| a.config().model.clone()).unwrap_or_else(|| settings.config.model.clone());
            let ready = configured_providers(&settings.config).await;
            let choices: Vec<&str> = MODELS
                .iter()
                .copied()
                .filter(|spec| ready.iter().any(|p| p == provider_of(spec)))
                .collect();
            if choices.is_empty() {
                tui.notice(
                    NoticeLevel::Warn,
                    "No providers are signed in yet. Run /login to add one.",
                );
            } else if let Some(i) = tui.pick("Choose a model", model_pick_items(&choices, &current)).await {
                set_model(choices[i].to_string(), agent, tui, settings, parts, workspace).await;
            }
        }
        UiCommand::Model(Some(spec)) => set_model(spec, agent, tui, settings, parts, workspace).await,
        // Extension commands don't need a model.
        UiCommand::Extension { name, args } => {
            let ext = parts.extensions.iter().find(|e| e.commands().iter().any(|c| c == &name));
            match ext {
                Some(e) => match e.run_command(&name, &args).await {
                    Ok(out) => tui.show_output(&format!("/{name}"), &out),
                    Err(err) => tui.error(&format!("/{name}: {err:#}")),
                },
                None => tui.error(&format!("unknown command /{name}")),
            }
        }
    }
    Ok(true)
}

/// `/new`: end the current session and start a fresh one with the same
/// model and settings. A failure keeps the current session.
async fn new_session(
    agent: &mut Option<proneia_core::Agent>,
    tui: &Tui,
    settings: &Settings,
    parts: &Parts,
    workspace: &Path,
) {
    match make_agent(settings, parts, workspace, None) {
        Ok(a) => {
            if let Some(mut old) = agent.take() {
                old.end_session().await.ok();
            }
            tui.new_session();
            sync_agent(tui, &a);
            *agent = Some(a);
            tui.set_session_info(parts.session_info(settings, agent.as_ref(), workspace));
            tui.notice(NoticeLevel::Info, "started a new session");
        }
        Err(e) => tui.error(&format!("could not start a new session: {e:#}")),
    }
}

/// Build or switch the model from inside the session. Keeps the conversation
/// when an agent already exists, and creates one when there is none yet.
async fn set_model(
    spec: String,
    agent: &mut Option<proneia_core::Agent>,
    tui: &Tui,
    settings: &mut Settings,
    parts: &Parts,
    workspace: &Path,
) {
    let mut s = settings.clone();
    s.config.model = spec.clone();
    // Keep the conversation only when the current session has actually been
    // written to disk; a brand-new session has no `.jsonl` yet, so resuming it
    // would fail. Build the new agent BEFORE dropping the old one, so a failure
    // leaves the working model in place.
    let resume = agent
        .as_ref()
        .map(|a| a.session_id().to_string())
        .filter(|id| proneia_core::session_path(workspace, id).exists());
    match make_agent(&s, parts, workspace, resume.as_deref()) {
        Ok(a) => {
            if let Some(mut old) = agent.take() {
                old.end_session().await.ok();
            }
            sync_agent(tui, &a);
            *agent = Some(a);
            *settings = s;
            tui.set_model(&spec);
            save_last_model(proneia_core::proneia_home().as_deref(), &spec);
            tui.set_session_info(parts.session_info(settings, agent.as_ref(), workspace));
            tui.notice(NoticeLevel::Info, &format!("using {spec} · {}", thinking_summary(&spec, &settings.config)));
        }
        Err(e) => tui.error(&format!("could not use {spec}: {e:#}")),
    }
}

/// `/think`: no argument opens a picker of the levels the current model
/// takes, under its provider's names, plus a display toggle; `/think <level>`
/// sets the level; `/think show|hide` toggles the reasoning display. The
/// level chosen becomes the default for the next session.
async fn think_command(
    arg: Option<String>,
    agent: &mut Option<proneia_core::Agent>,
    tui: &Tui,
    settings: &mut Settings,
    parts: &Parts,
    workspace: &Path,
) {
    use proneia_protocol::config::ThinkingEffort;

    let spec = current_spec(agent.as_ref(), settings);
    let opts = proneia_models::thinking::thinking_options_for(&spec, &settings.config);
    if let Some(a) = arg {
        let lower = a.trim().to_ascii_lowercase();
        match lower.as_str() {
            "show" | "shown" | "display" | "visible" => return set_thinking_display(true, tui, settings),
            "hide" | "hidden" | "quiet" => return set_thinking_display(false, tui, settings),
            _ => {}
        }
        match ThinkingEffort::parse(&lower) {
            Some(eff) if opts.takes(eff) => set_thinking_effort(eff, agent, tui, settings, parts, workspace).await,
            Some(eff) => tui.error(&format!(
                "{spec} has no thinking level `{}`. It takes {}.",
                eff.label(),
                level_names(&opts)
            )),
            None => tui.error(&format!(
                "unknown thinking setting `{a}`. {spec} takes {}, or show / hide.",
                level_names(&opts)
            )),
        }
        return;
    }

    // Picker: effort levels, then a row that toggles the display.
    let shown = settings.config.ui.show_thinking;
    let (items, efforts) = think_pick_items(&opts, settings.config.thinking, shown);
    let Some(i) = tui.pick(&format!("Thinking: {}", opts.param), items).await else {
        return;
    };
    match efforts.get(i) {
        Some(&eff) => set_thinking_effort(eff, agent, tui, settings, parts, workspace).await,
        None => set_thinking_display(!shown, tui, settings),
    }
}

fn current_spec(agent: Option<&proneia_core::Agent>, settings: &Settings) -> String {
    agent.map(|a| a.config().model.clone()).unwrap_or_else(|| settings.config.model.clone())
}

/// `default, none, low, medium, high` for a message: names `/think` takes.
fn level_names(o: &proneia_models::thinking::ThinkingOptions) -> String {
    use proneia_protocol::config::ThinkingEffort;
    std::iter::once("default".to_string())
        .chain(o.levels.iter().map(|(e, n)| {
            if ThinkingEffort::parse(n) == Some(*e) { n.clone() } else { e.label().to_string() }
        }))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `effort: high`, `reasoning effort: default (medium)`, or
/// `thinking: set by the model`.
fn thinking_summary(spec: &str, config: &proneia_protocol::Config) -> String {
    let o = proneia_models::thinking::thinking_options_for(spec, config);
    if !o.configurable() {
        return format!("thinking: {}", o.default);
    }
    format!("{}: {}", o.param, o.name(o.resolve(config.thinking)))
}

/// Rows of the `/think` picker: `default (<what the model does>)`, then the
/// model's levels deepest first under its provider's names (a description
/// in a column, plus `current` on the active one), then the display toggle.
/// Also returns the level of each row before the toggle.
fn think_pick_items(
    o: &proneia_models::thinking::ThinkingOptions,
    cur: proneia_protocol::config::ThinkingEffort,
    shown: bool,
) -> (Vec<PickItem>, Vec<proneia_protocol::config::ThinkingEffort>) {
    use proneia_protocol::config::ThinkingEffort;
    let descr = |e: ThinkingEffort| match e {
        ThinkingEffort::Auto => "the model's own default",
        ThinkingEffort::Max => "deepest, no limit",
        ThinkingEffort::XHigh => "deeper, for long runs",
        ThinkingEffort::High => "deep reasoning",
        ThinkingEffort::Medium => "balanced",
        ThinkingEffort::Low => "quick reasoning",
        ThinkingEffort::Minimal => "barely thinks",
        ThinkingEffort::Off => "no extended thinking",
    };
    let cur = o.resolve(cur);
    let efforts: Vec<ThinkingEffort> =
        std::iter::once(ThinkingEffort::Auto).chain(o.levels.iter().rev().map(|(e, _)| *e)).collect();
    let mut items: Vec<PickItem> = efforts
        .iter()
        .map(|&e| {
            let mut columns = vec![descr(e).to_string()];
            if e == cur {
                columns.push("current".into());
            }
            PickItem { label: o.name(e), hint: String::new(), columns }
        })
        .collect();
    items.push(PickItem {
        label: "reasoning display".into(),
        hint: String::new(),
        columns: vec![if shown { "shown, choose to hide" } else { "hidden, choose to show" }.into()],
    });
    (items, efforts)
}

fn set_thinking_display(on: bool, tui: &Tui, settings: &mut Settings) {
    settings.config.ui.show_thinking = on;
    tui.set_show_thinking(on);
    tui.notice(
        NoticeLevel::Info,
        if on { "reasoning is now shown" } else { "reasoning is now hidden" },
    );
}

/// Set the effort and rebuild the active agent so its adapter picks it up.
async fn set_thinking_effort(
    eff: proneia_protocol::config::ThinkingEffort,
    agent: &mut Option<proneia_core::Agent>,
    tui: &Tui,
    settings: &mut Settings,
    parts: &Parts,
    workspace: &Path,
) {
    settings.config.thinking = eff;
    if agent.is_some() {
        let resume = agent
            .as_ref()
            .map(|a| a.session_id().to_string())
            .filter(|id| proneia_core::session_path(workspace, id).exists());
        match make_agent(settings, parts, workspace, resume.as_deref()) {
            Ok(a) => {
                if let Some(mut old) = agent.take() {
                    old.end_session().await.ok();
                }
                sync_agent(tui, &a);
                *agent = Some(a);
            }
            Err(e) => {
                tui.error(&format!("could not apply thinking effort: {e:#}"));
                return;
            }
        }
    }
    save_last_thinking(proneia_core::proneia_home().as_deref(), eff);
    let spec = current_spec(agent.as_ref(), settings);
    tui.notice(NoticeLevel::Info, &thinking_summary(&spec, &settings.config));
}

fn provider_of(spec: &str) -> &str {
    spec.split(':').next().unwrap_or(spec)
}

/// Whether a provider has a usable credential right now: a stored/ambient API
/// key, a live Claude Code login, a stored OAuth token, or a configured local
/// endpoint.
async fn provider_configured(provider: &str, config: &proneia_protocol::Config) -> bool {
    match provider {
        "claude-oauth" => proneia_models::claude_oauth::load().is_some(),
        "claude-code" | "claude" | "subscription" => {
            let cmd = config.providers.get("claude-code").and_then(|p| p.command.clone());
            let st = auth::claude_code_status_fast(cmd.as_deref()).await;
            // Not installed, unreadable status or an expired login is not connected.
            st.installed && st.error.is_none() && st.logged_in && !st.login_expired
        }
        // Local servers need no key; count them only if the user configured one.
        "ollama" | "vllm" | "llamacpp" | "lmstudio" | "sglang" => {
            config.providers.contains_key(provider)
        }
        other => {
            let cfg = config.providers.get(other).cloned().unwrap_or_default();
            auth::resolve_api_key(other, &cfg).is_some()
        }
    }
}

/// The subset of [`MODELS`] providers that are signed in, each checked once.
async fn configured_providers(config: &proneia_protocol::Config) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for spec in MODELS {
        let p = provider_of(spec);
        if seen.insert(p) && provider_configured(p, config).await {
            out.push(p.to_string());
        }
    }
    out
}

/// Models offered in the `/model` picker, one row per version. Grouped by
/// provider; the picker filters to whichever providers are signed in.
const MODELS: &[&str] = &[
    // Claude subscription via OAuth (aliases resolve to the latest).
    "claude-oauth:opus",
    "claude-oauth:sonnet",
    "claude-oauth:haiku",
    // Claude subscription via the Claude Code CLI.
    "claude-code:opus",
    "claude-code:sonnet",
    "claude-code:haiku",
    // Anthropic API key — pinned versions.
    "anthropic:claude-opus-5-5",
    "anthropic:claude-sonnet-5-5",
    "anthropic:claude-haiku-5-5",
    "anthropic:claude-opus-4-8",
    // OpenAI / compatible.
    "openai:gpt-5",
    "openai:gpt-5-mini",
    // OpenRouter.
    "openrouter:qwen/qwen3-coder",
    "openrouter:deepseek/deepseek-v3",
    // Gemini.
    "gemini:gemini-3-pro",
    "gemini:gemini-3-flash",
    // Local (Ollama).
    "ollama:qwen3:8b",
    "ollama:llama3.1:8b",
];

/// Rows of the `/model` picker: the model's display name, then route, auth
/// kind and `current` (on the active spec only) as aligned columns.
fn model_pick_items(specs: &[&str], current: &str) -> Vec<PickItem> {
    specs
        .iter()
        .map(|spec| {
            let model = spec.split_once(':').map_or(*spec, |(_, m)| m);
            let (route, auth) = route_label(spec);
            let mut columns = vec![route, auth.to_string()];
            if *spec == current {
                columns.push("current".into());
            }
            PickItem { label: display_name(model), hint: String::new(), columns }
        })
        .collect()
}

/// Providers you can sign in to from inside the session. Each is either an
/// API key or the Claude Code CLI; all are routes Anthropic and the other
/// providers support directly.
const API_KEY_PROVIDERS: &[(&str, &str, &str, &str)] = &[
    // (name, human label, env var, example model)
    ("anthropic", "Anthropic API key", "ANTHROPIC_API_KEY", "anthropic:claude-opus-5-5"),
    ("openai", "OpenAI API key", "OPENAI_API_KEY", "openai:gpt-5"),
    ("openrouter", "OpenRouter API key", "OPENROUTER_API_KEY", "openrouter:qwen/qwen3-coder"),
    ("gemini", "Gemini API key", "GEMINI_API_KEY", "gemini:gemini-3-pro"),
];

/// `/login` opens an arrow-key provider picker; `/login <provider> [secret]`
/// goes straight to that provider. Keys are stored in `~/.proneia/auth.json`
/// (owner-only).
async fn login_command(arg: Option<String>, tui: &Tui) {
    // Direct form: /login anthropic [key]
    if let Some(arg) = arg {
        let (provider, secret) = match arg.split_once(char::is_whitespace) {
            Some((p, s)) => (p.trim().to_string(), Some(s.trim().to_string())),
            None => (arg.trim().to_string(), None),
        };
        sign_in(&provider, secret, tui).await;
        return;
    }

    // Picker: list the providers with their current status as the hint.
    let st = auth::claude_code_status(None).await;
    let mut rows: Vec<(String, String)> = Vec::new();
    for (name, label, _, _) in API_KEY_PROVIDERS {
        let have = auth::resolve_api_key(name, &Default::default()).is_some();
        let hint = if have { "✓ key found".to_string() } else { "no key yet".to_string() };
        rows.push((format!("{label}  ({name})"), hint));
    }
    rows.push((
        "Claude subscription  (claude-code)".to_string(),
        if st.needs_login() { "sign-in needed".into() } else { st.summary() },
    ));
    rows.push((
        "Claude subscription  (claude-oauth)".to_string(),
        if proneia_models::claude_oauth::load().is_some() { "✓ signed in".into() } else { "sign-in needed".into() },
    ));
    let names: Vec<&str> = API_KEY_PROVIDERS.iter().map(|p| p.0).chain(["claude-code", "claude-oauth"]).collect();

    let Some(choice) = tui.select("Sign in to a provider", &rows).await else {
        return;
    };
    sign_in(names[choice], None, tui).await;
}

/// Sign in to one provider. For API-key providers, prompt for the key (masked)
/// when one isn't supplied and isn't already stored.
async fn sign_in(provider: &str, secret: Option<String>, tui: &Tui) {
    if let Some((name, _, env, example)) = API_KEY_PROVIDERS.iter().find(|p| p.0 == provider) {
        let key = match secret.filter(|s| !s.is_empty()) {
            Some(k) => Some(k),
            None => {
                if auth::resolve_api_key(name, &Default::default()).is_some() {
                    tui.notice(
                        NoticeLevel::Info,
                        &format!("{name} already has a key. Start it with /model {example}"),
                    );
                    return;
                }
                tui.ask_line(&format!("{name} API key ({env}):"), true).await
            }
        };
        match key {
            Some(k) => match auth::store_api_key(name, &k) {
                Ok(()) => tui.notice(
                    NoticeLevel::Info,
                    &format!("saved {name} API key. Start it with /model {example}"),
                ),
                Err(e) => tui.error(&format!("could not save the key: {e:#}")),
            },
            None => tui.notice(NoticeLevel::Info, "cancelled"),
        }
        return;
    }

    match provider {
        "claude-code" | "claude" | "subscription" => {
            let st = auth::claude_code_status(None).await;
            let body = if st.needs_login() {
                format!(
                    "{}\n\nSign in to Claude Code in a terminal (Anthropic's own browser flow), then come back:\n  claude auth login     one-time browser sign-in\n  claude setup-token    a long-lived token, if the login keeps expiring\n\nThen: /model claude-code:opus",
                    st.summary()
                )
            } else {
                format!("{}\n\nStart it with /model claude-code:opus", st.summary())
            };
            tui.show_output("claude-code", &body);
        }
        "claude-oauth" | "oauth" => {
            if proneia_models::claude_oauth::load().is_some() {
                tui.show_output("claude-oauth", "Signed in.\n\nStart it with /model claude-oauth:opus");
                return;
            }
            // The browser flow needs no stdin, so it runs beside the session
            // and reports back when it is done.
            let tui2 = tui.clone();
            tokio::spawn(async move {
                let tui3 = tui2.clone();
                let result = proneia_models::claude_oauth::login_browser(move |url| {
                    tui3.show_output(
                        "claude-oauth",
                        &format!(
                            "Sign in to Claude in your browser.\n\nIf it did not open:\n{url}\n\nWaiting for the sign-in (5 minutes)…"
                        ),
                    );
                })
                .await;
                match result {
                    Ok(cred) => match proneia_models::claude_oauth::store(&cred) {
                        Ok(()) => tui2.notice(
                            NoticeLevel::Info,
                            "signed in to Claude. Start it with /model claude-oauth:opus",
                        ),
                        Err(e) => tui2.error(&format!("could not save the tokens: {e:#}")),
                    },
                    Err(e) => tui2.error(&format!("Claude sign-in failed: {e:#}")),
                }
            });
        }
        other => tui.error(&format!("unknown provider `{other}`. Run /login to see the list.")),
    }
}

fn extension_commands(exts: &[Arc<dyn Extension>]) -> Vec<CommandSpec> {
    exts.iter()
        .flat_map(|e| {
            let owner = e.name().to_string();
            e.commands().into_iter().map(move |c| {
                if owner == "mcp" && c == proneia_mcp::COMMAND {
                    CommandSpec::new(&c, "[add|remove|tools|...]", "List and manage MCP connectors")
                } else {
                    CommandSpec::new(&c, "", &format!("from {owner}"))
                }
            })
        })
        .collect()
}

fn is_claude_code(spec: &str) -> bool {
    matches!(spec.split(':').next(), Some("claude-code" | "claude" | "subscription"))
}

// ---------------------------------------------------------------- commands

fn prompt(q: &str) -> Result<String> {
    print!("{q}");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().lock().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

async fn login(provider: Option<&str>, workspace: &Path) -> Result<()> {
    let choice = match provider {
        Some(p) => p.to_string(),
        None => {
            println!("Sign in to a model provider:\n");
            println!("  1) Claude subscription (Pro/Max), signed in here        [claude-oauth]");
            println!("  2) Anthropic API key                                    [anthropic]");
            println!("  3) OpenAI API key                                       [openai]");
            println!("  4) OpenRouter API key                                   [openrouter]");
            println!("  5) Gemini API key                                       [gemini]");
            println!();
            match prompt("Choose 1-5: ")?.as_str() {
                "1" => "claude-oauth".into(),
                "2" => "anthropic".into(),
                "3" => "openai".into(),
                "4" => "openrouter".into(),
                "5" => "gemini".into(),
                other => anyhow::bail!("unknown choice `{other}`"),
            }
        }
    };
    if choice == "claude-oauth" {
        println!("Signing in to Claude in your browser; tokens are stored in ~/.proneia/auth.json.\n");
        let cred = proneia_models::claude_oauth::login().await?;
        proneia_models::claude_oauth::store(&cred)?;
        println!("\nSigned in. Use it with: proneia --model claude-oauth:opus");
        return Ok(());
    }
    if is_claude_code(&choice) {
        let cmd = load_settings(workspace)
            .ok()
            .and_then(|s| s.config.providers.get("claude-code").and_then(|p| p.command.clone()));
        println!("Proneia uses your Claude subscription through your own Claude Code CLI;");
        println!("it never handles your Claude login itself.\n");
        let st = auth::claude_code_status(cmd.as_deref()).await;
        if !st.installed {
            println!("{}", st.summary());
            return Ok(());
        }
        if !st.needs_login() {
            println!("Already signed in: {}", st.summary());
            return Ok(());
        }
        println!("{}\nStarting `claude auth login`...\n", st.summary());
        if auth::claude_code_login(cmd.as_deref()).await? {
            let st = auth::claude_code_status(cmd.as_deref()).await;
            println!("\n{}", st.summary());
            if !st.needs_login() {
                println!("Use it with: proneia --model claude-code:opus");
            }
        } else {
            println!("`claude auth login` did not finish.");
        }
        return Ok(());
    }
    let key = prompt(&format!("Paste your {choice} API key (stored in ~/.proneia/auth.json): "))?;
    if key.is_empty() {
        anyhow::bail!("no key entered");
    }
    auth::store_api_key(&choice, &key)?;
    println!("Saved. Use it with: proneia --model {choice}:<model>");
    Ok(())
}

async fn status(cli: &Cli, workspace: &Path) -> Result<()> {
    let mut s = settings(cli, workspace)?;
    resolve_model(&mut s, cli).await;
    println!("workspace   {}", workspace.display());
    println!("model       {}", s.config.model);
    let cmd = s.config.providers.get("claude-code").and_then(|p| p.command.clone());
    println!("claude-code {}", auth::claude_code_status(cmd.as_deref()).await.summary());
    println!(
        "claude-oauth {}",
        match proneia_models::claude_oauth::load() {
            Some(_) => "signed in",
            None => "not signed in (`proneia login claude-oauth`)",
        }
    );
    for p in ["anthropic", "openai", "openrouter", "gemini"] {
        let cfg = s.config.providers.get(p).cloned().unwrap_or_default();
        let have = auth::resolve_api_key(p, &cfg).is_some();
        println!("{:<11} {}", p, if have { "API key found" } else { "no API key" });
    }
    println!("safety      {:?}", s.config.safety.mode);
    println!(
        "instructions {}",
        session_info::instructions_status(&s, proneia_core::proneia_home().as_deref(), workspace)
    );
    println!("plugins     {}", s.config.plugins.iter().filter(|p| p.enabled).map(|p| p.name.as_str()).collect::<Vec<_>>().join(", "));
    let mcp = proneia_mcp::McpHub::offline(proneia_core::proneia_home(), workspace);
    println!("mcp         {} (`proneia mcp` checks them)", mcp.configured().join(", "));
    Ok(())
}

fn demo(speed: f32) -> Result<()> {
    let ui = proneia_protocol::config::UiConfig::default();
    let tui = Tui::new(Theme::from_config(&ui)?, TuiOptions::from_config(&ui))?;
    let rt = tokio::runtime::Handle::current();
    let r = tokio::task::block_in_place(|| rt.block_on(proneia_tui::demo::run(&tui, speed)));
    tui.shutdown();
    r
}

fn sessions(workspace: &Path) -> Result<()> {
    let list = proneia_core::list_sessions(workspace);
    if list.is_empty() {
        println!("No sessions yet in {}", workspace.display());
    }
    for id in &list {
        println!("{id}");
    }
    if !list.is_empty() {
        println!("
Resume one with: proneia --resume <id>");
    }
    Ok(())
}

fn config_cmd(workspace: &Path, init: bool) -> Result<()> {
    if init {
        let dir = workspace.join(".proneia");
        let path = dir.join("config.toml");
        if path.exists() {
            anyhow::bail!("{} already exists", path.display());
        }
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&path, STARTER_CONFIG)?;
        println!("Wrote {}", path.display());
        return Ok(());
    }
    let s = load_settings(workspace)?;
    print!("{}", toml_string(&s.config)?);
    Ok(())
}

fn toml_string(c: &proneia_protocol::Config) -> Result<String> {
    // Round-trip through JSON so the CLI needs no direct toml dependency.
    let v = serde_json::to_value(c)?;
    Ok(serde_json::to_string_pretty(&v)?)
}

const STARTER_CONFIG: &str = r#"# Proneia project config. Global defaults live in ~/.proneia/config.toml.

# provider:model. claude-code uses your Claude subscription via the Claude Code CLI.
model = "claude-code:opus"

# Commands `finish` runs as the task's final checks.
final_checks = []

[chain]
initial_max = 8      # starting steps per chain; adapts with the clean-chain rate
max_steps = 12
timeout_secs = 600

[safety]
mode = "ask-irreversible"   # ask-mutating | ask-irreversible | autonomous

[ui]
theme = "starlight"         # starlight | ember | ash | mono | path/to/theme.toml

# MCP connectors live in .mcp.json (this project) or ~/.proneia/mcp.json:
#   proneia mcp add fs npx -y @modelcontextprotocol/server-filesystem .

# [[plugins]]
# name = "guard"
# command = "node"
# args = ["examples/plugins/ts-guard/dist/index.js"]
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_for(model: &str) -> Settings {
        let mut s = Settings { config: proneia_protocol::Config::default(), agent: Default::default(), model_set: false };
        s.config.model = model.to_string();
        s.agent.generate = true;
        s
    }

    #[test]
    fn web_settings_decide_claudes_own_search() {
        let web_search = |s: &Settings, p: &str| s.config.providers.get(p).and_then(|c| c.web_search);
        // Unset or `claude`: left to the adapter (on for Claude models).
        for search in [None, Some("claude")] {
            let mut s = settings_for("claude-oauth:opus");
            s.agent.web.search = search.map(str::to_string);
            apply_native_search(&mut s);
            assert_eq!(web_search(&s, "claude-oauth"), None);
        }
        // A named provider, `off` or no web at all: off everywhere Claude.
        for (search, enabled) in [(Some("brave"), true), (Some("off"), true), (None, false)] {
            let mut s = settings_for("claude-oauth:opus");
            s.agent.web.search = search.map(str::to_string);
            s.agent.web.enabled = enabled;
            s.config.providers.insert(
                "work".into(),
                proneia_protocol::config::ProviderConfig { kind: Some("anthropic".into()), ..Default::default() },
            );
            apply_native_search(&mut s);
            for p in ["anthropic", "claude-oauth", "work"] {
                assert_eq!(web_search(&s, p), Some(false), "{p} with {search:?}");
            }
        }
        // A provider's own setting wins.
        let mut s = settings_for("anthropic:opus");
        s.agent.web.search = Some("brave".into());
        s.config.providers.insert(
            "anthropic".into(),
            proneia_protocol::config::ProviderConfig { web_search: Some(true), ..Default::default() },
        );
        apply_native_search(&mut s);
        assert_eq!(web_search(&s, "anthropic"), Some(true));
    }

    #[test]
    fn default_model_is_the_last_used_while_its_provider_is_signed_in() {
        let ready = |ps: &[&str]| ps.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        assert_eq!(
            default_model(Some("openai:gpt-5-mini"), &ready(&["claude-oauth", "openai"])).as_deref(),
            Some("openai:gpt-5-mini")
        );
        // The last provider is gone: the first signed-in provider's first model.
        assert_eq!(
            default_model(Some("claude-code:opus"), &ready(&["claude-oauth"])).as_deref(),
            Some("claude-oauth:opus")
        );
        assert_eq!(default_model(None, &ready(&["gemini"])).as_deref(), Some("gemini:gemini-3-pro"));
        assert_eq!(default_model(Some("claude-code:opus"), &[]), None);
    }

    #[test]
    fn last_model_round_trips_through_its_file() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(read_last_model(Some(home.path())), None);
        save_last_model(Some(home.path()), "claude-oauth:sonnet");
        assert_eq!(read_last_model(Some(home.path())).as_deref(), Some("claude-oauth:sonnet"));
    }

    #[test]
    fn model_picker_rows_carry_route_auth_and_current() {
        let specs = ["claude-code:opus", "anthropic:claude-opus-4-8", "ollama:qwen3:8b"];
        let items = model_pick_items(&specs, "claude-code:opus");
        let rows: Vec<(&str, Vec<&str>)> = items
            .iter()
            .map(|i| (i.label.as_str(), i.columns.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("Opus 5.5", vec!["claude-code", "subscription", "current"]),
                ("Opus 4.8", vec!["anthropic", "api key"]),
                ("qwen3:8b", vec!["ollama", "local"]),
            ]
        );
        assert!(items.iter().all(|i| i.hint.is_empty()));
    }

    #[test]
    fn think_picker_lists_the_models_own_levels_and_marks_the_current() {
        use proneia_protocol::config::ThinkingEffort;
        let opts = proneia_models::thinking::thinking_options("openai", "gpt-5.5");
        let (items, efforts) = think_pick_items(&opts, ThinkingEffort::Medium, false);
        assert_eq!(items.len(), efforts.len() + 1);
        assert_eq!(items[0].label, "default (medium)");
        let medium = items.iter().find(|i| i.label == "medium").unwrap();
        assert_eq!(medium.columns, vec!["balanced".to_string(), "current".to_string()]);
        assert!(items.iter().any(|i| i.label == "none") && items.iter().any(|i| i.label == "minimal"));
        assert_eq!(items.last().unwrap().columns, vec!["hidden, choose to show".to_string()]);
        // A level the model lacks marks the nearest one it has.
        let claude = proneia_models::thinking::thinking_options("claude-code", "opus");
        let (items, _) = think_pick_items(&claude, ThinkingEffort::Off, false);
        let low = items.iter().find(|i| i.label == "low").unwrap();
        assert_eq!(low.columns.last().unwrap(), "current");
        assert_eq!(level_names(&opts), "default, none, minimal, low, medium, high, xhigh");
        let c = proneia_protocol::Config::default();
        assert_eq!(thinking_summary("claude-code:opus", &c), "effort: default (medium)");
    }

    #[test]
    fn last_thinking_round_trips_and_skills_are_found_mid_message() {
        use proneia_protocol::config::ThinkingEffort;
        let home = tempfile::tempdir().unwrap();
        assert_eq!(read_last_thinking(Some(home.path())), None);
        save_last_thinking(Some(home.path()), ThinkingEffort::XHigh);
        assert_eq!(read_last_thinking(Some(home.path())), Some(ThinkingEffort::XHigh));
        let names = ["review", "skill-builder"];
        assert_eq!(
            mentioned_skills("fix it, then /review. Also /review and /src/x /skill-builder", &names),
            vec!["review".to_string(), "skill-builder".to_string()]
        );
        assert!(mentioned_skills("no/review here", &names).is_empty());
    }

    #[test]
    fn generation_needs_a_provider_with_plain_text_side_calls() {
        let mut c = proneia_protocol::Config::default();
        assert!(generation_supported("anthropic:claude-opus-5-5", &c));
        assert!(generation_supported("claude-oauth:opus", &c));
        assert!(!generation_supported("claude-code:opus", &c));
        assert!(!generation_supported("openai:gpt-5", &c));
        assert!(!generation_supported("gemini:gemini-3-pro", &c));
        assert!(!generation_supported("ollama:qwen3:8b", &c));
        // The provider's configured kind decides.
        c.providers.insert(
            "proxy".into(),
            proneia_protocol::config::ProviderConfig { kind: Some("anthropic".into()), ..Default::default() },
        );
        assert!(generation_supported("proxy:claude-x", &c));
    }

    #[test]
    fn build_parts_registers_generate_unless_turned_off() {
        let ws = tempfile::tempdir().unwrap();
        let parts = build_parts(
            &settings_for("anthropic:claude-sonnet-5-5"),
            ws.path(),
            Vec::new(),
            ModeCell::new(PermissionMode::AskMutating),
        )
        .unwrap();
        assert!(parts.generate.is_some());
        let mut off = settings_for("anthropic:claude-sonnet-5-5");
        off.agent.generate = false;
        let parts = build_parts(
            &off,
            ws.path(),
            Vec::new(),
            ModeCell::new(PermissionMode::AskMutating),
        )
        .unwrap();
        assert!(parts.generate.is_none());
        // Opt-in: the default settings leave it out.
        let mut default = Settings { config: proneia_protocol::Config::default(), agent: Default::default(), model_set: false };
        default.config.model = "anthropic:claude-sonnet-5-5".into();
        assert!(
            build_parts(
                &default,
                ws.path(),
                Vec::new(),
                ModeCell::new(PermissionMode::AskMutating)
            )
            .unwrap()
            .generate
            .is_none()
        );
    }

    #[test]
    fn build_parts_offers_the_web_steps_unless_turned_off_or_taken() {
        struct PluginFetch;
        #[async_trait::async_trait]
        impl Extension for PluginFetch {
            fn name(&self) -> &str {
                "mine"
            }
            fn tools(&self) -> Vec<proneia_protocol::ToolSpec> {
                vec![proneia_protocol::ToolSpec {
                    name: "fetch".into(),
                    description: "mine".into(),
                    args_schema: serde_json::Value::Null,
                    side_effect: SideEffect::Compensable,
                    observe: false,
                }]
            }
        }
        let ws = tempfile::tempdir().unwrap();
        let mode = || ModeCell::new(PermissionMode::AskMutating);
        let tools = |p: &Parts| -> Vec<(String, SideEffect)> {
            p.extensions.iter().flat_map(|e| e.tools()).filter(|t| t.name != "skill").map(|t| (t.name, t.side_effect)).collect()
        };
        let s = settings_for("anthropic:claude-sonnet-5-5");
        let parts = build_parts(&s, ws.path(), Vec::new(), mode()).unwrap();
        assert_eq!(tools(&parts), [("fetch".into(), SideEffect::ReadOnly), ("search".into(), SideEffect::ReadOnly)]);
        let step: Step = serde_json::from_str(r#"{"id":"s1","do":"fetch","url":"https://example.com"}"#).unwrap();
        assert_eq!(parts.executor.classifier().classify(&step), SideEffect::ReadOnly);

        let mut off = s.clone();
        off.agent.web.enabled = false;
        assert!(tools(&build_parts(&off, ws.path(), Vec::new(), mode()).unwrap()).is_empty());

        let parts = build_parts(&s, ws.path(), vec![Arc::new(PluginFetch)], mode()).unwrap();
        assert_eq!(tools(&parts), [("fetch".into(), SideEffect::Compensable), ("search".into(), SideEffect::ReadOnly)]);
    }

    #[tokio::test]
    async fn a_fetch_chain_runs_end_to_end() {
        use proneia_protocol::{ChainOutcome, ChainRunner, RunContext};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        struct Quiet;
        impl EventSink for Quiet {
            fn emit(&self, _: Event) {}
        }
        // A local page; no real network.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "<html><head><title>Docs</title><script>x()</script></head>\
                    <body><nav>Home</nav><main><h1>Hello</h1><p>Use <code>foo()</code>.</p></main></body></html>";
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
            }
        });
        let ws = tempfile::tempdir().unwrap();
        // Ask-before-changes mode: a fetch changes nothing, so nothing asks.
        // Search is off so a key in this machine's environment is never used.
        let mut s = settings_for("anthropic:claude-sonnet-5-5");
        s.agent.web.search = Some("off".into());
        let parts = build_parts(
            &s,
            ws.path(),
            Vec::new(),
            ModeCell::new(PermissionMode::AskMutating),
        )
        .unwrap();
        struct Refuse;
        #[async_trait::async_trait]
        impl Approver for Refuse {
            async fn approve(&self, _: &str, _: &proneia_protocol::Chain, _: &str) -> bool {
                false
            }
        }
        let chain = serde_json::from_str(&format!(
            r#"{{"steps":[{{"id":"s1","do":"fetch","url":"http://{addr}/docs"}},{{"id":"s2","do":"search","query":"x"}}]}}"#
        ))
        .unwrap();
        let cancel = Cancel::new();
        let cx = RunContext { chain_id: "c1", max_steps: 8, events: &Quiet, approver: &Refuse, cancel: &cancel };
        let report = parts.executor.run(chain, cx).await;
        // The fetch ran; the unconfigured search is the surprise.
        assert!(matches!(report.outcome, ChainOutcome::Surprise { .. }), "{}", report.model_text);
        let shown = &report.steps[0].output.as_ref().unwrap().shown;
        assert!(shown.starts_with(&format!("fetched http://{addr}/docs (200 text/html as markdown, ")), "{shown}");
        assert!(shown.contains("\ntitle: Docs\nsaved: .proneia/logs/web/127.0.0.1-"), "{shown}");
        assert!(shown.ends_with("\n\n# Hello\n\nUse `foo()`."), "{shown}");
        assert!(report.model_text.contains("web search is turned off"), "{}", report.model_text);
    }

    #[test]
    fn screenshot_is_offered_unless_turned_off() {
        let ws = tempfile::tempdir().unwrap();
        let s = settings_for("anthropic:claude-sonnet-5-5");
        let parts = build_parts(&s, ws.path(), Vec::new(), ModeCell::new(PermissionMode::AskMutating)).unwrap();
        assert!(parts.screenshot.is_some());
        let agent = make_agent(&s, &parts, ws.path(), None).unwrap();
        assert!(agent.system_prompt().contains("| `screenshot` |"));
        assert!(agent.system_prompt().contains("## From extension `screenshot`"));

        let mut off = s.clone();
        off.config.browser.screenshot = false;
        let parts = build_parts(&off, ws.path(), Vec::new(), ModeCell::new(PermissionMode::AskMutating)).unwrap();
        assert!(parts.screenshot.is_none());
        let agent = make_agent(&off, &parts, ws.path(), None).unwrap();
        assert!(!agent.system_prompt().contains("`screenshot`"));
    }

    #[tokio::test]
    async fn the_generator_follows_the_selected_model() {
        let ws = tempfile::tempdir().unwrap();
        let s = settings_for("anthropic:claude-sonnet-5-5");
        let parts = build_parts(
            &s,
            ws.path(),
            Vec::new(),
            ModeCell::new(PermissionMode::AskMutating),
        )
        .unwrap();
        let generate = parts.generate.clone().unwrap();
        assert!(generate.model().is_none(), "no model before an agent is made");

        let agent = make_agent(&s, &parts, ws.path(), None).unwrap();
        assert_eq!(generate.model().map(|m| m.id()).as_deref(), Some("anthropic:claude-sonnet-5-5"));
        assert!(agent.system_prompt().contains("| `generate` |"));

        // A failed switch keeps the working generator.
        let local = settings_for("ollama:qwen3:8b");
        assert!(make_agent(&local, &parts, ws.path(), Some("no-such-session")).is_err());
        assert_eq!(generate.model().map(|m| m.id()).as_deref(), Some("anthropic:claude-sonnet-5-5"));

        // A model without plain-text side calls turns generation off.
        let agent = make_agent(&local, &parts, ws.path(), None).unwrap();
        assert!(generate.model().is_none());
        assert!(!agent.system_prompt().contains("| `generate` |"));
    }
}
