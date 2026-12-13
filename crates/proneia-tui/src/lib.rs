//! Inline terminal UI for Proneia: the live chain rail, streaming text,
//! approvals, the input box, slash commands and the status rows, in the
//! `starlight` (default), `ember`, `ash` and `mono` themes.
//!
//! The UI runs on its own thread and owns the terminal. Everything else
//! talks to it through a cheap, cloneable [`Tui`] handle:
//!
//! ```no_run
//! # async fn wire() -> anyhow::Result<()> {
//! use proneia_tui::{Tui, TuiOptions, Theme, UserInput};
//! let ui = proneia_protocol::config::UiConfig::default();
//! let tui = Tui::new(Theme::from_config(&ui)?, TuiOptions::from_config(&ui))?;
//! // `tui` is an `EventSink` (hand it to the agent) and an `Approver`.
//! loop {
//!     match tui.read_input().await {
//!         UserInput::Text(task) => { /* run the agent; events render live */ }
//!         UserInput::Command(cmd) => { /* act on /model, /cap, ... */ }
//!     }
//! #   break;
//! }
//! tui.shutdown();
//! # Ok(()) }
//! ```

pub mod app;
pub mod commands;
pub mod demo;
pub mod frame;
pub mod input;
pub mod markdown;
pub mod rail;
pub mod screen;
pub mod status;
pub mod style;
pub mod theme;
pub mod wrap;

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use crossterm::event::{self as cevent, Event as TermEvent, KeyEvent, KeyEventKind};
use crossterm::terminal;
use proneia_protocol::config::{ModeCell, PermissionMode, SafetyConfig, UiConfig};
use proneia_protocol::event::NoticeLevel;
use proneia_protocol::{
    Action, Approver, Cancel, Chain, Classifier, Event, EventSink, SideEffect,
};
use tokio::sync::oneshot;

pub use app::{PickItem, UserInput};
pub use commands::{CommandSpec, UiCommand};
pub use style::{Line, Span, Style};
pub use theme::{ColorDepth, Glyphs, Role, Theme};

use app::{App, AppOptions, FRAME};
use screen::Screen;

/// Where the session runs, for the status rows and the welcome card. The
/// CLI assembles it; until it arrives the UI falls back to the raw model
/// spec and the `SessionStarted` cwd.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionInfo {
    /// Human model name, e.g. "Opus 5.5".
    pub model_display: String,
    /// How the model is reached, e.g. "claude-code".
    pub route: String,
    /// Kind of credentials, e.g. "subscription" or "api key".
    pub auth: String,
    pub cwd: String,
    pub branch: Option<String>,
    /// Context window of the model in tokens, when known.
    pub context_window: Option<u32>,
    pub last_task: Option<LastTask>,
    /// Instruction files in the system prompt, user-level first, e.g.
    /// `~/.proneia/AGENTS.md`, `CLAUDE.md`.
    pub instructions: Vec<String>,
}

/// The last task finished in this workspace, from a previous session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LastTask {
    pub summary: String,
    /// Model calls it took.
    pub turns: u32,
    /// Model calls a one-action-per-turn loop would have taken.
    pub baseline: u32,
    /// When it finished, e.g. "yesterday".
    pub age: String,
}

/// How the UI behaves. Build it from the config with
/// [`TuiOptions::from_config`] and fill in the handles.
#[derive(Clone, Default)]
pub struct TuiOptions {
    pub show_predicates: bool,
    /// Lines of live shell output under a running step (0 = off).
    pub live_output_lines: u16,
    pub show_thinking: bool,
    /// Cancelled when the user presses Esc or Ctrl-C during a task.
    pub cancel: Option<Cancel>,
    /// Marks which steps mutate in approval prompts. Pass the executor's
    /// classifier so the prompt matches what will really happen. Without
    /// one, `safety` is used: edits and writes are reversible, and shell
    /// commands are matched against its glob lists.
    pub classifier: Option<Arc<dyn Classifier>>,
    /// Fallback classification rules (defaults to the config defaults).
    pub safety: Option<SafetyConfig>,
    /// Slash commands from extensions and plugins.
    pub extension_commands: Vec<CommandSpec>,
    /// Where to keep input history, e.g. `~/.proneia/history`.
    pub history_file: Option<PathBuf>,
    /// Version shown in the welcome header (defaults to this crate's).
    pub version: Option<String>,
    /// Force the plain, line-based mode even on a terminal.
    pub plain: bool,
    /// The session's permission mode, shared with the executor. The UI
    /// shows it and writes it (shift+tab, `/mode`, answering `a`). Without
    /// one the UI keeps its own, starting in auto.
    pub mode: Option<ModeCell>,
    /// Labels of the running background processes (`web :5173`), shown
    /// in a row above the status line while any exist.
    pub background: Option<BackgroundLister>,
}

