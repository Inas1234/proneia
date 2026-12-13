//! The run-ahead turn loop.
//!
//! One `run` call handles one user message (a task or a follow-up):
//! call the model → parse a chain → run it through the `ChainRunner` →
//! append the call and its result to the log → repeat, until `finish`
//! passes, the model answers in prose, the user cancels, or the turn cap.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use proneia_protocol::event::NoticeLevel;
use proneia_protocol::schema::chain_schema;
use proneia_protocol::{
    Approver, Cancel, Chain, ChainOutcome, ChainReport, ChainRunner, CheckpointBackend,
    CheckpointId, Config, Event, EventSink, Extension, FeedItem, Image, Message, MessageContent,
    ModelAdapter, ModelError, ModelOutput, ModelRequest, ModelResponse, RestoreSummary, Role,
    RunContext, SessionStats, Step, StepFeed, StepStatus, StreamSink, StreamedRun, Tier, Usage,
};
use serde_json::{Map, Value};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::adaptive::{Adjustment, ChainLength, ModelsStore};
use crate::config::{AgentOptions, Settings, proneia_home};
use crate::masking::{
    KEEP_RECENT, MAX_LIVE_IMAGES, MAX_RESULT_IMAGES, estimate_tokens, live_images, mask_old_images,
    mask_old_outputs,
};
use crate::meter::UsageMeter;
use crate::notes::{append_note, surprise_note};
use crate::instructions::{Instructions, MAX_INSTRUCTION_BYTES, load_instructions};
use crate::prompt::{PromptInputs, REPO_MAP_LINES, load_notes, render_system_prompt, repo_map};
use crate::session::{SessionHeader, SessionLog, SessionRecord, read_records, session_path};
use crate::stream::StepExtractor;

/// Turns model text into chain JSON (tier C, and a safety net for every
/// tier). The models crate owns the real, tolerant parser; inject it with
/// [`AgentBuilder::parser`]. Returns a short error for the repair request.
pub type ChainParser = Arc<dyn Fn(&str) -> Result<Value, String> + Send + Sync>;

/// Backoff for retryable model errors (rate limits, overload, network).
#[derive(Debug, Clone, PartialEq)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 4,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    fn delay(&self, attempt: u32, retry_after_secs: Option<u64>) -> Duration {
        if let Some(s) = retry_after_secs {
            // The provider knows best, within reason.
            return Duration::from_secs(s.min(300));
        }
        let exp = self.base_delay.saturating_mul(2u32.saturating_pow(attempt));
        exp.min(self.max_delay)
    }
}

/// Why a `run` call returned.
#[derive(Debug, Clone, PartialEq)]
pub enum RunOutcome {
    /// A `finish` step ran and the final checks passed.
    Finished {
        summary: String,
    },
    /// The model answered in prose with no chain; it is the user's turn.
    Reply {
        text: String,
    },
    Cancelled,
    /// The per-run turn cap was reached.
    MaxTurns {
        turns: u32,
    },
    /// The user or a hook declined a chain.
    Declined {
        reason: String,
    },
    /// The model's output could not be parsed, even after one repair request.
    Unparseable {
        error: String,
    },
}

/// Result of [`Agent::undo_last_chain`].
#[derive(Debug, Clone, PartialEq)]
pub struct UndoOutcome {
    pub chain_id: String,
    pub restored_to: CheckpointId,
    pub summary: RestoreSummary,
}

pub struct AgentBuilder {
    config: Config,
    options: AgentOptions,
    model: Arc<dyn ModelAdapter>,
    runner: Arc<dyn ChainRunner>,
    extensions: Vec<Arc<dyn Extension>>,
    checkpoints: Option<Arc<dyn CheckpointBackend>>,
    workspace: PathBuf,
    home: Option<PathBuf>,
    parser: Option<ChainParser>,
    retry: RetryPolicy,
    persist: bool,
    dispatch_to_extensions: bool,
    session_id: Option<String>,
    meter: Option<Arc<UsageMeter>>,
}

impl AgentBuilder {
    pub fn new(config: Config, model: Arc<dyn ModelAdapter>, runner: Arc<dyn ChainRunner>) -> Self {
        Self {
            config,
            options: AgentOptions::default(),
            model,
            runner,
            extensions: Vec::new(),
            checkpoints: None,
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            home: proneia_home(),
            parser: None,
            retry: RetryPolicy::default(),
            persist: true,
            dispatch_to_extensions: true,
            session_id: None,
            meter: None,
        }
    }