/// Lists running background processes for the status area.
pub type BackgroundLister = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

impl TuiOptions {
    pub fn from_config(ui: &UiConfig) -> Self {
        Self {
            show_predicates: ui.show_predicates,
            live_output_lines: ui.live_output_lines,
            show_thinking: ui.show_thinking,
            ..Self::default()
        }
    }
}

impl Theme {
    /// Resolve `ui.theme` (built-in name or TOML path) for this terminal:
    /// detects color depth (honoring `NO_COLOR` and `PRONEIA_COLOR`) and
    /// Unicode support (`ui.unicode`, `PRONEIA_ASCII`).
    pub fn from_config(ui: &UiConfig) -> Result<Theme> {
        Theme::load(&ui.theme, ColorDepth::detect(), Glyphs::detect(ui.unicode))
    }
}

pub(crate) enum Msg {
    Event(Box<Event>),
    Key(KeyEvent, bool),
    Paste(String),
    Line(String),
    Resize(u16, u16),
    ReadInput(oneshot::Sender<UserInput>),
    Approve {
        chain_id: String,
        chain: Box<Chain>,
        reason: String,
        effects: Vec<SideEffect>,
        tx: oneshot::Sender<bool>,
        auto: Option<(Duration, char)>,
    },
    Pick {
        title: String,
        items: Vec<app::PickItem>,
        tx: oneshot::Sender<Option<usize>>,
    },
    Prompt {
        label: String,
        mask: bool,
        tx: oneshot::Sender<Option<String>>,
    },
    Markdown(String),
    Output {
        title: String,
        body: String,
    },
    Notice(NoticeLevel, String),
    Error(String),
    Lines(Vec<Line>),
    SetModel(String),
    SetSessionInfo(Box<SessionInfo>),
    SetCap(u32),
    SetShowThinking(bool),
    NewSession,
    SetCommands(Vec<CommandSpec>),
    Welcome,
    DemoType(char),
    DemoSubmit,
    Shutdown(mpsc::Sender<()>),
}

struct Inner {
    tx: Sender<Msg>,
    quit: Arc<AtomicBool>,
    classifier: Option<Arc<dyn Classifier>>,
    safety: SafetyConfig,
    render: Mutex<Option<JoinHandle<()>>>,
    stop_input: Arc<AtomicBool>,
    restored: AtomicBool,
    raw: bool,
    /// The mode cell the UI draws from (the caller's, or its own).
    mode: ModeCell,
}

/// Handle to the running UI. Clone it freely; every clone talks to the same
/// render thread. Implements [`EventSink`] and [`Approver`].
#[derive(Clone)]
pub struct Tui {
    inner: Arc<Inner>,
}

impl Tui {
    /// Take over the terminal and start the UI. On a non-interactive
    /// stdout/stdin it falls back to plain line output.
    pub fn new(theme: Theme, opts: TuiOptions) -> Result<Tui> {
        let interactive =
            !opts.plain && std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
        let theme = if interactive || theme.depth == ColorDepth::None {
            theme
        } else {
            Theme::plain(theme.glyphs)
        };
        Self::start(theme, opts, interactive)
    }