    /// Model calls made on the agent's behalf outside its own turns (for
    /// example by a `generate` step) are recorded here and folded into the
    /// session stats after each chain.
    pub fn usage_meter(mut self, meter: Arc<UsageMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    /// Config and agent options from [`crate::load_settings`].
    pub fn from_settings(
        settings: Settings,
        model: Arc<dyn ModelAdapter>,
        runner: Arc<dyn ChainRunner>,
    ) -> Self {
        Self::new(settings.config, model, runner).options(settings.agent)
    }

    pub fn options(mut self, o: AgentOptions) -> Self {
        self.options = o;
        self
    }
    /// Force one step per chain: the standard-loop arm of a comparison.
    pub fn baseline(mut self, on: bool) -> Self {
        self.options.baseline = on;
        self
    }
    pub fn max_turns(mut self, n: u32) -> Self {
        self.options.max_turns = n.max(1);
        self
    }
    pub fn workspace(mut self, ws: impl Into<PathBuf>) -> Self {
        self.workspace = ws.into();
        self
    }
    pub fn extension(mut self, e: Arc<dyn Extension>) -> Self {
        self.extensions.push(e);
        self
    }
    pub fn extensions(mut self, e: impl IntoIterator<Item = Arc<dyn Extension>>) -> Self {
        self.extensions.extend(e);
        self
    }
    /// The same backend the executor checkpoints with; enables undo.
    pub fn checkpoints(mut self, c: Arc<dyn CheckpointBackend>) -> Self {
        self.checkpoints = Some(c);
        self
    }
    /// Directory for `models.json` (default `$PRONEIA_HOME` or `~/.proneia`).
    pub fn home(mut self, home: Option<PathBuf>) -> Self {
        self.home = home;
        self
    }
    pub fn parser(
        mut self,
        p: impl Fn(&str) -> Result<Value, String> + Send + Sync + 'static,
    ) -> Self {
        self.parser = Some(Arc::new(p));
        self
    }
    pub fn retry(mut self, r: RetryPolicy) -> Self {
        self.retry = r;
        self
    }
    /// Write the session JSONL and `models.json` (default true).
    pub fn persist(mut self, on: bool) -> Self {
        self.persist = on;
        self
    }
    /// Forward every event to `Extension::on_event` (default true). Turn it
    /// off if something else already fans events out to plugins.
    pub fn dispatch_events_to_extensions(mut self, on: bool) -> Self {
        self.dispatch_to_extensions = on;
        self
    }
    pub fn session_id(mut self, id: impl Into<String>) -> Self {
        self.session_id = Some(id.into());
        self
    }

    /// A new session.
    pub fn build(self) -> Result<Agent> {
        let instructions = if self.options.project_instructions {
            load_instructions(self.home.as_deref(), &absolute(&self.workspace), MAX_INSTRUCTION_BYTES)
        } else {
            Vec::new()
        };
        let mut agent = self.assemble(None)?;
        agent.system = agent.render_prompt(&instructions);
        Ok(agent)
    }

    /// Continue the session `<ws>/.proneia/sessions/<id>.jsonl`: same
    /// system prompt, same message log, stats and chain numbering.
    pub fn resume(mut self, session_id: &str) -> Result<Agent> {
        let ws = absolute(&self.workspace);
        let path = session_path(&ws, session_id);
        let records = read_records(&path)?;
        let header = records
            .iter()
            .find_map(|r| match r {
                SessionRecord::Header(h) => Some(h.clone()),
                _ => None,
            })
            .ok_or_else(|| anyhow!("session {session_id} has no header line"))?;
        self.session_id = Some(session_id.to_string());
        let mut agent = self.assemble(Some(header.system.clone()))?;
        agent.resumed_from = Some(header);
        for r in records {
            agent.replay(r);
        }
        agent.stats.max_chain_len = agent.chain_len.cap();
        Ok(agent)
    }

    fn assemble(self, system: Option<String>) -> Result<Agent> {
        let workspace = absolute(&self.workspace);
        let model_id = self.model.id();
        let store = if self.persist {
            self.home.as_deref().map(ModelsStore::in_home)
        } else {
            None
        };
        let stored = store.as_ref().and_then(|s| s.load(&model_id));
        let chain_len =
            ChainLength::new(&self.config.chain, self.options.baseline, stored.as_ref());
        let tools = offered_tools(&self.extensions, self.model.web_search());
        let schema = chain_schema(&tools);
        let session_id = self
            .session_id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if session_id.is_empty() || session_id.contains(['/', '\\', '.']) {
            bail!("invalid session id {session_id:?}");
        }
        let stats = SessionStats {
            max_chain_len: chain_len.cap(),
            ..Default::default()
        };
        Ok(Agent {
            config: self.config,
            options: self.options,
            model: self.model,
            runner: self.runner,
            extensions: self.extensions,
            checkpoints: self.checkpoints,
            workspace,
            parser: self.parser.unwrap_or_else(|| Arc::new(default_parser)),
            retry: self.retry,
            persist: self.persist,
            dispatch_to_extensions: self.dispatch_to_extensions,
            session_id,
            model_id,
            system: system.unwrap_or_default(),
            chain_schema: schema,
            log: Vec::new(),
            stats,
            chain_len,
            store,
            next_chain: 1,
            session_log: None,
            ext_tx: None,
            started: false,
            begin: None,
            meter: self.meter,
            resumed_from: None,
            pending_notes: Vec::new(),
            pending_events: Vec::new(),
            rechecks: Default::default(),
            undo_stack: Vec::new(),
        })
    }
}

fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Used when no parser is injected: a bare JSON object, or the first
/// fenced ```json block.
pub fn default_parser(text: &str) -> Result<Value, String> {
    let t = text.trim();
    let body = match t.find("```json") {
        Some(i) => {
            let rest = &t[i + 7..];
            rest.split("```").next().unwrap_or(rest)
        }
        None => t,
    };
    match serde_json::from_str::<Value>(body.trim()) {
        Ok(v) if v.get("steps").is_some() => Ok(v),
        Ok(_) => Err("JSON found but it has no `steps`".into()),
        Err(e) => Err(format!("invalid JSON: {e}")),
    }
}

/// Did the model mean to send a chain (as opposed to prose for the user)?
pub fn looks_like_chain(text: &str) -> bool {
    let t = text.trim_start();
    text.contains("\"steps\"")
        || text.contains("```json")
        || t.starts_with('{')
        || t.starts_with('[')
}

pub struct Agent {
    config: Config,
    options: AgentOptions,
    model: Arc<dyn ModelAdapter>,
    runner: Arc<dyn ChainRunner>,
    extensions: Vec<Arc<dyn Extension>>,
    checkpoints: Option<Arc<dyn CheckpointBackend>>,
    workspace: PathBuf,
    parser: ChainParser,
    retry: RetryPolicy,
    persist: bool,
    dispatch_to_extensions: bool,
    session_id: String,
    model_id: String,
    /// The stable prefix: rendered once, byte-identical for the session.
    system: String,
    chain_schema: Value,
    log: Vec<Message>,
    stats: SessionStats,
    chain_len: ChainLength,
    store: Option<ModelsStore>,
    next_chain: u32,
    session_log: Option<Arc<SessionLog>>,
    ext_tx: Option<UnboundedSender<Event>>,
    started: bool,
    /// `begin_task` running in the background while the first model call is
    /// in flight; awaited before anything touches checkpoints.
    begin: Option<tokio::task::JoinHandle<Result<()>>>,
    /// Side calls (see [`AgentBuilder::usage_meter`]).
    meter: Option<Arc<UsageMeter>>,
    resumed_from: Option<SessionHeader>,
    /// `[harness]` lines prepended to the next user message.
    pending_notes: Vec<String>,
    /// Events produced outside `run` (e.g. by `set_chain_cap`).
    pending_events: Vec<Event>,
    /// Steps of the running chain that only re-check what it wrote; they
    /// don't count as saved calls (see [`crate::savings`]).
    rechecks: std::collections::HashSet<String>,
    /// `(chain id, checkpoint before its first kept mutation)`, newest last.
    undo_stack: Vec<(String, CheckpointId)>,
}

impl Agent {
    pub fn builder(
        config: Config,
        model: Arc<dyn ModelAdapter>,
        runner: Arc<dyn ChainRunner>,
    ) -> AgentBuilder {
        AgentBuilder::new(config, model, runner)
    }

    /// Shorthand for `builder.resume(session_id)`.
    pub fn resume(builder: AgentBuilder, session_id: &str) -> Result<Agent> {
        builder.resume(session_id)
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }
    /// The model adapter this agent calls.
    pub fn model(&self) -> Arc<dyn ModelAdapter> {
        self.model.clone()
    }
    pub fn stats(&self) -> &SessionStats {
        &self.stats
    }
    pub fn system_prompt(&self) -> &str {
        &self.system
    }
    pub fn log(&self) -> &[Message] {
        &self.log
    }
    pub fn chain_cap(&self) -> u32 {
        self.chain_len.cap()
    }
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }
    pub fn config(&self) -> &Config {
        &self.config
    }
    /// The JSONL file this session is (or will be) written to.
    pub fn session_path(&self) -> PathBuf {
        session_path(&self.workspace, &self.session_id)
    }

    /// Set the steps-per-chain cap by hand (clamped to `1..=max_steps`).
    /// Adaptation continues from the new value. Ignored in baseline mode.
    /// The model learns about the change with the next user message.
    pub fn set_chain_cap(&mut self, n: u32) -> u32 {
        if let Some(adj) = self.chain_len.set(n) {
            self.on_cap_change(adj);
            self.pending_notes.push(cap_line(adj.to));
            self.save_model_record();
        }
        self.chain_len.cap()
    }

    fn on_cap_change(&mut self, adj: Adjustment) {
        self.stats.max_chain_len = adj.to;
        self.pending_events.push(Event::ChainLengthAdjusted {
            from: adj.from,
            to: adj.to,
            clean_rate: adj.clean_rate,
        });
    }

    /// Restore the workspace to before the most recent chain that left
    /// changes behind. Repeated calls walk further back. Needs the
    /// checkpoint backend shared with the executor ([`AgentBuilder::checkpoints`]).
    /// Returns `Ok(None)` when there is nothing to undo.
    pub async fn undo_last_chain(&mut self, events: &dyn EventSink) -> Result<Option<UndoOutcome>> {
        let Some((chain_id, cp)) = self.undo_stack.last().cloned() else {
            return Ok(None);
        };
        let Some(backend) = self.checkpoints.clone() else {
            bail!(
                "cannot undo chain {chain_id}: the agent has no checkpoint backend; checkpoint {cp} holds the workspace from before it"
            );
        };
        self.await_begin().await?;
        let summary = backend.restore(&cp).await?;
        self.undo_stack.pop();
        self.open_outputs();
        let sink = self.fanout(events);
        sink.emit(Event::RolledBack {
            chain_id: chain_id.clone(),
            to: cp.clone(),
            description: format!("undo: workspace restored to before chain {chain_id}"),
        });
        self.pending_notes.push(format!(
            "[harness] The user undid chain {chain_id}: the workspace is back to how it was before that chain ran."
        ));
        Ok(Some(UndoOutcome {
            chain_id,
            restored_to: cp,
            summary,
        }))
    }

    /// End the session: the runner drops its checkpoint namespace (undo is
    /// no longer possible), and logs are flushed.
    pub async fn end_session(&mut self) -> Result<()> {
        self.save_model_record();
        if let Some(l) = &self.session_log {
            l.flush();
        }
        if self.started {
            self.started = false;
            self.undo_stack.clear();
            // A failed setup has nothing to tear down beyond what end_task
            // already tolerates; still wait so the two never overlap.
            if let Err(e) = self.await_begin().await {
                tracing::warn!("checkpoint setup had failed: {e:#}");
            }
            self.runner.end_task().await?;
        }
        Ok(())
    }

    fn render_prompt(&self, instructions: &[Instructions]) -> String {
        let native_web_search = self.model.web_search();
        let tools = offered_tools(&self.extensions, native_web_search);
        let predicates: Vec<_> = self
            .extensions
            .iter()
            .flat_map(|e| e.predicates())
            .collect();
        let ext_prompts: Vec<(String, String)> = self
            .extensions
            .iter()
            .filter_map(|e| e.system_prompt().map(|p| (e.name().to_string(), p)))
            .collect();
        let map = if self.config.context.repo_map {
            repo_map(&self.workspace, REPO_MAP_LINES)
        } else {
            None
        };
        let notes = if self.config.context.load_notes {
            load_notes(&self.workspace)
        } else {
            None
        };
        render_system_prompt(&PromptInputs {
            workspace: &self.workspace,
            config: &self.config,
            tier: self.model.tier(),
            chain_cap: self.chain_len.cap(),
            tools: &tools,
            predicates: &predicates,
            extension_prompts: &ext_prompts,
            repo_map: map.as_deref(),
            notes: notes.as_deref(),
            instructions,
            native_web_search,
        })
    }

    /// Rebuild state from one session record (resume).
    fn replay(&mut self, r: SessionRecord) {
        match r {
            SessionRecord::Header(_) => {}
            SessionRecord::Log(m) => append_message(&mut self.log, m),
            SessionRecord::Event(e) => match e {
                Event::StatsUpdated { stats } | Event::TaskFinished { stats, .. } => {
                    self.stats = stats
                }
                Event::ChainParsed { chain_id, .. }
                | Event::ChainStepParsed { chain_id, .. }
                | Event::ChainRejected { chain_id, .. } => self.saw_chain_id(&chain_id),
                Event::ChainFinished { report } => {
                    self.saw_chain_id(&report.chain_id);
                    if let Some(t) = undo_target(&report) {
                        self.undo_stack.push(t);
                    }
                }
                Event::RolledBack { chain_id, to, .. }
                    if self
                        .undo_stack
                        .last()
                        .is_some_and(|(c, t)| *c == chain_id && *t == to) =>
                {
                    self.undo_stack.pop();
                }
                _ => {}
            },
        }
    }

    fn saw_chain_id(&mut self, id: &str) {
        if let Some(n) = id.strip_prefix('c').and_then(|n| n.parse::<u32>().ok()) {
            self.next_chain = self.next_chain.max(n + 1);
        }
    }

    fn next_chain_id(&mut self) -> String {
        let id = format!("c{}", self.next_chain);
        self.next_chain += 1;
        id
    }