    fn start(theme: Theme, opts: TuiOptions, interactive: bool) -> Result<Tui> {
        #[cfg(windows)]
        if interactive {
            let _ = crossterm::ansi_support::supports_ansi();
        }
        let (tx, rx) = mpsc::channel();
        let quit = Arc::new(AtomicBool::new(false));
        let stop_input = Arc::new(AtomicBool::new(false));

        let (width, height) = if interactive {
            terminal::size().unwrap_or((80, 24))
        } else {
            (100, 1000)
        };
        if interactive {
            terminal::enable_raw_mode()?;
            let _ = crossterm::execute!(std::io::stdout(), cevent::EnableBracketedPaste);
            // Shift+Enter (new line) only differs from Enter where the terminal
            // reports modifiers: Windows consoles always do; elsewhere ask for
            // the kitty keyboard protocol where it is supported.
            if !cfg!(windows) && matches!(terminal::supports_keyboard_enhancement(), Ok(true)) {
                let _ = crossterm::execute!(
                    std::io::stdout(),
                    cevent::PushKeyboardEnhancementFlags(cevent::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
                );
            }
            install_panic_hook();
        }

        let history = opts
            .history_file
            .as_ref()
            .map(load_history)
            .unwrap_or_default();
        let app_opts = AppOptions {
            show_predicates: opts.show_predicates,
            live_output_lines: opts.live_output_lines as usize,
            show_thinking: opts.show_thinking,
            version: opts
                .version
                .clone()
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into()),
            plain: !interactive,
        };
        let mut app = App::new(theme.clone(), app_opts, width as usize, height as usize);
        app.set_cancel(opts.cancel.clone());
        app.set_background(opts.background.clone());
        app.set_history(history);
        app.set_extensions(opts.extension_commands.clone());
        let mode = opts
            .mode
            .clone()
            .unwrap_or_else(|| ModeCell::new(PermissionMode::AskIrreversible));
        app.set_mode_cell(mode.clone());

        let color = theme.depth != ColorDepth::None || theme.name == "mono";
        let screen = Screen::new(
            Box::new(std::io::stdout()),
            interactive,
            color,
            width as usize,
            height as usize,
        );

        // Input thread.
        let itx = tx.clone();
        let stop = stop_input.clone();
        if interactive {
            std::thread::Builder::new()
                .name("pm-tui-input".into())
                .spawn(move || input_loop(itx, stop))?;
        } else {
            std::thread::Builder::new()
                .name("pm-tui-stdin".into())
                .spawn(move || stdin_loop(itx))?;
        }

        let quit2 = quit.clone();
        let history_file = opts.history_file.clone();
        let handle = std::thread::Builder::new()
            .name("pm-tui-render".into())
            .spawn(move || render_loop(app, screen, rx, quit2, history_file))?;

        Ok(Tui {
            inner: Arc::new(Inner {
                tx,
                quit,
                classifier: opts.classifier,
                safety: opts.safety.unwrap_or_default(),
                render: Mutex::new(Some(handle)),
                stop_input,
                restored: AtomicBool::new(false),
                raw: interactive,
                mode,
            }),
        })
    }

    fn send(&self, m: Msg) {
        let _ = self.inner.tx.send(m);
    }

    /// Wait for the user's next message or command. Typing is possible at
    /// any time; input sent while a task runs is queued and returned here.
    pub async fn read_input(&self) -> UserInput {
        let (tx, rx) = oneshot::channel();
        self.send(Msg::ReadInput(tx));
        rx.await.unwrap_or(UserInput::Command(UiCommand::Quit))
    }

    /// Show an inline arrow-key menu and wait for the choice. Each item is
    /// `(label, hint)`; the hint is dim text on the right. Returns the chosen
    /// index, or `None` if the user pressed Esc.
    pub async fn select(&self, title: &str, items: &[(String, String)]) -> Option<usize> {
        let (tx, rx) = oneshot::channel();
        let items = items
            .iter()
            .map(|(label, hint)| app::PickItem {
                label: label.clone(),
                hint: hint.clone(),
                columns: Vec::new(),
            })
            .collect();
        self.send(Msg::Pick { title: title.to_owned(), items, tx });
        rx.await.ok().flatten()
    }

    /// Show an inline arrow-key menu of full [`PickItem`]s (with extra
    /// aligned columns, e.g. route and auth for `/model`) and wait for the
    /// choice. Returns the chosen index, or `None` on Esc.
    pub async fn pick(&self, title: &str, items: Vec<PickItem>) -> Option<usize> {
        let (tx, rx) = oneshot::channel();
        self.send(Msg::Pick { title: title.to_owned(), items, tx });
        rx.await.ok().flatten()
    }