    fn open_outputs(&mut self) {
        if self.persist && self.session_log.is_none() {
            match SessionLog::open(self.session_path()) {
                Ok(l) => {
                    if self.resumed_from.is_none() {
                        l.header(&SessionHeader {
                            session_id: self.session_id.clone(),
                            model: self.model_id.clone(),
                            workspace: self.workspace.display().to_string(),
                            created_unix: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0),
                            system: self.system.clone(),
                        });
                    }
                    self.session_log = Some(Arc::new(l));
                }
                Err(e) => tracing::warn!("cannot open session log: {e}"),
            }
        }
        if self.dispatch_to_extensions && self.ext_tx.is_none() && !self.extensions.is_empty() {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
            let exts = self.extensions.clone();
            tokio::spawn(async move {
                while let Some(e) = rx.recv().await {
                    for x in &exts {
                        x.on_event(&e).await;
                    }
                }
            });
            self.ext_tx = Some(tx);
        }
    }

    fn fanout<'a>(&self, user: &'a dyn EventSink) -> Fanout<'a> {
        Fanout {
            user,
            log: self.session_log.clone(),
            ext: self.ext_tx.clone(),
            finished: Mutex::new(HashSet::new()),
        }
    }

    fn push_log(&mut self, m: Message) {
        if let Some(l) = &self.session_log {
            l.message(&m);
        }
        append_message(&mut self.log, m);
    }

    fn save_model_record(&self) {
        if let Some(store) = &self.store
            && self.chain_len.persists()
            && let Err(e) = store.save(&self.model_id, &self.chain_len.to_record())
        {
            tracing::warn!("cannot save {}: {e}", store.path().display());
        }
    }

    /// Count model calls recorded on the usage meter as turns of their own.
    fn fold_side_calls(&mut self, sink: &Fanout<'_>) {
        let Some(meter) = &self.meter else { return };
        for call in meter.drain() {
            self.stats.turns += 1;
            add_usage(&mut self.stats, &call.usage);
            sink.emit(Event::TurnFinished {
                turn: self.stats.turns,
                usage: call.usage,
                latency_ms: call.latency_ms,
            });
        }
    }

    /// Wait for the background `begin_task`, if it is still pending.
    async fn await_begin(&mut self) -> Result<()> {
        match self.begin.take() {
            None => Ok(()),
            Some(h) => match h.await {
                Ok(r) => r,
                Err(e) => Err(anyhow!("checkpoint setup task failed: {e}")),
            },
        }
    }

    /// Handle one user message: a new task or a follow-up in this session.
    /// The caller owns `cancel` and should `reset()` it before each run.
    pub async fn run(
        &mut self,
        user_text: &str,
        events: &dyn EventSink,
        approver: &dyn Approver,
        cancel: &Cancel,
    ) -> Result<RunOutcome> {
        let t0 = Instant::now();
        self.open_outputs();
        let sink = self.fanout(events);
        if !self.started {
            // Checkpoint setup (a shadow repo and a full `git add` on a fresh
            // workspace) overlaps the first model call; it is awaited before
            // the first chain runs.
            let runner = self.runner.clone();
            let id = self.session_id.clone();
            self.begin = Some(tokio::spawn(async move { runner.begin_task(&id).await }));
            self.started = true;
            match &self.resumed_from {
                None => sink.emit(Event::SessionStarted {
                    session_id: self.session_id.clone(),
                    model: self.model_id.clone(),
                    cwd: self.workspace.display().to_string(),
                    max_chain_len: self.chain_len.cap(),
                }),
                Some(h) => {
                    let mut msg = format!(
                        "resumed session {} ({} messages)",
                        self.session_id,
                        self.log.len()
                    );
                    if h.model != self.model_id {
                        msg.push_str(&format!(
                            "; it was started with {}, now using {}",
                            h.model, self.model_id
                        ));
                    }
                    sink.emit(Event::Notice {
                        level: NoticeLevel::Info,
                        message: msg,
                    });
                }
            }
        }
        for e in std::mem::take(&mut self.pending_events) {
            sink.emit(e);
        }
        let out = self.run_inner(user_text, &sink, approver, cancel).await;
        self.stats.wall_ms += t0.elapsed().as_millis() as u64;
        sink.emit(Event::StatsUpdated {
            stats: self.stats.clone(),
        });
        self.save_model_record();
        if let Some(l) = &self.session_log {
            l.flush();
        }
        out
    }

    async fn run_inner(
        &mut self,
        user_text: &str,
        sink: &Fanout<'_>,
        approver: &dyn Approver,
        cancel: &Cancel,
    ) -> Result<RunOutcome> {
        sink.emit(Event::UserMessage {
            text: user_text.to_string(),
        });
        let mut text = std::mem::take(&mut self.pending_notes).join("\n");
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(user_text);
        self.push_log(Message::user(text));

        let mut turns = 0u32;
        let mut repaired = false;
        loop {
            if cancel.is_cancelled() {
                return Ok(RunOutcome::Cancelled);
            }
            if turns >= self.options.max_turns {
                sink.emit(Event::Notice {
                    level: NoticeLevel::Warn,
                    message: format!("stopped after {turns} model calls (agent.max_turns)"),
                });
                return Ok(RunOutcome::MaxTurns { turns });
            }
            self.maybe_mask(sink);
            let (resp, live) = match self.call_model(sink, approver, cancel).await {
                Ok(r) => r,
                Err(CallError::Cancelled) => return Ok(RunOutcome::Cancelled),
                Err(CallError::Failed(e)) => {
                    sink.emit(Event::Error {
                        message: format!("{e:#}"),
                    });
                    return Err(e);
                }
            };
            turns += 1;
            match self.interpret(resp.output) {
                Parsed::Prose(text) => {
                    if let Some(l) = live {
                        let why = "the model answered in prose instead of finishing the chain";
                        if let Err(e) = end_live(l, sink, why.into()).await {
                            return Err(begin_failed(sink, e));
                        }
                    }
                    self.push_log(Message::assistant(text.clone()));
                    sink.emit(Event::AssistantText { text: text.clone() });
                    return Ok(RunOutcome::Reply { text });
                }
                Parsed::Invalid {
                    assistant,
                    call_id,
                    error,
                } => {
                    // A chain that streamed in keeps its id; the runner has
                    // undone any step that already ran.
                    match live {
                        Some(l) => {
                            if let Err(e) = end_live(l, sink, error.clone()).await {
                                return Err(begin_failed(sink, e));
                            }
                        }
                        None => {
                            let chain_id = self.next_chain_id();
                            sink.emit(Event::ChainRejected {
                                chain_id,
                                errors: vec![error.clone()],
                            });
                        }
                    }
                    self.push_log(Message {
                        role: Role::Assistant,
                        content: assistant,
                    });
                    let msg = if repaired {
                        format!(
                            "Your reply still could not be parsed as a chain ({error}). Stopping here."
                        )
                    } else {
                        repair_message(&error, self.model.tier())
                    };
                    match call_id {
                        Some(id) => self.push_log(Message {
                            role: Role::User,
                            content: MessageContent::ChainResult {
                                call_id: Some(id),
                                text: msg,
                                is_error: true,
                                images: Vec::new(),
                            },
                        }),
                        None if !repaired => self.push_log(Message::user(msg)),
                        None => {}
                    }
                    if repaired {
                        sink.emit(Event::Error {
                            message: format!("the model's reply could not be parsed: {error}"),
                        });
                        return Ok(RunOutcome::Unparseable { error });
                    }
                    repaired = true;
                }
                Parsed::Chain {
                    chain,
                    input,
                    call_id,
                } => {
                    repaired = false;
                    let done = match live {
                        Some(l) => {
                            self.run_streamed_chain(l, chain, input, call_id, sink, cancel)
                                .await
                        }
                        None => match self.await_begin().await {
                            Ok(()) => Ok(self
                                .run_chain(chain, input, call_id, sink, approver, cancel)
                                .await),
                            Err(e) => Err(e),
                        },
                    };
                    match done {
                        Ok(Some(done)) => return Ok(done),
                        Ok(None) => {}
                        Err(e) => return Err(begin_failed(sink, e)),
                    }
                }
            }
        }
    }

    /// Run one parsed chain; `Some` ends the run.
    async fn run_chain(
        &mut self,
        chain: Chain,
        input: Value,
        call_id: Option<String>,
        sink: &Fanout<'_>,
        approver: &dyn Approver,
        cancel: &Cancel,
    ) -> Option<RunOutcome> {
        let chain_id = self.next_chain_id();
        let mut chain = chain;
        let cap = self.chain_len.cap() as usize;
        let cut = cut_over_cap(&mut chain, cap);
        sink.emit(Event::ChainParsed {
            chain_id: chain_id.clone(),
            chain: chain.clone(),
        });
        self.push_log(Message {
            role: Role::Assistant,
            content: MessageContent::ChainCall {
                call_id: call_id.clone(),
                input,
            },
        });
        let cx = RunContext {
            chain_id: &chain_id,
            max_steps: self.chain_len.cap(),
            events: sink,
            approver,
            cancel,
        };
        self.rechecks = crate::savings::recheck_steps(&chain);
        let report = self.runner.run(chain, cx).await;
        self.after_chain(chain_id, report, cut, cap, call_id, sink, cancel)
    }

    /// Run a chain whose steps already started streaming to the runner
    /// while the model wrote it; `Err` if checkpoint setup failed.
    async fn run_streamed_chain(
        &mut self,
        live: Live<'_>,
        chain: Chain,
        input: Value,
        call_id: Option<String>,
        sink: &Fanout<'_>,
        cancel: &Cancel,
    ) -> Result<Option<RunOutcome>> {
        let mut live = live;
        if let Some(e) = live.begin_error() {
            return Err(e);
        }
        let chain_id = live.chain_id.clone();
        let mut chain = chain;
        let cap = self.chain_len.cap() as usize;
        let cut = cut_over_cap(&mut chain, cap);
        sink.emit(Event::ChainParsed {
            chain_id: chain_id.clone(),
            chain: chain.clone(),
        });
        self.push_log(Message {
            role: Role::Assistant,
            content: MessageContent::ChainCall {
                call_id: call_id.clone(),
                input,
            },
        });
        self.rechecks = crate::savings::recheck_steps(&chain);
        let report = match live.finish(Ok(chain.clone())).await? {
            StreamedRun::Chain(r) => r,
            StreamedRun::NoChain { report } => report.unwrap_or_else(|| ChainReport {
                chain_id: chain_id.clone(),
                note: chain.note.clone(),
                atomic: chain.atomic,
                steps: Vec::new(),
                outcome: ChainOutcome::Rejected {
                    errors: vec!["the runner did not run the chain".into()],
                },
                duration_ms: 0,
                model_text: String::new(),
            }),
        };
        Ok(self.after_chain(chain_id, report, cut, cap, call_id, sink, cancel))
    }

    /// Stats, notes, undo and the model-facing result of a chain that ran.
    #[allow(clippy::too_many_arguments)]
    fn after_chain(
        &mut self,
        chain_id: String,
        report: ChainReport,
        cut: Vec<String>,
        cap: usize,
        call_id: Option<String>,
        sink: &Fanout<'_>,
        cancel: &Cancel,
    ) -> Option<RunOutcome> {
        self.fold_side_calls(sink);
        if !sink.saw_finished(&chain_id) {
            sink.emit(Event::ChainFinished {
                report: report.clone(),
            });
        }

        let mut text = if report.model_text.trim().is_empty() {
            fallback_text(&chain_id, &report)
        } else {
            report.model_text.clone()
        };
        if !cut.is_empty() {
            let steps = if cap == 1 { "step" } else { "steps" };
            text.push_str(&format!(
                "
not run: {} (over the limit of {cap} {steps} per chain); send what is still needed in your next chain",
                cut.join(", ")
            ));
        }
        let declined = matches!(report.outcome, ChainOutcome::Declined { .. });
        if !declined {
            let s = &mut self.stats;
            s.chains += 1;
            if report.is_clean() {
                s.clean_chains += 1;
            }
            if matches!(
                report.outcome,
                ChainOutcome::Surprise { .. }
                    | ChainOutcome::Finished {
                        checks_passed: false,
                        ..
                    }
            ) {
                s.surprise_chains += 1;
            }
            s.steps_run += report.steps_run() as u32;
            let rechecks = std::mem::take(&mut self.rechecks);
            s.turns_saved += crate::savings::calls_saved(&report, &rechecks) as u32;
            if let Some(adj) = self.chain_len.record(report.is_clean()) {
                self.on_cap_change(adj);
                for e in std::mem::take(&mut self.pending_events) {
                    sink.emit(e);
                }
                text.push('\n');
                text.push_str(&cap_line(adj.to));
                self.save_model_record();
            }
        }
        if let Some(line) = surprise_note(&report) {
            match append_note(&self.workspace, &line) {
                Ok(true) => sink.emit(Event::NoteAdded { line }),
                Ok(false) => {}
                Err(e) => tracing::warn!("cannot write notes: {e}"),
            }
        }
        if let Some(t) = undo_target(&report) {
            self.undo_stack.push(t);
        }
        let images = report_images(&report);
        self.push_log(Message {
            role: Role::User,
            content: MessageContent::ChainResult {
                call_id,
                text,
                is_error: !report.is_clean(),
                images,
            },
        });
        sink.emit(Event::StatsUpdated {
            stats: self.stats.clone(),
        });

        match report.outcome {
            ChainOutcome::Finished {
                summary,
                checks_passed: true,
            } => {
                sink.emit(Event::TaskFinished {
                    summary: summary.clone(),
                    stats: self.stats.clone(),
                });
                Some(RunOutcome::Finished { summary })
            }
            ChainOutcome::Declined { reason } => Some(RunOutcome::Declined { reason }),
            _ if cancel.is_cancelled() => Some(RunOutcome::Cancelled),
            _ => None,
        }
    }

    fn interpret(&self, output: ModelOutput) -> Parsed {
        match output {
            ModelOutput::ToolCall { call_id, input } => {
                let input = normalize_steps(input);
                match Chain::from_value(input.clone()) {
                    Ok(chain) => Parsed::Chain {
                        chain,
                        input,
                        call_id: Some(call_id),
                    },
                    Err(e) => Parsed::Invalid {
                        assistant: MessageContent::ChainCall {
                            call_id: Some(call_id.clone()),
                            input,
                        },
                        call_id: Some(call_id),
                        error: e.to_string(),
                    },
                }
            }
            ModelOutput::Text { text } => {
                if text.trim().is_empty() {
                    return Parsed::Invalid {
                        assistant: MessageContent::Text {
                            text: "(empty reply)".into(),
                        },
                        call_id: None,
                        error: "the reply was empty".into(),
                    };
                }
                match (self.parser)(&text).map(normalize_steps) {
                    Ok(v) => match Chain::from_value(v.clone()) {
                        Ok(chain) => Parsed::Chain {
                            chain,
                            input: v,
                            call_id: None,
                        },
                        Err(e) => Parsed::Invalid {
                            assistant: MessageContent::Text { text },
                            call_id: None,
                            error: e.to_string(),
                        },
                    },
                    Err(e) if looks_like_chain(&text) => Parsed::Invalid {
                        assistant: MessageContent::Text { text },
                        call_id: None,
                        error: e,
                    },
                    Err(_) => Parsed::Prose(text),
                }
            }
        }
    }

    fn maybe_mask(&mut self, sink: &Fanout<'_>) {
        let window = self.model.context_window();
        let threshold = f64::from(self.config.context.mask_threshold) * f64::from(window);
        let r = if window > 0 && (estimate_tokens(&self.system, &self.log) as f64) > threshold {
            mask_old_outputs(&mut self.log, KEEP_RECENT)
        } else if live_images(&self.log) > MAX_LIVE_IMAGES {
            // Screenshots are heavy: don't resend old ones every turn.
            mask_old_images(&mut self.log, KEEP_RECENT)
        } else {
            return;
        };
        if r.entries > 0 {
            sink.emit(Event::ContextMasked {
                entries: r.entries,
                tokens_freed: r.tokens_freed,
            });
        }
    }

    /// One model call, with retries. For tool-tier models whose adapter
    /// streams the tool input, steps go to the runner as they complete:
    /// the returned [`Live`] run is then already under way.
    async fn call_model<'s>(
        &mut self,
        sink: &'s Fanout<'_>,
        approver: &'s dyn Approver,
        cancel: &'s Cancel,
    ) -> Result<(ModelResponse, Option<Live<'s>>), CallError> {
        let turn = self.stats.turns + 1;
        sink.emit(Event::TurnStarted { turn });
        let streams = self.model.tier() == Tier::Tool;
        let mut attempt = 0u32;
        let mut overflow_retried = false;
        let mut bad_replies = 0u32;
        let user_limit = self.options.max_output_tokens;
        let mut output_limit = user_limit.unwrap_or_else(|| self.model.default_output_tokens());
        loop {
            if cancel.is_cancelled() {
                return Err(CallError::Cancelled);
            }
            let started = Instant::now();
            let model = self.model.clone();
            let chain_id = format!("c{}", self.next_chain);
            let cap = self.chain_len.cap();
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let stream = StepStream::new(sink, chain_id.clone(), cap as usize, tx.clone(), streams);
            let mut feed = Some(ChannelFeed { first: None, rx });
            let to_start = LiveStart {
                runner: self.runner.clone(),
                chain_id,
                max_steps: cap,
                tx,
                sink,
                approver,
                cancel,
            };
            let mut live: Option<Live<'s>> = None;
            let req = ModelRequest {
                system: &self.system,
                log: &self.log,
                chain_schema: &self.chain_schema,
                max_output_tokens: output_limit,
            };
            let res = {
                let call = model.complete(req, &stream);
                tokio::pin!(call);
                loop {
                    match live.as_mut() {
                        None => tokio::select! {
                            r = &mut call => break r,
                            _ = wait_cancel(cancel) => break Err(ModelError::Cancelled),
                            Some(item) = next_item(&mut feed), if streams => {
                                // The first step is complete: start the
                                // chain (after checkpoint setup) while the
                                // model writes the rest.
                                if let Some(mut f) = feed.take() {
                                    f.first = Some(item);
                                    self.next_chain += 1;
                                    live = Some(to_start.start(self.begin.take(), f));
                                }
                            }
                        },
                        Some(l) => tokio::select! {
                            r = &mut call => break r,
                            _ = wait_cancel(cancel) => break Err(ModelError::Cancelled),
                            _ = l.progress() => {}
                        },
                    }
                }
            };
            // Steps that completed in the call's last poll still go through
            // the streamed path, so every `ChainStepParsed` has its run.
            if live.is_none()
                && let Some(mut f) = feed.take()
                && let Ok(item) = f.rx.try_recv()
            {
                f.first = Some(item);
                self.next_chain += 1;
                live = Some(to_start.start(self.begin.take(), f));
            }
            match res {
                Ok(resp) => {
                    self.stats.turns += 1;
                    add_usage(&mut self.stats, &resp.usage);
                    sink.emit(Event::TurnFinished {
                        turn,
                        usage: resp.usage.clone(),
                        latency_ms: started.elapsed().as_millis() as u64,
                    });
                    sink.emit(Event::StatsUpdated {
                        stats: self.stats.clone(),
                    });
                    return Ok((resp, live));
                }
                Err(e) => {
                    // No chain came from this call: end the streamed run (the
                    // runner undoes what it ran) before deciding what next.
                    if let Some(l) = live {
                        let why = match &e {
                            ModelError::Cancelled => "cancelled by the user".to_owned(),
                            e => format!("the model call failed: {e}"),
                        };
                        if let Err(err) = end_live(l, sink, why).await
                            && !matches!(e, ModelError::Cancelled)
                        {
                            return Err(CallError::Failed(err.context("cannot start task")));
                        }
                    }
                    match e {
                        ModelError::Cancelled => return Err(CallError::Cancelled),
                        ModelError::ContextOverflow(m) if !overflow_retried => {
                            overflow_retried = true;
                            let r = mask_old_outputs(&mut self.log, 1);
                            if r.entries == 0 {
                                return Err(CallError::Failed(anyhow!(
                                    ModelError::ContextOverflow(m)
                                )));
                            }
                            sink.emit(Event::ContextMasked {
                                entries: r.entries,
                                tokens_freed: r.tokens_freed,
                            });
                        }
                        // Cut off at the default limit: nothing from the call
                        // is usable, so ask once more with room to finish.
                        ModelError::OutputLimit(m)
                            if user_limit.is_none()
                                && output_limit < self.model.max_output_tokens() =>
                        {
                            let next = self.model.max_output_tokens();
                            sink.emit(Event::Notice {
                                level: NoticeLevel::Warn,
                                message: format!(
                                    "the reply was cut off at {output_limit} output tokens; retrying with {next}"
                                ),
                            });
                            tracing::warn!("output limit hit ({m}); retrying at {next}");
                            output_limit = next;
                        }
                        ModelError::OutputLimit(m) => {
                            let hint = if user_limit.is_some() {
                                "raise agent.max_output_tokens, or ask for the work in smaller pieces"
                            } else {
                                "ask for the work in smaller pieces"
                            };
                            return Err(CallError::Failed(anyhow!(
                                "the reply was cut off at the output token limit ({output_limit}) before it was complete ({m}); {hint}"
                            )));
                        }
                        // A reply that came back garbled or empty is usually a
                        // one-off: ask again rather than end the task.
                        ModelError::BadResponse(m) if bad_replies < MAX_BAD_REPLY_RETRIES => {
                            bad_replies += 1;
                            sink.emit(Event::Notice {
                                level: NoticeLevel::Warn,
                                message: format!(
                                    "the model's reply could not be used ({m}); asking again ({bad_replies}/{MAX_BAD_REPLY_RETRIES})"
                                ),
                            });
                        }
                        e if e.is_retryable() && attempt < self.retry.max_retries => {
                            let after = match &e {
                                ModelError::RateLimited { retry_after_secs } => *retry_after_secs,
                                _ => None,
                            };
                            let delay = self.retry.delay(attempt, after);
                            attempt += 1;
                            sink.emit(Event::Notice {
                                level: NoticeLevel::Warn,
                                message: format!(
                                    "{e}; retrying in {:.1}s ({attempt}/{})",
                                    delay.as_secs_f32(),
                                    self.retry.max_retries
                                ),
                            });
                            tokio::select! {
                                _ = tokio::time::sleep(delay) => {},
                                _ = wait_cancel(cancel) => return Err(CallError::Cancelled),
                            }
                        }
                        e => return Err(CallError::Failed(anyhow!(e))),
                    }
                }
            }
        }
    }
}

/// Retries of a call whose reply came back unusable (empty, cut JSON).
const MAX_BAD_REPLY_RETRIES: u32 = 2;

/// Over the cap: run the first `cap` steps rather than reject the chain,
/// which would cost a model call and usually a full re-send. Atomic chains
/// only make sense whole and are left to validation. Returns the ids cut.
fn cut_over_cap(chain: &mut Chain, cap: usize) -> Vec<String> {
    if !chain.atomic && chain.steps.len() > cap {
        chain
            .steps
            .split_off(cap)
            .into_iter()
            .map(|s| s.id)
            .collect()
    } else {
        Vec::new()
    }
}

/// Report a failed checkpoint setup the way a chain start does.
fn begin_failed(sink: &Fanout<'_>, e: anyhow::Error) -> anyhow::Error {
    sink.emit(Event::Error {
        message: format!("cannot start task: {e:#}"),
    });
    e
}

type RunFuture<'s> = Pin<Box<dyn Future<Output = Result<StreamedRun>> + Send + 's>>;

/// A chain the runner started while the model was still writing it.
struct Live<'s> {
    chain_id: String,
    tx: UnboundedSender<FeedItem>,
    run: RunFuture<'s>,
    /// The run's result, if it ended before the feed did (only a failed
    /// checkpoint setup does).
    out: Option<Result<StreamedRun>>,
}