    /// Show an inline single-line prompt and wait for the text. `mask` hides
    /// the characters (for secrets). Returns `None` on Esc or empty input.
    pub async fn ask_line(&self, label: &str, mask: bool) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        self.send(Msg::Prompt { label: label.to_owned(), mask, tx });
        rx.await.ok().flatten()
    }

    /// True once the user asked to quit (Ctrl-C twice, Ctrl-D, `/quit`).
    pub fn quit_requested(&self) -> bool {
        self.inner.quit.load(Ordering::SeqCst)
    }

    /// Print assistant-style markdown into the scrollback.
    pub fn print_markdown(&self, text: &str) {
        self.send(Msg::Markdown(text.to_owned()));
    }

    /// Show a command's output: a bold title over a preformatted body.
    pub fn show_output(&self, title: &str, body: &str) {
        self.send(Msg::Output {
            title: title.to_owned(),
            body: body.to_owned(),
        });
    }

    pub fn notice(&self, level: NoticeLevel, message: &str) {
        self.send(Msg::Notice(level, message.to_owned()));
    }

    pub fn error(&self, message: &str) {
        self.send(Msg::Error(message.to_owned()));
    }

    /// Print pre-styled lines (build them with the theme from `theme()`).
    pub fn print_lines(&self, lines: Vec<Line>) {
        self.send(Msg::Lines(lines));
    }

    /// Update the model spec (after `/model`). The status rows show it
    /// until a [`SessionInfo`] with a display name arrives.
    pub fn set_model(&self, model: &str) {
        self.send(Msg::SetModel(model.to_owned()));
    }

    /// Update the model name, route, cwd, branch and context window shown
    /// in the status rows.
    pub fn set_session_info(&self, info: SessionInfo) {
        self.send(Msg::SetSessionInfo(Box::new(info)));
    }

    /// Commit the welcome card. Call after [`Tui::set_session_info`] at
    /// startup; it shows at most once per session (`SessionStarted` shows
    /// it too if this was never called).
    pub fn welcome(&self) {
        self.send(Msg::Welcome);
    }

    /// Show or hide the model's thinking stream.
    pub fn set_show_thinking(&self, on: bool) {
        self.send(Msg::SetShowThinking(on));
    }

    /// A new session began (`/new`): the ledger and context reading start over.
    pub fn new_session(&self) {
        self.send(Msg::NewSession);
    }

    /// Update the chain cap shown in the status rows (after `/cap`).
    pub fn set_cap(&self, cap: u32) {
        self.send(Msg::SetCap(cap));
    }

    /// Replace the extension slash commands offered for completion.
    pub fn set_extension_commands(&self, cmds: Vec<CommandSpec>) {
        self.send(Msg::SetCommands(cmds));
    }

    pub(crate) fn approve_with(
        &self,
        chain_id: &str,
        chain: &Chain,
        reason: &str,
        auto: Option<(Duration, char)>,
    ) -> oneshot::Receiver<bool> {
        let effects = chain.steps.iter().map(|s| self.classify(s)).collect();
        let (tx, rx) = oneshot::channel();
        self.send(Msg::Approve {
            chain_id: chain_id.to_owned(),
            chain: Box::new(chain.clone()),
            reason: reason.to_owned(),
            effects,
            tx,
            auto,
        });
        rx
    }

    fn classify(&self, step: &proneia_protocol::Step) -> SideEffect {
        if let Some(c) = &self.inner.classifier {
            return c.classify(step);
        }
        fallback_classify(&step.action, &self.inner.safety)
    }

    pub(crate) fn demo_type(&self, c: char) {
        self.send(Msg::DemoType(c));
    }

    pub(crate) fn demo_submit(&self) {
        self.send(Msg::DemoSubmit);
    }

    /// Set the starting mode without a switch hint or a bypass confirm.
    pub(crate) fn demo_set_mode(&self, m: PermissionMode) {
        self.inner.mode.set(m);
    }

    /// Restore the terminal: commit pending output, clear the live region,
    /// save history and leave raw mode. Idempotent; also runs when the last
    /// handle drops.
    pub fn shutdown(&self) {
        self.inner.shutdown();
    }
}