/// What a [`Live`] run needs, gathered before the model call.
struct LiveStart<'s, 'f> {
    runner: Arc<dyn ChainRunner>,
    chain_id: String,
    max_steps: u32,
    tx: UnboundedSender<FeedItem>,
    sink: &'s Fanout<'f>,
    approver: &'s dyn Approver,
    cancel: &'s Cancel,
}

impl<'s> LiveStart<'s, '_> {
    /// Start the run: checkpoint setup (`begin`), then `run_streamed`.
    fn start(
        &self,
        begin: Option<tokio::task::JoinHandle<Result<()>>>,
        feed: ChannelFeed,
    ) -> Live<'s> {
        let (runner, max_steps) = (self.runner.clone(), self.max_steps);
        let (sink, approver, cancel) = (self.sink, self.approver, self.cancel);
        let chain_id = self.chain_id.clone();
        let id = chain_id.clone();
        let run: RunFuture<'s> = Box::pin(async move {
            // Checkpoint setup must be done before the first step runs.
            if let Some(h) = begin {
                match h.await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => return Err(e),
                    Err(e) => return Err(anyhow!("checkpoint setup task failed: {e}")),
                }
            }
            let mut feed = feed;
            let cx = RunContext {
                chain_id: &id,
                max_steps,
                events: sink,
                approver,
                cancel,
            };
            Ok(runner.run_streamed(&mut feed, cx).await)
        });
        Live {
            chain_id,
            tx: self.tx.clone(),
            run,
            out: None,
        }
    }
}