impl Inner {
    fn shutdown(&self) {
        if self.restored.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop_input.store(true, Ordering::SeqCst);
        let (ack_tx, ack_rx) = mpsc::channel();
        if self.tx.send(Msg::Shutdown(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(Duration::from_secs(2));
        }
        if let Ok(mut h) = self.render.lock()
            && let Some(h) = h.take()
        {
            let _ = h.join();
        }
        if self.raw {
            let _ = crossterm::execute!(
                std::io::stdout(),
                cevent::DisableBracketedPaste,
                crossterm::cursor::Show
            );
            if !cfg!(windows) {
                let _ = crossterm::execute!(std::io::stdout(), cevent::PopKeyboardEnhancementFlags);
            }
            let _ = terminal::disable_raw_mode();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl EventSink for Tui {
    fn emit(&self, event: Event) {
        self.send(Msg::Event(Box::new(event)));
    }
}

#[async_trait]
impl Approver for Tui {
    async fn approve(&self, chain_id: &str, chain: &Chain, reason: &str) -> bool {
        let rx = self.approve_with(chain_id, chain, reason, None);
        rx.await.unwrap_or(false)
    }
}

/// Classification for display when no classifier was supplied. Shell
/// commands follow the config's globs: irreversible first, then read-only,
/// then reversible; anything unmatched cannot be checkpointed.
fn fallback_classify(action: &Action, safety: &SafetyConfig) -> SideEffect {
    match action {
        Action::Read { .. } | Action::Finish { .. } => SideEffect::ReadOnly,
        Action::Edit { .. } | Action::MultiEdit { .. } | Action::Write { .. } => {
            SideEffect::Reversible
        }
        Action::Custom { .. } => SideEffect::Compensable,
        Action::Shell { cmd, .. } => {
            let cmd = cmd.trim();
            let hit = |globs: &[String]| globs.iter().any(|g| glob_match(g, cmd));
            if hit(&safety.irreversible) {
                SideEffect::Irreversible
            } else if hit(&safety.read_only) {
                SideEffect::ReadOnly
            } else if hit(&safety.reversible) {
                SideEffect::Reversible
            } else {
                SideEffect::Compensable
            }
        }
    }
}

/// `*` matches any run of characters; everything else is literal.
fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rest = text;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else if let Some(at) = rest.find(part) {
            rest = &rest[at + part.len()..];
        } else {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Threads

fn render_loop(
    mut app: App,
    mut screen: Screen,
    rx: Receiver<Msg>,
    quit: Arc<AtomicBool>,
    history_file: Option<PathBuf>,
) {
    let min_frame = Duration::from_millis(16);
    let mut last_draw = Instant::now() - FRAME;
    let mut shutdown_ack: Option<mpsc::Sender<()>> = None;
    loop {
        let now = Instant::now();
        let wait = if app.is_animating(now) {
            FRAME.saturating_sub(now.duration_since(last_draw))
        } else {
            Duration::from_secs(1)
        };
        let first = match rx.recv_timeout(wait) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut batch: Vec<Msg> = first.into_iter().collect();
        while let Ok(m) = rx.try_recv() {
            batch.push(m);
            if batch.len() > 512 {
                break;
            }
        }
        let now = Instant::now();
        for m in batch {
            match m {
                Msg::Event(e) => app.on_event(*e, now),
                Msg::Key(k, burst) => app.on_key(k, burst, now),
                Msg::Paste(s) => app.on_paste(&s),
                Msg::Line(s) => app.on_line(&s, now),
                Msg::Resize(w, h) => {
                    let _ = screen.resize(w as usize, h as usize);
                    app.resize(w as usize, h as usize);
                }
                Msg::ReadInput(tx) => app.request_input(tx),
                Msg::Approve {
                    chain_id,
                    chain,
                    reason,
                    effects,
                    tx,
                    auto,
                } => app.request_approval(&chain_id, &chain, &reason, &effects, tx, auto),
                Msg::Pick { title, items, tx } => app.open_picker(&title, items, tx),
                Msg::Prompt { label, mask, tx } => app.open_prompt(&label, mask, tx),
                Msg::Markdown(s) => app.commit_markdown(&s),
                Msg::Output { title, body } => app.output(&title, &body),
                Msg::Notice(l, s) => app.notice(l, &s),
                Msg::Error(s) => app.error(&s),
                Msg::Lines(l) => app.commit_raw(l),
                Msg::SetModel(m) => app.set_model(&m),
                Msg::SetSessionInfo(info) => app.set_session_info(*info),
                Msg::SetCap(c) => app.set_cap(c),
                Msg::SetShowThinking(on) => app.set_show_thinking(on),
                Msg::NewSession => app.new_session(),
                Msg::SetCommands(c) => app.set_extensions(c),
                Msg::Welcome => app.welcome(),
                Msg::DemoType(c) => app.demo_type(c),
                Msg::DemoSubmit => app.demo_submit(),
                Msg::Shutdown(ack) => shutdown_ack = Some(ack),
            }
        }
        if app.quit {
            quit.store(true, Ordering::SeqCst);
        }
        app.tick(now);
        if shutdown_ack.is_some() {
            break;
        }
        // Coalesce bursts (streamed output) to at most ~60 frames a second.
        let since = now.duration_since(last_draw);
        if since < min_frame {
            std::thread::sleep(min_frame - since);
        }
        draw(&mut app, &mut screen);
        last_draw = Instant::now();
    }
    // Final frame: commit what is left, then replace the live region with
    // nothing so the shell prompt lands right after the last output.
    let commits = app.take_commits();
    let _ = screen.frame(&commits, &[], None);
    let _ = screen.clear_live();
    if let Some(path) = history_file {
        save_history(&path, app.history());
    }
    if let Some(ack) = shutdown_ack {
        let _ = ack.send(());
    }
}

fn draw(app: &mut App, screen: &mut Screen) {
    let now = Instant::now();
    let commits = app.take_commits();
    let (live, cursor) = app.render_live(now);
    let _ = screen.frame(&commits, &live, cursor);
}

/// Reads terminal events. Keys that arrive together with others in one
/// burst are flagged, so an Enter inside a paste (Windows consoles do not
/// support bracketed paste) inserts a newline instead of sending.
fn input_loop(tx: Sender<Msg>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        match cevent::poll(Duration::from_millis(50)) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => break,
        }
        let mut batch = Vec::new();
        while let Ok(true) = cevent::poll(Duration::ZERO) {
            match cevent::read() {
                Ok(ev) => batch.push(ev),
                Err(_) => break,
            }
            if batch.len() > 4096 {
                break;
            }
        }
        let presses = batch
            .iter()
            .filter(|e| matches!(e, TermEvent::Key(k) if k.kind != KeyEventKind::Release))
            .count();
        let burst = presses > 2;
        for ev in batch {
            let msg = match ev {
                TermEvent::Key(k) if k.kind != KeyEventKind::Release => Msg::Key(k, burst),
                TermEvent::Paste(s) => Msg::Paste(s),
                TermEvent::Resize(w, h) => Msg::Resize(w, h),
                _ => continue,
            };
            if tx.send(msg).is_err() {
                return;
            }
        }
    }
}

fn stdin_loop(tx: Sender<Msg>) {
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) | Err(_) => {
                let _ = tx.send(Msg::Line("/quit".into()));
                return;
            }
            Ok(_) => {
                if tx
                    .send(Msg::Line(line.trim_end_matches(['\n', '\r']).to_owned()))
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !cfg!(windows) {
            let _ = crossterm::execute!(std::io::stdout(), cevent::PopKeyboardEnhancementFlags);
        }
        let _ = terminal::disable_raw_mode();
        let _ = crossterm::execute!(
            std::io::stdout(),
            cevent::DisableBracketedPaste,
            crossterm::cursor::Show
        );
        let _ = std::io::stdout().write_all(b"\r\n");
        prev(info);
    }));
}

fn load_history(path: &PathBuf) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|s| {
            s.lines()
                .filter(|l| !l.is_empty())
                .map(|l| l.replace("\\n", "\n"))
                .collect()
        })
        .unwrap_or_default()
}

fn save_history(path: &PathBuf, history: &[String]) {
    let body: String = history
        .iter()
        .rev()
        .take(500)
        .rev()
        .map(|h| format!("{}\n", h.replace('\n', "\\n")))
        .collect();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, body);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_match_like_the_safety_config() {
        assert!(glob_match("git push*", "git push origin main"));
        assert!(glob_match("curl * -X POST*", "curl api.dev -X POST -d x"));
        assert!(glob_match("pwd", "pwd"));
        assert!(!glob_match("pwd", "pwdx"));
        assert!(!glob_match("cat *", "concat x"));
    }

    #[test]
    fn fallback_classification_uses_safety_lists() {
        let safety = SafetyConfig::default();
        let shell = |c: &str| Action::Shell {
            cmd: c.into(),
            observe: false,
            timeout_secs: None,
            background: None,
        };
        assert_eq!(
            fallback_classify(&shell("pytest -q"), &safety),
            SideEffect::ReadOnly
        );
        assert_eq!(
            fallback_classify(&shell("git push origin x"), &safety),
            SideEffect::Irreversible
        );
        assert_eq!(
            fallback_classify(&shell("rm build.log"), &safety),
            SideEffect::Reversible
        );
        assert_eq!(
            fallback_classify(&shell("npm install left-pad"), &safety),
            SideEffect::Compensable
        );
    }
}