impl Live<'_> {
    /// Drive the run while the model is still writing; never completes
    /// once the run has ended.
    async fn progress(&mut self) {
        if self.out.is_none() {
            let out = self.run.as_mut().await;
            self.out = Some(out);
        } else {
            std::future::pending::<()>().await
        }
    }

    /// The checkpoint-setup error, if the run already ended with one.
    fn begin_error(&mut self) -> Option<anyhow::Error> {
        match self.out {
            Some(Err(_)) => self.out.take().and_then(Result::err),
            _ => None,
        }
    }

    /// Tell the runner the model is done and wait for the run.
    async fn finish(mut self, done: Result<Chain, String>) -> Result<StreamedRun> {
        let _ = self.tx.send(FeedItem::Done(done));
        match self.out.take() {
            Some(out) => out,
            None => self.run.await,
        }
    }
}

/// End a streamed run that got no chain. Unless the runner already closed
/// the chain (it ran steps and rolled them back), say it was rejected.
async fn end_live(live: Live<'_>, sink: &Fanout<'_>, error: String) -> Result<()> {
    let chain_id = live.chain_id.clone();
    live.finish(Err(error.clone())).await?;
    if !sink.saw_finished(&chain_id) {
        sink.emit(Event::ChainRejected {
            chain_id,
            errors: vec![error],
        });
    }
    Ok(())
}

async fn next_item(feed: &mut Option<ChannelFeed>) -> Option<FeedItem> {
    match feed {
        Some(f) => f.rx.recv().await,
        None => std::future::pending().await,
    }
}

/// The runner's side of the step channel.
struct ChannelFeed {
    first: Option<FeedItem>,
    rx: UnboundedReceiver<FeedItem>,
}

#[async_trait::async_trait]
impl StepFeed for ChannelFeed {
    async fn next(&mut self) -> FeedItem {
        if let Some(item) = self.first.take() {
            return item;
        }
        self.rx
            .recv()
            .await
            .unwrap_or_else(|| FeedItem::Done(Err("the step stream closed".into())))
    }
}

/// Stream sink for tier-A calls: forwards text and thinking as events,
/// and turns `run_chain` input deltas into whole, normalized steps for the
/// runner (at most `cap` of them; steps past the cap are cut anyway).
struct StepStream<'a, 'b> {
    events: StreamEvents<'a, 'b>,
    /// Only tier-A calls stream steps.
    enabled: bool,
    chain_id: String,
    cap: usize,
    tx: UnboundedSender<FeedItem>,
    state: Mutex<StreamState>,
}

#[derive(Default)]
struct StreamState {
    extractor: StepExtractor,
    /// Step ids so far, given or filled in.
    taken: HashSet<String>,
    count: usize,
    /// A step did not parse or the cap was reached: feed nothing more.
    stopped: bool,
}

impl<'a, 'b> StepStream<'a, 'b> {
    fn new(
        sink: &'a Fanout<'b>,
        chain_id: String,
        cap: usize,
        tx: UnboundedSender<FeedItem>,
        enabled: bool,
    ) -> Self {
        Self {
            events: StreamEvents(sink),
            enabled,
            chain_id,
            cap,
            tx,
            state: Mutex::new(StreamState::default()),
        }
    }

    /// One streamed step object, normalized as `normalize_steps` does it
    /// for the whole chain.
    fn step(&self, st: &mut StreamState, text: &str) -> Option<Step> {
        if st.count >= self.cap {
            return None;
        }
        let mut v: Value = serde_json::from_str(text).ok()?;
        let obj = v.as_object_mut()?;
        default_expect(obj);
        let id = match step_id(&v) {
            Some(id) => id,
            None => {
                let id = free_id(st.count, &st.taken);
                v.as_object_mut()?
                    .insert("id".into(), Value::String(id.clone()));
                id
            }
        };
        let step: Step = serde_json::from_value(v).ok()?;
        st.taken.insert(id);
        st.count += 1;
        Some(step)
    }
}

impl StreamSink for StepStream<'_, '_> {
    fn text_delta(&self, text: &str) {
        self.events.text_delta(text)
    }
    fn thinking_delta(&self, text: &str) {
        self.events.thinking_delta(text)
    }
    fn usage_limits(&self, limits: &[proneia_protocol::UsageLimit]) {
        self.events.usage_limits(limits)
    }
    fn tool_input_delta(&self, partial_json: &str) {
        if !self.enabled {
            return;
        }
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if st.stopped {
            return;
        }
        for text in st.extractor.push(partial_json) {
            let Some(step) = self.step(&mut st, &text) else {
                st.stopped = true;
                break;
            };
            self.events.0.emit(Event::ChainStepParsed {
                chain_id: self.chain_id.clone(),
                step: Box::new(step.clone()),
            });
            let _ = self.tx.send(FeedItem::Step(step));
        }
    }
}

enum CallError {
    Cancelled,
    Failed(anyhow::Error),
}

enum Parsed {
    Chain {
        chain: Chain,
        input: Value,
        call_id: Option<String>,
    },
    Invalid {
        assistant: MessageContent,
        call_id: Option<String>,
        error: String,
    },
    Prose(String),
}

fn cap_line(n: u32) -> String {
    format!("[harness] Max steps per chain is now {n}.")
}

fn repair_message(error: &str, tier: Tier) -> String {
    let how = match tier {
        Tier::Tool => "a `run_chain` tool call",
        Tier::Schema => "one JSON object",
        Tier::Text => "one fenced ```json block",
    };
    format!(
        "[harness] Your last reply could not be used as a chain: {error}\nSend the chain again as {how}: an object with a `steps` array, where every step has an `id`, a `do`, and the fields its type needs (see the step table). If you meant to answer the user, reply in plain prose with no JSON."
    )
}

fn fallback_text(chain_id: &str, r: &ChainReport) -> String {
    match &r.outcome {
        ChainOutcome::Clean => format!(
            "chain {chain_id}: {}/{} steps as expected",
            r.steps_run(),
            r.steps.len()
        ),
        ChainOutcome::Surprise { step_id, workspace } => {
            format!("SURPRISE in chain {chain_id} at {step_id}\nworkspace: {workspace}")
        }
        ChainOutcome::Rejected { errors } => {
            format!("chain {chain_id} rejected:\n{}", errors.join("\n"))
        }
        ChainOutcome::Finished {
            checks_passed: true,
            ..
        } => format!("chain {chain_id}: finished; final checks passed"),
        ChainOutcome::Finished {
            checks_passed: false,
            ..
        } => format!("chain {chain_id}: final checks failed"),
        ChainOutcome::Declined { reason } => format!("chain {chain_id} was not run: {reason}"),
    }
}

/// The checkpoint that undoes `report`, if the chain left changes behind.
/// Images the chain's steps produced (screenshots), at most
/// [`MAX_RESULT_IMAGES`], to go out with its result.
fn report_images(report: &ChainReport) -> Vec<Image> {
    report
        .steps
        .iter()
        .filter_map(|s| s.output.as_ref())
        .flat_map(|o| o.images.iter().cloned())
        .take(MAX_RESULT_IMAGES)
        .collect()
}

fn undo_target(report: &ChainReport) -> Option<(String, CheckpointId)> {
    let kept = report
        .steps
        .iter()
        .any(|s| s.checkpoint.is_some() && s.status == StepStatus::Passed);
    if !kept {
        return None;
    }
    let first = report.steps.iter().find_map(|s| s.checkpoint.clone())?;
    Some((report.chain_id.clone(), first))
}

/// Append to the model log. Consecutive plain user texts (an unanswered
/// message followed by a new one) are merged so roles keep alternating.
pub(crate) fn append_message(log: &mut Vec<Message>, m: Message) {
    if let (
        Some(Message {
            role: Role::User,
            content: MessageContent::Text { text: last },
        }),
        Message {
            role: Role::User,
            content: MessageContent::Text { text },
        },
    ) = (log.last_mut(), &m)
    {
        last.push_str("\n\n");
        last.push_str(text);
        return;
    }
    log.push(m);
}

fn add_usage(s: &mut SessionStats, u: &Usage) {
    s.input_tokens += u.input_tokens;
    s.cached_input_tokens += u.cached_input_tokens;
    s.output_tokens += u.output_tokens;
    if let Some(c) = u.cost_usd {
        s.cost_usd = Some(s.cost_usd.unwrap_or(0.0) + c);
    }
}

async fn wait_cancel(c: &Cancel) {
    while !c.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Fill in what a model often leaves out and validation would otherwise
/// reject at the cost of a model call (and, for a `write`, a re-send of the
/// whole file):
/// - a missing `id` becomes the first free `s<n>`, counting from the step's
///   position;
/// - a `write` without an `expect` (or with an empty one) gets
///   `{"file_exists": true}`, an `edit` gets `{"applied": 1}`: the standard
///   predicates the prompt teaches. Shell steps still need their own.
fn normalize_steps(mut chain: Value) -> Value {
    if let Some(steps) = chain.get_mut("steps").and_then(Value::as_array_mut) {
        for step in steps.iter_mut() {
            if let Some(obj) = step.as_object_mut() {
                default_expect(obj);
            }
        }
    }
    with_step_ids(chain)
}

/// The standard predicate for a `write` or `edit` step without one.
fn default_expect(obj: &mut Map<String, Value>) {
    let default = match obj.get("do").and_then(Value::as_str) {
        Some("write") => serde_json::json!({"file_exists": true}),
        Some("edit") => serde_json::json!({"applied": 1}),
        _ => return,
    };
    let missing = match obj.get("expect") {
        None | Some(Value::Null) => true,
        Some(Value::Object(m)) => m.is_empty(),
        Some(_) => false,
    };
    if missing {
        obj.insert("expect".into(), default);
    }
}

fn step_id(step: &Value) -> Option<String> {
    match step.get("id")? {
        Value::String(id) => Some(id.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The first `s<n>` not in `taken`, counting from the step's position.
fn free_id(index: usize, taken: &HashSet<String>) -> String {
    let mut n = index + 1;
    while taken.contains(&format!("s{n}")) {
        n += 1;
    }
    format!("s{n}")
}

/// Give steps that lack an `id` the first free `s<n>` (counting from their
/// position), so a forgotten id doesn't cost a model call on a rejection.
fn with_step_ids(mut chain: Value) -> Value {
    let Some(steps) = chain.get_mut("steps").and_then(Value::as_array_mut) else {
        return chain;
    };
    let mut taken: HashSet<String> = steps.iter().filter_map(step_id).collect();
    for (i, step) in steps.iter_mut().enumerate() {
        if step_id(step).is_some() {
            continue;
        }
        let Some(obj) = step.as_object_mut() else {
            continue;
        };
        let id = free_id(i, &taken);
        taken.insert(id.clone());
        obj.insert("id".into(), Value::String(id));
    }
    chain
}

/// Every event goes to the caller's sink, the session log and extensions.
struct Fanout<'a> {
    user: &'a dyn EventSink,
    log: Option<Arc<SessionLog>>,
    ext: Option<UnboundedSender<Event>>,
    /// Chain ids the runner already reported `ChainFinished` for.
    finished: Mutex<HashSet<String>>,
}

impl Fanout<'_> {
    fn saw_finished(&self, chain_id: &str) -> bool {
        self.finished
            .lock()
            .map(|s| s.contains(chain_id))
            .unwrap_or(false)
    }
}

impl EventSink for Fanout<'_> {
    fn emit(&self, e: Event) {
        if let Event::ChainFinished { report } = &e
            && let Ok(mut s) = self.finished.lock()
        {
            s.insert(report.chain_id.clone());
        }
        if let Some(l) = &self.log {
            l.event(&e);
        }
        if let Some(tx) = &self.ext {
            let _ = tx.send(e.clone());
        }
        self.user.emit(e);
    }
}

struct StreamEvents<'a, 'b>(&'a Fanout<'b>);

impl StreamSink for StreamEvents<'_, '_> {
    fn text_delta(&self, text: &str) {
        self.0.emit(Event::ModelTextDelta {
            text: text.to_string(),
        });
    }
    fn thinking_delta(&self, text: &str) {
        self.0.emit(Event::ModelThinkingDelta {
            text: text.to_string(),
        });
    }
    fn usage_limits(&self, limits: &[proneia_protocol::UsageLimit]) {
        self.0.emit(Event::UsageLimits { limits: limits.to_vec() });
    }
}

/// The extension steps the model is offered. A model that searches the web
/// itself is not offered the built-in `search` step (from the `web`
/// extension) as well; a plugin's own `search` stays.
fn offered_tools(extensions: &[Arc<dyn Extension>], native_web_search: bool) -> Vec<proneia_protocol::ToolSpec> {
    extensions
        .iter()
        .flat_map(|e| {
            let builtin_web = e.name() == "web";
            e.tools()
                .into_iter()
                .filter(move |t| !(native_web_search && builtin_web && t.name == "search"))
        })
        .collect()
}

#[cfg(test)]
mod offered_tools_tests {
    use super::*;
    use proneia_protocol::{SideEffect, ToolSpec};

    struct Ext(&'static str, &'static [&'static str]);
    #[async_trait::async_trait]
    impl Extension for Ext {
        fn name(&self) -> &str {
            self.0
        }
        fn tools(&self) -> Vec<ToolSpec> {
            self.1
                .iter()
                .map(|n| ToolSpec {
                    name: (*n).into(),
                    description: "d".into(),
                    args_schema: Value::Null,
                    side_effect: SideEffect::ReadOnly,
                    observe: true,
                })
                .collect()
        }
    }

    #[test]
    fn native_search_hides_only_the_builtin_search_step() {
        let exts: Vec<Arc<dyn Extension>> = vec![Arc::new(Ext("web", &["fetch", "search"]))];
        let names = |native| offered_tools(&exts, native).into_iter().map(|t| t.name).collect::<Vec<_>>();
        assert_eq!(names(false), ["fetch", "search"]);
        assert_eq!(names(true), ["fetch"]);
        let plugin: Vec<Arc<dyn Extension>> = vec![Arc::new(Ext("mine", &["search"]))];
        assert_eq!(offered_tools(&plugin, true).len(), 1, "a plugin's search stays");
    }
}
