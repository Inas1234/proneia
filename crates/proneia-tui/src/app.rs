//! All UI state, owned by the render thread. Events, keys and requests come
//! in; committed lines and the live region go out. No I/O happens here, so
//! the whole UI can be driven and inspected in tests.

use std::collections::{BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use proneia_protocol::config::{ModeCell, PermissionMode};
use proneia_protocol::event::NoticeLevel;
use proneia_protocol::{
    Cancel, Chain, ChainOutcome, ChainReport, Event, SessionStats, SideEffect, StepKind,
    StepReport, StepStatus,
};
use tokio::sync::oneshot;

use crate::SessionInfo;
use crate::commands::{self, CommandSpec, UiCommand};
use crate::frame;
use crate::input::Editor;
use crate::markdown::{self, MdState};
use crate::rail::{ChainView, RailOpts, StepState, fmt_duration};
use crate::status;
use crate::style::{Line, Style, sanitize, str_width, truncate_str, truncate_str_start};
use crate::theme::{Role, Theme};
use crate::wrap::{indent, wrap, wrap_text};

/// What `read_input` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserInput {
    Text(String),
    Command(UiCommand),
}

/// Frame period for animation (the coal, timers, flashes).
pub const FRAME: Duration = Duration::from_millis(90);
const DOUBLE_PRESS: Duration = Duration::from_millis(2000);
const PLACEHOLDER: &str = "Describe a task, or type / for commands";
const BUSY_PLACEHOLDER: &str = "Type to queue a follow-up";
/// How long status row 2 explains a mode after a switch.
const MODE_HINT: Duration = Duration::from_secs(3);
/// After an approval or the bypass confirm opens, Enter and letter keys
/// are ignored this long, so a key meant for the input box (Enter to queue
/// a follow-up, say) does not answer a prompt the user has not read.
const ANSWER_GRACE: Duration = Duration::from_millis(400);
/// The modes in shift+tab order, as the `/mode` picker lists them.
const MODES: [PermissionMode; 3] = [
    PermissionMode::AskMutating,
    PermissionMode::AskIrreversible,
    PermissionMode::Autonomous,
];
/// The welcome card's description of Proneia.
const ABOUT: &str = "Runs ahead of the model. It plans a chain of steps, predicts each result, and calls the model again only when a prediction fails.";
/// The welcome card's fixed tip.
const TRY_TIP: &str = "describe a bug, a failing test, or a small feature";
/// Terminal widths below which the welcome card drops its right column,
/// then its frame.
const WELCOME_TWO_COLUMNS: usize = 80;
const WELCOME_FRAMED: usize = 50;
/// Width of the welcome card's right column (the rail legend).
const LEGEND_W: usize = 41;
/// Where the welcome card's right column starts, at most.
const WELCOME_LEFT_W: usize = 52;
/// Rows the slash palette shows at once.
const PALETTE_ROWS: usize = 12;
/// Columns between picker columns.
const PICK_GAP: usize = 4;
/// What the bypass confirm says, as plain text for plain mode.
const BYPASS_WARNING: &str = "Proneia will run every chain without asking, including steps that cannot be undone: git push, deploys, kubectl, anything matched by safety.irreversible. File edits are still checkpointed. Meant for a sandbox or a throwaway branch.";

#[derive(Debug, Clone)]
pub struct AppOptions {
    pub show_predicates: bool,
    pub live_output_lines: usize,
    pub show_thinking: bool,
    pub version: String,
    /// Plain line mode (no live region): prompts that would be drawn there
    /// are printed instead.
    pub plain: bool,
}

impl Default for AppOptions {
    fn default() -> Self {
        Self {
            show_predicates: true,
            live_output_lines: 4,
            show_thinking: false,
            version: env!("CARGO_PKG_VERSION").into(),
            plain: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamMode {
    Unknown,
    Prose,
    /// Raw chain JSON from a text-tier model: not shown, only counted.
    Json,
}

#[derive(Debug)]
struct Stream {
    mode: StreamMode,
    partial: String,
    /// Raw text already committed this turn.
    committed: String,
    md: MdState,
    chars: usize,
    started_block: bool,
}

impl Default for Stream {
    fn default() -> Self {
        Self {
            mode: StreamMode::Unknown,
            partial: String::new(),
            committed: String::new(),
            md: MdState::default(),
            chars: 0,
            started_block: false,
        }
    }
}

struct Approval {
    chain_id: String,
    /// What the chain will do: files changed, steps that cannot be undone.
    summary: Vec<(String, Role)>,
    reason: String,
    /// Keys offered, top to bottom: `y a n` in ask, `y n` otherwise. Fixed
    /// when the prompt opens; a later mode change does not re-evaluate it.
    choices: Vec<char>,
    sel: usize,
    tx: Option<oneshot::Sender<bool>>,
    /// Demo mode: answer by itself at this time.
    auto: Option<(Instant, char)>,
    chosen: Option<(char, Instant)>,
    /// When it opened; see [`ANSWER_GRACE`].
    opened: Instant,
}

fn approval_label(key: char) -> &'static str {
    match key {
        'y' => "Run it",
        'a' => "Run it, and switch to auto: chains that can be undone stop asking",
        _ => "Don't run it",
    }
}

/// The confirm shown before the first switch into bypass. Choice 0 is
/// `n` (stay), preselected; choice 1 is `y`.
struct BypassConfirm {
    /// The mode kept on `n` or Esc.
    from: PermissionMode,
    sel: usize,
    /// When it opened; see [`ANSWER_GRACE`].
    opened: Instant,
}

/// One row of a [`Picker`].
pub struct PickItem {
    pub label: String,
    /// Dim text shown to the right (status, example, key found, ...).
    pub hint: String,
    /// Extra muted columns between the label and the hint, aligned across
    /// rows (e.g. route and auth for `/model`). A cell or hint reading
    /// `current` is drawn in gold.
    pub columns: Vec<String>,
}

/// An inline arrow-key menu: ↑/↓ to move, Enter to choose, Esc to cancel.
struct Picker {
    title: String,
    items: Vec<PickItem>,
    sel: usize,
    tx: Option<oneshot::Sender<Option<usize>>>,
    /// The `/mode` picker: the choice switches the mode instead of
    /// answering the CLI.
    modes: bool,
}

/// An inline single-line prompt, e.g. for an API key (optionally masked).
struct Prompt {
    label: String,
    mask: bool,
    buf: String,
    tx: Option<oneshot::Sender<Option<String>>>,
}

/// A block of the live region's lower part. `rank` 0 never gives way;
/// on a short screen the others are dropped lowest rank first. A part
/// with `shrink` forms takes them, largest first, before anything is cut.
struct LivePart {
    rank: u8,
    lines: Vec<Line>,
    cursor: Option<(usize, usize)>,
    shrink: Vec<Vec<Line>>,
}

impl LivePart {
    fn new(rank: u8, lines: Vec<Line>) -> Self {
        Self {
            rank,
            lines,
            cursor: None,
            shrink: Vec::new(),
        }
    }

    fn keep(lines: Vec<Line>, cursor: Option<(usize, usize)>) -> Self {
        Self {
            rank: 0,
            lines,
            cursor,
            shrink: Vec::new(),
        }
    }
}

pub struct App {
    pub theme: Theme,
    opts: AppOptions,
    commits: Vec<Line>,
    last_commit_blank: bool,
    /// The last block was a one-line notice; consecutive notices group.
    last_was_notice: bool,
    width: usize,
    height: usize,
    start: Instant,

    model: String,
    cwd: String,
    cap: u32,
    stats: SessionStats,
    header_shown: bool,
    /// Model name, route, branch and context window for the status rows.
    info: SessionInfo,
    /// The session's permission mode, shared with the executor: shift+tab,
    /// `/mode` and answering `a` write it; the executor reads it per chain.
    mode_cell: ModeCell,
    /// Bypass was confirmed (or the session started in it): switching to
    /// it again needs no confirm.
    bypass_confirmed: bool,
    confirm: Option<BypassConfirm>,
    /// The mode just switched to, explained on status row 2 until then.
    mode_hint: Option<(PermissionMode, Instant)>,
    /// Prompt size of the last model call (fresh + cached input tokens).
    last_input_tokens: u64,
    /// A task was sent this session: status row 2 shows the ledger.
    task_started: bool,
    /// Session stats when the current task started; the Done card shows
    /// the difference.
    task_base: SessionStats,
    /// When the current task was sent. Core adds a run's wall time only
    /// after `TaskFinished`, so the Done card times the task itself.
    task_started_at: Option<Instant>,
    /// Files the current task changed: `(chain, step, path)` of each passed
    /// `edit`/`write`, dropped again when that step is undone.
    changed: Vec<(String, String, String)>,

    thinking: Option<(u32, Instant)>,
    thinking_text: String,
    stream: Stream,
    chain: Option<ChainView>,
    approval: Option<Approval>,
    picker: Option<Picker>,
    prompt: Option<Prompt>,

    editor: Editor,
    completion_sel: usize,
    /// Esc closed the palette over a `/word` mid-message; typing reopens it.
    completion_hidden: bool,
    /// The provider's usage limits, newest reading per label.
    usage_limits: Vec<proneia_protocol::UsageLimit>,
    extensions: Vec<CommandSpec>,
    busy_since: Option<Instant>,
    waiter: Option<oneshot::Sender<UserInput>>,
    queued: VecDeque<UserInput>,
    last_echo: Option<String>,
    ctrl_c_at: Option<Instant>,
    hint: Option<(String, Role, Instant)>,
    cancelling: bool,
    cancel: Option<Cancel>,
    background: Option<crate::BackgroundLister>,
    pub quit: bool,
}

impl App {
    pub fn new(theme: Theme, opts: AppOptions, width: usize, height: usize) -> Self {
        Self {
            theme,
            opts,
            commits: Vec::new(),
            last_commit_blank: true,
            last_was_notice: false,
            width: width.max(1),
            height: height.max(1),
            start: Instant::now(),
            model: String::new(),
            cwd: String::new(),
            cap: 0,
            stats: SessionStats::default(),
            header_shown: false,
            info: SessionInfo::default(),
            mode_cell: ModeCell::new(PermissionMode::AskIrreversible),
            bypass_confirmed: false,
            confirm: None,
            mode_hint: None,
            last_input_tokens: 0,
            task_started: false,
            task_base: SessionStats::default(),
            task_started_at: None,
            changed: Vec::new(),
            thinking: None,
            thinking_text: String::new(),
            stream: Stream::default(),
            chain: None,
            approval: None,
            picker: None,
            prompt: None,
            editor: Editor::new(),
            completion_sel: 0,
            completion_hidden: false,
            usage_limits: Vec::new(),
            extensions: Vec::new(),
            busy_since: None,
            waiter: None,
            queued: VecDeque::new(),
            last_echo: None,
            ctrl_c_at: None,
            hint: None,
            cancelling: false,
            cancel: None,
            background: None,
            quit: false,
        }
    }

    pub fn set_cancel(&mut self, c: Option<Cancel>) {
        self.cancel = c;
    }

    /// Where the row of running background processes comes from.
    pub fn set_background(&mut self, f: Option<crate::BackgroundLister>) {
        self.background = f;
    }

    pub fn set_history(&mut self, h: Vec<String>) {
        self.editor = Editor::with_history(h);
    }

    pub fn history(&self) -> &[String] {
        self.editor.history()
    }

    pub fn set_extensions(&mut self, ext: Vec<CommandSpec>) {
        self.extensions = ext;
    }

    pub fn set_model(&mut self, m: &str) {
        // Another provider means another account and other limits.
        if self.model.split(':').next() != m.split(':').next() {
            self.usage_limits.clear();
        }
        self.model = m.to_owned();
    }

    /// A new session began: the ledger, context reading and task state start
    /// over. What is on screen stays in the scrollback.
    pub fn new_session(&mut self) {
        self.stats = Default::default();
        self.task_started = false;
        self.last_input_tokens = 0;
    }

    pub fn set_cap(&mut self, cap: u32) {
        self.cap = cap;
    }

    pub fn set_session_info(&mut self, info: SessionInfo) {
        // Another model: the last reading was against a different window.
        if info.context_window != self.info.context_window {
            self.last_input_tokens = 0;
        }
        self.info = info;
    }

    /// Share the session's mode cell. Starting in bypass counts as having
    /// confirmed it.
    pub fn set_mode_cell(&mut self, cell: ModeCell) {
        if cell.get() == PermissionMode::Autonomous {
            self.bypass_confirmed = true;
        }
        self.mode_cell = cell;
    }

    pub fn mode(&self) -> PermissionMode {
        self.mode_cell.get()
    }

    /// Switch to `m` (shift+tab, `/mode`, the mode picker). The first
    /// switch into bypass opens a confirm instead.
    pub fn request_mode(&mut self, m: PermissionMode, now: Instant) {
        let from = self.mode();
        if m == PermissionMode::Autonomous && from != m && !self.bypass_confirmed {
            self.confirm = Some(BypassConfirm {
                from,
                sel: 0,
                opened: now,
            });
            // Plain mode has no live region to draw the confirm in.
            if self.opts.plain {
                let msg = format!(
                    "Switch to bypass? {BYPASS_WARNING} Type yes to switch; anything else stays in {}.",
                    from.ui_name()
                );
                self.notice(NoticeLevel::Warn, &msg);
            }
            return;
        }
        self.set_mode(m, now);
    }

    fn set_mode(&mut self, m: PermissionMode, now: Instant) {
        self.mode_cell.set(m);
        self.mode_hint = Some((m, now + MODE_HINT));
        self.hint = None;
    }

    /// `/mode` in plain mode: the modes as notices, the current one marked.
    fn list_modes(&mut self) {
        let current = self.mode();
        self.notice(
            NoticeLevel::Info,
            "Permission modes; switch with /mode ask, /mode auto or /mode bypass:",
        );
        for m in MODES {
            let mark = if m == current { " (current)" } else { "" };
            let msg = format!("{}{mark}: {}", m.ui_name(), m.description());
            self.notice(NoticeLevel::Info, &msg);
        }
    }

    fn open_mode_picker(&mut self) {
        let current = self.mode();
        let items = MODES
            .iter()
            .map(|m| PickItem {
                label: m.ui_name().into(),
                hint: m.description().into(),
                columns: Vec::new(),
            })
            .collect();
        self.picker = Some(Picker {
            title: "Permission mode".into(),
            items,
            sel: MODES.iter().position(|m| *m == current).unwrap_or(0),
            tx: None,
            modes: true,
        });
    }

    fn confirm_key(&mut self, key: KeyCode, now: Instant) {
        let Some(c) = &mut self.confirm else { return };
        let fresh = now.saturating_duration_since(c.opened) < ANSWER_GRACE;
        match key {
            KeyCode::Esc => self.answer_confirm(false, now),
            KeyCode::Up | KeyCode::Down | KeyCode::Char('k' | 'j') => c.sel = 1 - c.sel,
            _ if fresh => {}
            KeyCode::Char('y' | 'Y') => self.answer_confirm(true, now),
            KeyCode::Char('n' | 'N') => self.answer_confirm(false, now),
            KeyCode::Enter => {
                let yes = c.sel == 1;
                self.answer_confirm(yes, now);
            }
            _ => {}
        }
    }

    fn answer_confirm(&mut self, yes: bool, now: Instant) {
        if self.confirm.take().is_some() && yes {
            self.bypass_confirmed = true;
            self.set_mode(PermissionMode::Autonomous, now);
        }
    }

    /// Show or hide the model's thinking stream from now on.
    pub fn set_show_thinking(&mut self, on: bool) {
        self.opts.show_thinking = on;
        if !on {
            self.thinking_text.clear();
        }
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        self.width = width.max(1);
        self.height = height.max(1);
    }

    pub fn take_commits(&mut self) -> Vec<Line> {
        std::mem::take(&mut self.commits)
    }

    pub fn is_busy(&self) -> bool {
        self.busy_since.is_some()
    }

    fn frame_no(&self, now: Instant) -> usize {
        (now.duration_since(self.start).as_millis() / FRAME.as_millis()) as usize
    }

    pub fn is_animating(&self, now: Instant) -> bool {
        self.thinking.is_some()
            || self.busy_since.is_some()
            || self.chain.as_ref().is_some_and(|c| c.is_animating(now))
            || self.hint.is_some()
            || self.mode_hint.is_some()
            || self
                .approval
                .as_ref()
                .is_some_and(|a| a.auto.is_some() || a.chosen.is_some())
    }

    // ------------------------------------------------------------------
    // Committing

    /// Commit a block, separated from the previous one by a blank line.
    fn commit_block(&mut self, lines: Vec<Line>) {
        if lines.is_empty() {
            return;
        }
        if !self.last_commit_blank {
            self.commits.push(Line::new());
        }
        self.push_lines(lines);
        self.last_was_notice = false;
    }

    /// Commit a notice. Notices that follow each other stay together.
    fn commit_notice(&mut self, lines: Vec<Line>) {
        if self.last_was_notice {
            self.push_lines(lines);
        } else {
            self.commit_block(lines);
        }
        self.last_was_notice = true;
    }

    fn push_lines(&mut self, lines: Vec<Line>) {
        for l in lines {
            self.last_commit_blank = l.is_empty();
            self.commits.push(l);
        }
    }

    pub fn commit_raw(&mut self, lines: Vec<Line>) {
        self.commit_block(lines);
    }

    fn usable(&self) -> usize {
        self.width.saturating_sub(1).max(10)
    }

    /// Width markdown renders at: prose rows keep two columns for the
    /// speaker mark or its hanging indent.
    fn prose_width(&self) -> usize {
        self.usable().saturating_sub(2).max(8)
    }

    /// Give rendered prose its voice: the first row of a block starts with
    /// the speaker mark at column 0, every other row hangs two columns in.
    fn prose_lines(&self, rendered: Vec<Line>, first_of_block: bool) -> Vec<Line> {
        let mut need_mark = first_of_block;
        rendered
            .into_iter()
            .map(|l| {
                if l.is_empty() || l.plain_text().is_empty() {
                    return Line::new();
                }
                let lead = if std::mem::take(&mut need_mark) {
                    Line::styled(
                        format!("{} ", self.theme.glyphs.mark),
                        self.theme.style(Role::Accent),
                    )
                } else {
                    indent(2)
                };
                let mut out = lead;
                out.extend(l);
                out
            })
            .collect()
    }

    pub fn commit_markdown(&mut self, text: &str) {
        let rendered = markdown::render(text, &self.theme, self.prose_width());
        let lines = self.prose_lines(rendered, true);
        self.commit_block(lines);
    }

    pub fn notice(&mut self, level: NoticeLevel, msg: &str) {
        let (glyph, role) = match level {
            NoticeLevel::Info => (self.theme.glyphs.info, Role::Muted),
            NoticeLevel::Warn => (self.theme.glyphs.warn, Role::Warn),
        };
        let first = indent(2)
            .push(glyph, self.theme.style(role))
            .push(" ", Style::PLAIN);
        let text_role = if level == NoticeLevel::Warn {
            Role::Text
        } else {
            Role::Muted
        };
        let lines = wrap_text(
            &sanitize(msg),
            self.theme.style(text_role),
            self.usable(),
            &first,
            &indent(4),
        );
        self.commit_notice(lines);
    }

    pub fn error(&mut self, msg: &str) {
        let g = self.theme.glyphs;
        let first = indent(2)
            .push(g.error, self.theme.style(Role::Surprise))
            .push(" ", Style::PLAIN);
        let lines = wrap_text(
            &sanitize(msg),
            self.theme.style(Role::Text),
            self.usable(),
            &first,
            &indent(4),
        );
        self.commit_notice(lines);
    }

    /// Output of a command: a title and a preformatted body.
    pub fn output(&mut self, title: &str, body: &str) {
        let mut lines = Vec::new();
        if !title.is_empty() {
            lines.push(indent(2).push(sanitize(title), self.theme.style(Role::Text).bold()));
        }
        for l in sanitize(body).lines() {
            let line = indent(4).push(l, self.theme.style(Role::Text));
            lines.extend(wrap(&line, self.usable(), &Line::new(), &indent(4)));
        }
        self.commit_block(lines);
    }

    fn echo_user(&mut self, text: &str) {
        let g = self.theme.glyphs;
        let first = Line::styled(
            format!("{} ", g.prompt),
            self.theme.style(Role::Accent).bold(),
        );
        let mut lines = Vec::new();
        for (i, l) in sanitize(text).lines().enumerate() {
            let lead = if i == 0 { first.clone() } else { indent(2) };
            lines.extend(wrap_text(
                l,
                self.theme.style(Role::Text).bold(),
                self.usable(),
                &lead,
                &indent(2),
            ));
        }
        self.commit_block(lines);
        self.last_echo = Some(text.to_owned());
    }

    /// Commit the welcome card, once per session: framed, with the rail
    /// legend beside it from 80 columns, and three plain lines under 50.
    pub fn welcome(&mut self) {
        if self.header_shown {
            return;
        }
        self.header_shown = true;
        // Plain and print mode get the compact header: their width is a
        // guess, and a framed card is noise in a log.
        let lines = if self.opts.plain || self.width < WELCOME_FRAMED {
            self.welcome_header()
        } else {
            self.welcome_card()
        };
        self.commit_block(lines);
    }

    /// Model display name, route and auth kind; the raw spec until the CLI
    /// sends a [`SessionInfo`].
    fn model_parts(&self) -> (String, String, String) {
        let i = &self.info;
        if i.model_display.is_empty() {
            let auth = if self.model.starts_with("claude-code") {
                "subscription"
            } else {
                ""
            };
            (self.model.clone(), String::new(), auth.to_owned())
        } else {
            (i.model_display.clone(), i.route.clone(), i.auth.clone())
        }
    }

    fn welcome_card(&self) -> Vec<Line> {
        let t = &self.theme;
        let g = t.glyphs;
        let w = self.usable();
        let inner = frame::boxed_rows_inner_width(w);
        let two = self.width >= WELCOME_TWO_COLUMNS;
        let left_w = if two {
            inner.saturating_sub(LEGEND_W).min(WELCOME_LEFT_W)
        } else {
            inner
        };
        // Left column text keeps two columns clear of the legend.
        let ww = if two { left_w.saturating_sub(2) } else { inner };
        let muted = t.style(Role::Muted);
        let text = t.style(Role::Text);

        let mut left = wrap_text(ABOUT, text, ww, &indent(1), &indent(1));
        left.push(Line::new());
        let key = |k: &str| indent(1).push(format!("{k:<7}"), muted);
        let (display, route, auth) = self.model_parts();
        if !display.is_empty() {
            let mut v = Line::styled(sanitize(&display), text);
            let via: Vec<&str> = [route.as_str(), auth.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect();
            if !via.is_empty() {
                v.add(format!(" {}", sanitize(&via.join(", "))), muted);
            }
            left.extend(wrap(&v, ww, &key("model"), &indent(8)));
        }
        let cwd = self.status_info().cwd;
        if !cwd.is_empty() {
            let mut v = Line::styled(sanitize(&short_home(&cwd)), text);
            if let Some(b) = self.info.branch.as_deref().filter(|b| !b.is_empty()) {
                v.add(" (", muted);
                v.add(sanitize(b), t.style(Role::Rewind));
                v.add(")", muted);
            }
            left.extend(wrap(&v, ww, &key("cwd"), &indent(8)));
        }
        if !self.info.instructions.is_empty() {
            let v = Line::styled(sanitize(&self.info.instructions.join(", ")), text);
            left.extend(wrap(&v, ww, &key("rules"), &indent(8)));
        }
        if self.cap > 0 {
            let v = Line::styled(format!("up to {} steps per model call", self.cap), text);
            left.extend(wrap(&v, ww, &key("chain"), &indent(8)));
        }

        let mut right: Vec<Line> = Vec::new();
        if two {
            let rw = inner - left_w;
            right.push(Line::styled("Reading the rail", text.bold()));
            let (pass, flare, rewind) = (
                t.style(Role::Pass),
                t.style(Role::Surprise),
                t.style(Role::Rewind),
            );
            let legend = [
                (g.pending, "pending", muted, muted, "the prediction, in gray"),
                (g.pass, "held", pass.bold(), pass, "it turns gold when it holds"),
                (g.surprise, "surprise", flare, flare, "expected vs got, then replan"),
                (g.undone, "undone", rewind, rewind, "files back at the checkpoint"),
            ];
            for (glyph, label, glyph_style, label_style, about) in legend {
                let mut l = Line::styled(glyph, glyph_style)
                    .push(" ", Style::PLAIN)
                    .push(label, label_style);
                l.pad_to(str_width(glyph) + 12);
                l.add(about, muted);
                right.push(l.truncate(rw, g.ellipsis));
            }
            if let Some(last) = &self.info.last_task {
                right.push(Line::new());
                right.push(Line::styled("Last session here", text.bold()));
                let summary = sanitize(last.summary.lines().next().unwrap_or(""));
                right.push(
                    Line::styled(g.done, pass)
                        .push(" ", Style::PLAIN)
                        .push(summary, text)
                        .truncate(rw, g.ellipsis),
                );
                let mut l = if last.baseline > last.turns {
                    Line::styled(
                        format!("{} instead of {}", model_calls(last.turns), last.baseline),
                        pass,
                    )
                } else {
                    Line::styled(model_calls(last.turns), text)
                };
                if !last.age.is_empty() {
                    l.add(format!("  {}", sanitize(&last.age)), muted);
                }
                right.push(l.truncate(rw, g.ellipsis));
            }
        }

        let mut body = vec![Line::new()];
        for i in 0..left.len().max(right.len()) {
            let mut row = left.get(i).cloned().unwrap_or_default();
            if let Some(r) = right.get(i) {
                row.pad_to(left_w);
                row.extend(r.clone());
            }
            body.push(row);
        }
        body.push(Line::new());
        body.extend(wrap_text(
            TRY_TIP,
            text,
            inner,
            &indent(1).push("Try  ", muted),
            &indent(6),
        ));
        body.push(Line::new());
        let title = Line::styled(g.mark, t.style(Role::Accent))
            .push(" ", Style::PLAIN)
            .push("proneia", t.style(Role::Accent).bold())
            .push(" ", Style::PLAIN)
            .push(sanitize(&self.opts.version), muted);
        frame::boxed(t, w, t.style(Role::Faint), Some(title), &body)
    }

    /// The welcome on a narrow terminal: three unframed lines.
    fn welcome_header(&self) -> Vec<Line> {
        let t = &self.theme;
        let g = t.glyphs;
        let w = self.usable();
        let first = indent(2)
            .push(g.mark, t.style(Role::Accent))
            .push(" ", Style::PLAIN)
            .push("proneia", t.style(Role::Accent).bold())
            .push(format!(" {}", sanitize(&self.opts.version)), t.style(Role::Muted));
        let mut info = indent(4);
        let (display, _, _) = self.model_parts();
        if !display.is_empty() {
            info.add(sanitize(&display), t.style(Role::Text));
            info.add("   ", Style::PLAIN);
        }
        let cwd = self.status_info().cwd;
        if !cwd.is_empty() {
            let branch = self
                .info
                .branch
                .as_deref()
                .filter(|b| !b.is_empty())
                .map(sanitize);
            // The branch keeps its place; the path gives way from the start.
            let branch_w = branch.as_ref().map_or(0, |b| str_width(b) + 3);
            let room = w.saturating_sub(info.width() + branch_w).max(8);
            info.add(
                truncate_str_start(&sanitize(&short_home(&cwd)), room, g.ellipsis),
                t.style(Role::Text),
            );
            if let Some(b) = branch {
                info.add(" (", t.style(Role::Muted));
                info.add(b, t.style(Role::Rewind));
                info.add(")", t.style(Role::Muted));
            }
        }
        let hint = indent(4).push("Type a task, or /help for commands", t.style(Role::Muted));
        vec![
            first.truncate(w, g.ellipsis),
            info.truncate(w, g.ellipsis),
            hint.truncate(w, g.ellipsis),
        ]
    }

    pub fn help(&mut self) {
        let t = &self.theme;
        let mut lines = vec![indent(2).push("Commands", t.style(Role::Text).bold())];
        let mut all = commands::builtins();
        all.extend(self.extensions.iter().cloned());
        let name_w = all
            .iter()
            .map(|c| str_width(&c.name) + str_width(&c.args) + 2)
            .max()
            .unwrap_or(10);
        for c in &all {
            let mut l = indent(4).push(format!("/{}", c.name), t.style(Role::Accent));
            if !c.args.is_empty() {
                l.add(format!(" {}", c.args), t.style(Role::Muted));
            }
            l.pad_to(4 + name_w + 2);
            l.add(c.about.clone(), t.style(Role::Text));
            lines.push(l.truncate(self.usable(), t.glyphs.ellipsis));
        }
        lines.push(Line::new());
        lines.extend(self.keys_lines());
        self.commit_block(lines);
    }

    /// `?` on an empty input: the Keys section of `/help` on its own.
    pub fn show_keys(&mut self) {
        let lines = self.keys_lines();
        self.commit_block(lines);
    }

    fn keys_lines(&self) -> Vec<Line> {
        let t = &self.theme;
        let mut lines = vec![indent(2).push("Keys", t.style(Role::Text).bold())];
        let keys = [
            ("Enter", "send"),
            ("Shift-Enter, Ctrl-J, \\ Enter", "new line"),
            ("Up / Down", "history"),
            ("Tab", "complete a command"),
            ("Shift-Tab", "next permission mode"),
            ("Esc", "cancel the running task"),
            ("Ctrl-C", "clear input, cancel, or press twice to quit"),
            ("Ctrl-U / Ctrl-K / Ctrl-W", "delete to start / end / word"),
            ("?", "these keys, on an empty input"),
        ];
        for (k, d) in keys {
            let mut l = indent(4).push(k, t.style(Role::Muted));
            l.pad_to(32);
            l.add(d, t.style(Role::Text));
            lines.push(l.truncate(self.usable(), t.glyphs.ellipsis));
        }
        lines
    }

    // ------------------------------------------------------------------
    // Events

    pub fn on_event(&mut self, ev: Event, now: Instant) {
        match ev {
            Event::SessionStarted {
                model,
                cwd,
                max_chain_len,
                ..
            } => {
                self.model = model;
                self.cwd = cwd;
                self.cap = max_chain_len;
                self.stats.max_chain_len = max_chain_len;
                self.welcome();
            }
            Event::UserMessage { text } => {
                // Text the input box did not deliver is a task the CLI
                // started itself (`proneia "task"`, `-p`, `--resume`):
                // it starts here, so its Done card counts from now and Esc
                // can cancel it.
                if self.last_echo.as_deref() != Some(text.as_str()) {
                    self.echo_user(&text);
                    self.begin_task(now);
                    self.busy_since.get_or_insert(now);
                }
                self.last_echo = None;
            }
            Event::EditLocated {
                chain_id,
                step_id,
                line,
            } => {
                if let Some(c) = self.chain_for(&chain_id) {
                    c.edit_located(&step_id, line);
                }
            }
            Event::WriteLocated {
                chain_id,
                step_id,
                exists,
            } => {
                if let Some(c) = self.chain_for(&chain_id) {
                    c.write_located(&step_id, exists);
                }
            }
            // The mode is read from the shared cell when drawing.
            Event::PermissionModeChanged { .. } => {}
            Event::TurnStarted { turn } => {
                self.flush_stream();
                self.stream = Stream::default();
                self.thinking = Some((turn, now));
                self.thinking_text.clear();
            }
            Event::ModelTextDelta { text } => self.stream_text(&text),
            Event::ModelThinkingDelta { text } => {
                if self.opts.show_thinking {
                    self.thinking_text.push_str(&text);
                    let keep = 400;
                    if self.thinking_text.len() > keep * 2 {
                        let cut = self.thinking_text.len() - keep;
                        let cut = (cut..self.thinking_text.len())
                            .find(|i| self.thinking_text.is_char_boundary(*i))
                            .unwrap_or(0);
                        self.thinking_text.drain(..cut);
                    }
                }
            }
            Event::TurnFinished { usage, .. } => {
                self.last_input_tokens = usage.input_tokens + usage.cached_input_tokens;
                self.thinking = None;
                self.thinking_text.clear();
            }
            Event::AssistantText { text } => {
                self.thinking = None;
                let shown = std::mem::take(&mut self.stream.committed);
                let partial = std::mem::take(&mut self.stream.partial);
                let started = self.stream.started_block;
                self.stream = Stream::default();
                let rest = if !started {
                    text.as_str()
                } else if let Some(r) = text.strip_prefix(shown.as_str()) {
                    r
                } else if text.trim() == format!("{shown}{partial}").trim() {
                    ""
                } else {
                    text.as_str()
                };
                let rest = rest.trim_start_matches('\n');
                if !rest.trim().is_empty() {
                    let rendered = markdown::render(rest, &self.theme, self.prose_width());
                    let lines = self.prose_lines(rendered, !started);
                    if started {
                        self.push_lines(lines)
                    } else {
                        self.commit_block(lines)
                    }
                }
            }
            Event::ChainParsed { chain_id, chain } => {
                // A chain whose steps streamed in is already on screen:
                // fill in the rest and keep what its steps have done.
                if let Some(c) = self.chain_for(&chain_id).filter(|c| !c.is_finished()) {
                    c.update(&chain);
                } else {
                    self.start_chain(&chain_id, &chain, now);
                }
            }
            Event::ChainStepParsed { chain_id, step } => {
                if self.chain_for(&chain_id).is_none() {
                    let empty = Chain {
                        note: String::new(),
                        atomic: false,
                        steps: Vec::new(),
                    };
                    self.start_chain(&chain_id, &empty, now);
                }
                if let Some(c) = self.chain_for(&chain_id) {
                    c.push_step(&step);
                }
            }
            Event::ChainRejected { chain_id, errors } => {
                self.thinking = None;
                self.flush_stream();
                let matches = self.chain.as_ref().is_some_and(|c| c.id == chain_id);
                if matches {
                    if let Some(c) = &mut self.chain {
                        c.outcome = Some(ChainOutcome::Rejected {
                            errors: errors.clone(),
                        });
                    }
                    self.commit_chain();
                } else {
                    let t = &self.theme;
                    let l = indent(2)
                        .push(t.glyphs.surprise, t.style(Role::Surprise))
                        .push(" ", Style::PLAIN)
                        .push(chain_id.clone(), t.style(Role::Accent).bold())
                        .push("  chain rejected before running", t.style(Role::Text));
                    self.commit_block(vec![l]);
                }
                let mut lines = Vec::new();
                for e in &errors {
                    let first = indent(6)
                        .push(self.theme.glyphs.bullet, self.theme.style(Role::Muted))
                        .push(" ", Style::PLAIN);
                    lines.extend(wrap_text(
                        &sanitize(e),
                        self.theme.style(Role::Muted),
                        self.usable(),
                        &first,
                        &indent(8),
                    ));
                }
                self.push_lines(lines);
            }
            Event::ApprovalRequested { .. } | Event::ApprovalResolved { .. } => {}
            Event::StepStarted {
                chain_id, step_id, ..
            } => {
                if let Some(c) = self.chain_for(&chain_id) {
                    c.step_started(&step_id, now);
                }
            }
            Event::StepOutputDelta {
                chain_id,
                step_id,
                text,
            } => {
                if let Some(c) = self.chain_for(&chain_id) {
                    c.output(&step_id, &text);
                }
            }
            Event::Checkpointed {
                chain_id, step_id, ..
            } => {
                if let Some(c) = self.chain_for(&chain_id) {
                    c.checkpointed(&step_id);
                }
            }
            Event::StepFinished { chain_id, report } => {
                self.track_change(&chain_id, &report);
                if let Some(c) = self.chain_for(&chain_id) {
                    c.step_finished(&report, now);
                }
            }
            Event::Surprise {
                chain_id,
                step_id,
                expected,
                got,
            } => {
                if let Some(c) = self.chain_for(&chain_id) {
                    c.surprise(&step_id, &expected, &got, now);
                }
            }
            Event::RolledBack {
                chain_id,
                description,
                ..
            } => {
                if let Some(c) = self.chain_for(&chain_id) {
                    c.rolled_back(&description);
                }
            }
            Event::ChainFinished { report } => {
                for r in &report.steps {
                    self.track_change(&report.chain_id, r);
                }
                self.finish_chain(&report);
            }
            Event::ChainLengthAdjusted {
                from,
                to,
                clean_rate,
            } => {
                self.cap = to;
                self.stats.max_chain_len = to;
                self.cap_notice(from, to, clean_rate);
            }
            Event::NoteAdded { line } => {
                let t = &self.theme;
                let first = indent(2)
                    .push(t.glyphs.note, t.style(Role::Accent))
                    .push(" ", Style::PLAIN)
                    .push("note  ", t.style(Role::Muted));
                let lines = wrap_text(
                    &sanitize(&line),
                    t.style(Role::Text),
                    self.usable(),
                    &first,
                    &indent(10),
                );
                self.commit_notice(lines);
            }
            Event::ContextMasked {
                entries,
                tokens_freed,
            } => {
                let msg = format!(
                    "Masked {entries} old output{} to keep the context small ({} tokens freed).",
                    if entries == 1 { "" } else { "s" },
                    fmt_tokens(tokens_freed)
                );
                self.notice(NoticeLevel::Info, &msg);
            }
            Event::UsageLimits { limits } => {
                for l in limits {
                    match self.usage_limits.iter_mut().find(|o| o.label == l.label) {
                        Some(o) => *o = l,
                        None => self.usage_limits.push(l),
                    }
                }
            }
            Event::StatsUpdated { stats } => {
                if stats.max_chain_len > 0 {
                    self.cap = stats.max_chain_len;
                }
                self.stats = stats;
            }
            Event::TaskFinished { summary, stats } => {
                self.thinking = None;
                self.busy_since = None;
                self.cancelling = false;
                self.flush_stream();
                self.commit_chain();
                if stats.max_chain_len > 0 {
                    self.cap = stats.max_chain_len;
                }
                self.stats = stats;
                self.task_card(&summary, now);
            }
            Event::Notice { level, message } => self.notice(level, &message),
            Event::Error { message } => {
                self.thinking = None;
                self.error(&message);
            }
        }
    }

    /// Commit the previous rail and show a new one.
    fn start_chain(&mut self, chain_id: &str, chain: &Chain, now: Instant) {
        self.thinking = None;
        self.flush_stream();
        self.stream = Stream::default();
        self.commit_chain();
        self.chain = Some(ChainView::new(chain_id, chain, now));
    }

    fn chain_for(&mut self, id: &str) -> Option<&mut ChainView> {
        self.chain.as_mut().filter(|c| c.id == id)
    }

    fn finish_chain(&mut self, report: &ChainReport) {
        if let Some(c) = self.chain.as_mut().filter(|c| c.id == report.chain_id) {
            c.finish(report);
        } else {
            // A report for a chain we never saw parsed: still show its outcome.
            let mut v = ChainView::new(
                &report.chain_id,
                &Chain {
                    note: report.note.clone(),
                    atomic: report.atomic,
                    steps: vec![],
                },
                Instant::now(),
            );
            v.finish(report);
            self.chain = Some(v);
        }
        self.commit_chain();
    }

    /// Move the current chain rail into scrollback.
    fn commit_chain(&mut self) {
        if let Some(c) = self.chain.take() {
            let settled = Instant::now() + Duration::from_secs(60);
            let opts = RailOpts {
                predicates: self.opts.show_predicates,
                tail_lines: 0,
                frame: 0,
            };
            let lines = c.render(&self.theme, self.usable(), settled, opts);
            self.commit_block(lines);
        }
    }

    fn cap_notice(&mut self, from: u32, to: u32, clean_rate: f32) {
        let t = &self.theme;
        let g = t.glyphs;
        let (arrow, role, verb) = if to >= from {
            (g.up, Role::Pass, "raised")
        } else {
            (g.down, Role::Warn, "lowered")
        };
        let pct = (clean_rate * 100.0).round() as u32;
        let why = if to >= from {
            format!("{pct}% of recent chains ran clean, so chains may run longer")
        } else {
            format!("only {pct}% of recent chains ran clean, so chains will be shorter")
        };
        let l = indent(2)
            .push(arrow, t.style(role).bold())
            .push(" ", Style::PLAIN)
            .push(
                format!("chain cap {verb} {from} {} {to}", g.arrow),
                t.style(Role::Text),
            )
            .push("  ", Style::PLAIN);
        let lines = wrap_text(&why, t.style(Role::Muted), self.usable(), &l, &indent(4));
        self.commit_notice(lines);
    }

    /// Note an `edit`/`write` that ran (passed, observed, or surprised:
    /// it may still have changed the file) for the Done card, or drop one
    /// that was undone.
    fn track_change(&mut self, chain_id: &str, r: &StepReport) {
        if !matches!(r.kind, StepKind::Edit | StepKind::Write) {
            return;
        }
        let same = |c: &String, s: &String| c == chain_id && *s == r.id;
        match r.status {
            StepStatus::Passed | StepStatus::Observed | StepStatus::Surprised => {
                if self.changed.iter().any(|(c, s, _)| same(c, s)) {
                    return;
                }
                let path = self
                    .chain
                    .as_ref()
                    .filter(|c| c.id == chain_id)
                    .and_then(|c| c.steps.iter().find(|s| s.id == r.id))
                    .map(|s| s.target.clone())
                    .unwrap_or_else(|| {
                        r.summary
                            .split_once(' ')
                            .map(|(_, p)| p.to_owned())
                            .unwrap_or_default()
                    });
                if !path.is_empty() {
                    self.changed.push((chain_id.to_owned(), r.id.clone(), path));
                }
            }
            StepStatus::RolledBack => self.changed.retain(|(c, s, _)| !same(c, s)),
            _ => {}
        }
    }

    /// A task starts: its Done card counts from here.
    fn begin_task(&mut self, now: Instant) {
        self.task_base = self.stats.clone();
        self.task_started_at = Some(now);
        self.changed.clear();
        self.task_started = true;
    }

    /// What the task that just finished did: the session stats minus the
    /// stats when it started. Core sends `TaskFinished` before it adds the
    /// run's wall time (that follows in `StatsUpdated`), so when the wall
    /// time has not moved the task's own elapsed time stands in.
    fn task_stats(&self, now: Instant) -> SessionStats {
        let (s, b) = (&self.stats, &self.task_base);
        let wall_ms = match s.wall_ms.saturating_sub(b.wall_ms) {
            0 => self
                .task_started_at
                .map_or(0, |at| now.saturating_duration_since(at).as_millis() as u64),
            ms => ms,
        };
        SessionStats {
            turns: s.turns.saturating_sub(b.turns),
            chains: s.chains.saturating_sub(b.chains),
            clean_chains: s.clean_chains.saturating_sub(b.clean_chains),
            surprise_chains: s.surprise_chains.saturating_sub(b.surprise_chains),
            steps_run: s.steps_run.saturating_sub(b.steps_run),
            turns_saved: s.turns_saved.saturating_sub(b.turns_saved),
            input_tokens: s.input_tokens.saturating_sub(b.input_tokens),
            cached_input_tokens: s.cached_input_tokens.saturating_sub(b.cached_input_tokens),
            output_tokens: s.output_tokens.saturating_sub(b.output_tokens),
            cost_usd: match (s.cost_usd, b.cost_usd) {
                (Some(c), Some(b)) => Some((c - b).max(0.0)),
                (c, _) => c,
            },
            wall_ms,
            max_chain_len: s.max_chain_len,
        }
    }

    /// The Done card: the summary, then what this task spent and saved,
    /// and the files it changed, in a faint frame sized to its rows.
    fn task_card(&mut self, summary: &str, now: Instant) {
        let t = &self.theme;
        let g = t.glyphs;
        let s = self.task_stats(now);
        let w = self.usable();
        let muted = t.style(Role::Muted);
        let text = t.style(Role::Text);

        // The stat rows are units that wrap whole, three columns apart,
        // with the hanging indent each row wraps to. The frame fits the
        // widest row, up to the screen.
        let summary: Vec<Line> = sanitize(summary.trim())
            .lines()
            .map(|l| Line::styled(l.trim_end(), text))
            .collect();
        let mut rows: Vec<(Vec<Line>, usize)> = Vec::new();
        let baseline = s.turns + s.turns_saved;
        if baseline > 0 {
            let mut l = savings_bar(t, s.turns, s.turns_saved, 16);
            l.add("  ", Style::PLAIN);
            let mut calls = model_calls(s.turns);
            if s.turns_saved > 0 {
                calls.push_str(&format!(" instead of {baseline}"));
            }
            l.add(calls, text.bold());
            let mut units = vec![l];
            if s.turns_saved > 0 {
                units.push(Line::styled(
                    format!("{}% saved", (s.savings_ratio() * 100.0).round() as u32),
                    t.style(Role::Pass).bold(),
                ));
            }
            rows.push((units, 0));
        }
        let mut facts: Vec<String> = Vec::new();
        let plural = |n: u32| if n == 1 { "" } else { "s" };
        if s.chains > 0 {
            facts.push(format!(
                "{} chain{}, {} clean",
                s.chains,
                plural(s.chains),
                s.clean_chains
            ));
        }
        if s.steps_run > 0 {
            facts.push(format!("{} step{}", s.steps_run, plural(s.steps_run)));
        }
        let tokens = s.input_tokens + s.cached_input_tokens + s.output_tokens;
        if tokens > 0 {
            facts.push(format!("{} tokens", fmt_tokens(tokens)));
        }
        let (display, _, auth) = self.model_parts();
        let model: Vec<String> = [display, auth.clone()]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
        if !model.is_empty() {
            facts.push(sanitize(&model.join(", ")));
        }
        if let Some(c) = s.cost_usd.filter(|c| *c >= 0.0) {
            // A subscription isn't billed per token: say what the figure is.
            if auth == "subscription" {
                facts.push(format!("${c:.2} at API rates"));
            } else {
                facts.push(format!("${c:.2}"));
            }
        }
        if s.wall_ms > 0 {
            facts.push(fmt_duration(s.wall_ms));
        }
        if !facts.is_empty() {
            rows.push((facts.into_iter().map(|f| Line::styled(f, muted)).collect(), 0));
        }
        let changed: BTreeSet<&str> = self.changed.iter().map(|(_, _, p)| p.as_str()).collect();
        if !changed.is_empty() {
            let mut units: Vec<Line> = changed
                .iter()
                .map(|p| Line::styled(sanitize(p), text))
                .collect();
            let mut first = Line::styled("changed", muted).push("  ", Style::PLAIN);
            first.extend(units.remove(0));
            units.insert(0, first);
            rows.push((units, 9));
        }

        let natural = summary
            .iter()
            .map(Line::width)
            .chain(rows.iter().map(|(units, _)| {
                units.iter().map(Line::width).sum::<usize>() + 3 * (units.len() - 1)
            }))
            .max()
            .unwrap_or(0);
        let width = (natural + 4).max(24).min(w);
        let inner = frame::boxed_rows_inner_width(width);
        let mut body = Vec::new();
        for l in &summary {
            body.extend(wrap(l, inner, &Line::new(), &Line::new()));
        }
        if !body.is_empty() && !rows.is_empty() {
            body.push(Line::new());
        }
        for (units, hang) in rows {
            body.extend(pack(units, inner, hang, g.ellipsis));
        }
        let title = Line::styled(g.done, t.style(Role::Pass))
            .push(" ", Style::PLAIN)
            .push("Done", t.style(Role::Pass).bold());
        let lines = frame::boxed(t, width, t.style(Role::Faint), Some(title), &body);
        self.commit_block(lines);
    }

    // ------------------------------------------------------------------
    // Streaming text

    fn stream_text(&mut self, text: &str) {
        self.stream.chars += text.chars().count();
        if self.stream.mode == StreamMode::Json {
            return;
        }
        self.stream.partial.push_str(text);
        if self.stream.mode == StreamMode::Unknown {
            let head = self.stream.partial.trim_start();
            if head.is_empty() {
                return;
            }
            if head.starts_with('{') || head.starts_with('[') || head.starts_with("```json") {
                self.stream.mode = StreamMode::Json;
                self.stream.partial.clear();
                return;
            }
            if head.starts_with('`') && head.len() < 7 {
                return; // could still become ```json
            }
            self.stream.mode = StreamMode::Prose;
        }
        while let Some(nl) = self.stream.partial.find('\n') {
            let line: String = self.stream.partial.drain(..=nl).collect();
            let src = line.trim_end_matches(['\n', '\r']);
            if src.trim_start().starts_with("```json") {
                self.stream.mode = StreamMode::Json;
                self.stream.partial.clear();
                return;
            }
            self.stream.committed.push_str(&line);
            let w = self.prose_width();
            let rendered = markdown::render_line(src, &mut self.stream.md, &self.theme, w);
            let started = self.stream.started_block;
            if started {
                let lines = self.prose_lines(rendered, false);
                self.push_lines(lines);
            } else if !src.trim().is_empty() {
                self.stream.started_block = true;
                let lines = self.prose_lines(rendered, true);
                self.commit_block(lines);
            }
        }
    }

    /// Commit any half-line of prose left in the stream.
    fn flush_stream(&mut self) {
        if self.stream.mode != StreamMode::Prose {
            return;
        }
        let partial = std::mem::take(&mut self.stream.partial);
        if partial.trim().is_empty() {
            return;
        }
        self.stream.committed.push_str(&partial);
        let w = self.prose_width();
        let rendered = markdown::render_line(&partial, &mut self.stream.md, &self.theme, w);
        let started = std::mem::replace(&mut self.stream.started_block, true);
        let lines = self.prose_lines(rendered, !started);
        if started {
            self.push_lines(lines);
        } else {
            self.commit_block(lines);
        }
    }

    // ------------------------------------------------------------------
    // Input

    /// The CLI asked for input.
    pub fn request_input(&mut self, tx: oneshot::Sender<UserInput>) {
        self.busy_since = None;
        self.cancelling = false;
        if let Some(c) = &self.cancel {
            c.reset();
        }
        if self.quit {
            let _ = tx.send(UserInput::Command(UiCommand::Quit));
            return;
        }
        if let Some(next) = self.queued.pop_front() {
            self.deliver_now(next, tx);
        } else {
            self.waiter = Some(tx);
        }
    }

    fn deliver_now(&mut self, input: UserInput, tx: oneshot::Sender<UserInput>) {
        if let UserInput::Text(t) = &input {
            let now = Instant::now();
            self.echo_user(t);
            self.busy_since = Some(now);
            self.begin_task(now);
        }
        if tx.send(input).is_err() {
            self.busy_since = None;
        }
    }

    fn deliver(&mut self, input: UserInput) {
        match self.waiter.take() {
            Some(tx) => self.deliver_now(input, tx),
            None => self.queued.push_back(input),
        }
    }

    pub fn request_approval(
        &mut self,
        chain_id: &str,
        chain: &Chain,
        reason: &str,
        effects: &[SideEffect],
        tx: oneshot::Sender<bool>,
        auto: Option<(Duration, char)>,
    ) {
        if let Some(c) = self.chain.as_mut().filter(|c| c.id == chain_id) {
            c.set_effects(effects);
            c.show_effects = true;
        }
        let count = |k: SideEffect| effects.iter().filter(|e| **e == k).count();
        let (rev, comp, irr) = (
            count(SideEffect::Reversible),
            count(SideEffect::Compensable),
            count(SideEffect::Irreversible),
        );
        let mut detail = Vec::new();
        let plural = |n: usize, one: &str, many: &str| {
            if n == 1 {
                one.to_owned()
            } else {
                format!("{n} {many}")
            }
        };
        if rev > 0 {
            detail.push((
                format!(
                    "{} files, checkpointed first",
                    plural(rev, "1 step changes", "steps change")
                ),
                Role::Rewind,
            ));
        }
        if comp > 0 {
            detail.push((
                format!("{} cannot be checkpointed", plural(comp, "1 step", "steps")),
                Role::Warn,
            ));
        }
        if irr > 0 {
            let ids: Vec<String> = chain
                .steps
                .iter()
                .zip(effects)
                .filter(|(_, e)| **e == SideEffect::Irreversible)
                .map(|(s, _)| s.id.clone())
                .collect();
            detail.push((
                format!(
                    "{} irreversible ({})",
                    plural(irr, "1 step is", "steps are"),
                    ids.join(", ")
                ),
                Role::Surprise,
            ));
        }
        let now = Instant::now();
        // `a` moves ask up to auto; from auto the next step is bypass,
        // which has its own confirm.
        let choices = if self.mode() == PermissionMode::AskMutating {
            vec!['y', 'a', 'n']
        } else {
            vec!['y', 'n']
        };
        self.approval = Some(Approval {
            chain_id: chain_id.to_owned(),
            summary: detail,
            reason: sanitize(reason),
            choices,
            sel: 0,
            tx: Some(tx),
            auto: auto.map(|(d, c)| (now + d, c)),
            chosen: None,
            opened: now,
        });
    }

    /// Open an arrow-key menu. Resolves the sender with the chosen index, or
    /// `None` if cancelled.
    pub fn open_picker(
        &mut self,
        title: &str,
        items: Vec<PickItem>,
        tx: oneshot::Sender<Option<usize>>,
    ) {
        if items.is_empty() {
            let _ = tx.send(None);
            return;
        }
        self.picker = Some(Picker {
            title: title.to_owned(),
            items,
            sel: 0,
            tx: Some(tx),
            modes: false,
        });
    }

    /// Open a single-line prompt. `mask` hides the typed characters.
    pub fn open_prompt(&mut self, label: &str, mask: bool, tx: oneshot::Sender<Option<String>>) {
        self.prompt = Some(Prompt { label: label.to_owned(), mask, buf: String::new(), tx: Some(tx) });
    }

    fn picker_key(&mut self, key: KeyCode, now: Instant) {
        let Some(p) = &mut self.picker else { return };
        let n = p.items.len();
        match key {
            KeyCode::Up | KeyCode::Char('k') => p.sel = (p.sel + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') => p.sel = (p.sel + 1) % n,
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i < n {
                    self.resolve_picker(Some(i), now);
                }
            }
            KeyCode::Enter => {
                let sel = p.sel;
                self.resolve_picker(Some(sel), now);
            }
            KeyCode::Esc => self.resolve_picker(None, now),
            _ => {}
        }
    }

    fn resolve_picker(&mut self, choice: Option<usize>, now: Instant) {
        let Some(mut p) = self.picker.take() else { return };
        if p.modes {
            if let Some(m) = choice.and_then(|i| MODES.get(i)) {
                self.request_mode(*m, now);
            }
        } else if let Some(tx) = p.tx.take() {
            let _ = tx.send(choice);
        }
    }

    fn prompt_key(&mut self, key: KeyCode) {
        let Some(p) = &mut self.prompt else { return };
        match key {
            KeyCode::Char(c) => p.buf.push(c),
            KeyCode::Backspace => {
                p.buf.pop();
            }
            KeyCode::Enter => {
                let v = p.buf.clone();
                self.resolve_prompt(Some(v));
            }
            KeyCode::Esc => self.resolve_prompt(None),
            _ => {}
        }
    }

    fn resolve_prompt(&mut self, value: Option<String>) {
        if let Some(mut p) = self.prompt.take()
            && let Some(tx) = p.tx.take()
        {
            let _ = tx.send(value.filter(|s| !s.is_empty()));
        }
    }

    /// Answer with `key` if the prompt offers it: `y` and `a` run the
    /// chain, `n` declines, and `a` also switches the session to auto.
    fn answer_approval(&mut self, key: char, now: Instant) {
        let Some(a) = &mut self.approval else { return };
        if a.chosen.is_some() {
            return;
        }
        let key = key.to_ascii_lowercase();
        let Some(i) = a.choices.iter().position(|c| *c == key) else {
            return;
        };
        if let Some(tx) = a.tx.take() {
            let _ = tx.send(key != 'n');
        }
        a.sel = i;
        a.chosen = Some((key, now));
        let id = a.chain_id.clone();
        if let Some(c) = self.chain.as_mut().filter(|c| c.id == id) {
            c.show_effects = false;
        }
        // `a` only raises ask to auto: a mode switched since the prompt
        // opened (e.g. to bypass) is kept.
        if key == 'a' && self.mode() == PermissionMode::AskMutating {
            self.set_mode(PermissionMode::AskIrreversible, now);
        }
    }

    fn approval_key(&mut self, key: KeyCode, now: Instant) {
        let Some(a) = &mut self.approval else { return };
        if a.chosen.is_some() {
            return;
        }
        let n = a.choices.len();
        let fresh = now.saturating_duration_since(a.opened) < ANSWER_GRACE;
        match key {
            KeyCode::Up => a.sel = (a.sel + n - 1) % n,
            KeyCode::Down => a.sel = (a.sel + 1) % n,
            KeyCode::Esc => self.answer_approval('n', now),
            _ if fresh => {}
            KeyCode::Char(c) => self.answer_approval(c, now),
            KeyCode::Enter => {
                let k = a.choices[a.sel];
                self.answer_approval(k, now);
            }
            _ => {}
        }
    }

    /// Advance timers: auto-answers, flashes, hints.
    pub fn tick(&mut self, now: Instant) {
        if let Some((at, key)) = self.approval.as_ref().and_then(|a| a.auto)
            && now >= at
            && self.approval.as_ref().is_some_and(|a| a.chosen.is_none())
        {
            self.answer_approval(key, now);
        }
        if self
            .approval
            .as_ref()
            .and_then(|a| a.chosen)
            .is_some_and(|(_, t)| now.duration_since(t) > Duration::from_millis(350))
        {
            self.approval = None;
        }
        if self.hint.as_ref().is_some_and(|(_, _, t)| now >= *t) {
            self.hint = None;
        }
        if self.mode_hint.is_some_and(|(_, t)| now >= t) {
            self.mode_hint = None;
        }
    }

    pub fn on_paste(&mut self, s: &str) {
        if self.approval.is_none() && self.confirm.is_none() {
            self.editor.insert_str(s);
            self.completion_sel = 0;
        }
    }

    /// Plain (non-interactive) mode: a whole line from stdin.
    pub fn on_line(&mut self, line: &str, now: Instant) {
        // The bypass confirm takes only a whole `y` or `yes`. Anything else
        // stays and is used up, except a `/command`, which then runs: a
        // reply like "ok" must not become a task.
        if let Some(c) = &self.confirm {
            let from = c.from;
            let answer = line.trim().to_ascii_lowercase();
            let yes = matches!(answer.as_str(), "y" | "yes");
            self.answer_confirm(yes, now);
            if yes {
                self.notice(NoticeLevel::Info, "Switched to bypass until this session ends.");
                return;
            }
            self.notice(NoticeLevel::Info, &format!("Stayed in {}.", from.ui_name()));
            if !line.trim_start().starts_with('/') {
                return;
            }
        }
        if self.approval.is_some() {
            if let Some(c) = line.trim().chars().next() {
                self.answer_approval(c, now);
            }
            return;
        }
        self.editor.set_text(line);
        self.submit(now);
    }

    pub fn demo_type(&mut self, c: char) {
        self.editor.insert_char(c);
    }

    /// Demo: submit what was typed as if the user pressed Enter.
    pub fn demo_submit(&mut self) {
        let t = self.editor.submit();
        let now = Instant::now();
        self.echo_user(&t);
        self.busy_since = Some(now);
        self.begin_task(now);
    }

    pub fn on_key(&mut self, key: KeyEvent, burst: bool, now: Instant) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        if ctrl && matches!(key.code, KeyCode::Char('c')) {
            self.ctrl_c(now);
            return;
        }
        // A single-line prompt (e.g. an API key) swallows typing; a menu takes
        // arrow keys. Both sit in front of everything else.
        if self.prompt.is_some() {
            self.prompt_key(key.code);
            return;
        }
        // Keys in a burst are a paste (Windows consoles have no bracketed
        // paste): they never answer a menu, confirm or approval.
        if self.picker.is_some() {
            if !burst {
                self.picker_key(key.code, now);
            }
            return;
        }
        if self.confirm.is_some() {
            if !burst {
                self.confirm_key(key.code, now);
            }
            return;
        }
        // shift+tab cycles the mode, even while an approval waits: the
        // pending prompt keeps its choices and is not answered by it.
        if key.code == KeyCode::BackTab {
            self.request_mode(self.mode().next(), now);
            return;
        }
        if self.approval.is_some() {
            if !burst {
                self.approval_key(key.code, now);
            }
            return;
        }
        let (comp_start, completions) = self.completion_state();
        // The `/word` is the whole input, so Enter may run it.
        let whole = comp_start == 0 && self.editor.cursor() == self.editor.text().len();
        match key.code {
            KeyCode::Esc => {
                if !completions.is_empty() && !self.editor.is_empty() {
                    if whole {
                        self.editor.clear();
                    } else {
                        self.completion_hidden = true;
                        return;
                    }
                } else if self.is_busy() {
                    self.cancel_task();
                }
            }
            KeyCode::Enter if shift || alt || burst => self.editor.insert_char('\n'),
            KeyCode::Char('j') if ctrl => self.editor.insert_char('\n'),
            KeyCode::Enter => {
                let picked = completions.get(self.completion_sel.min(completions.len().saturating_sub(1)));
                if self.editor.text().ends_with('\\') {
                    self.editor.backspace();
                    self.editor.insert_char('\n');
                } else if let Some(spec) = picked.filter(|_| !whole) {
                    self.accept_completion(comp_start, &spec.name);
                } else if let Some(spec) = picked {
                    let typed = self.editor.text().trim_start_matches('/');
                    if typed != spec.name && !spec.args.is_empty() && !spec.args.starts_with('[') {
                        self.editor.set_text(&format!("/{} ", spec.name));
                    } else {
                        self.editor.set_text(&format!("/{}", spec.name));
                        self.submit(now);
                    }
                } else {
                    self.submit(now);
                }
            }
            KeyCode::Tab => {
                if let Some(spec) =
                    completions.get(self.completion_sel.min(completions.len().saturating_sub(1)))
                {
                    if whole {
                        let suffix = if spec.args.is_empty() { "" } else { " " };
                        self.editor.set_text(&format!("/{}{suffix}", spec.name));
                    } else {
                        self.accept_completion(comp_start, &spec.name);
                    }
                }
            }
            KeyCode::Up if completions.len() > 1 => {
                self.completion_sel = self
                    .completion_sel
                    .checked_sub(1)
                    .unwrap_or(completions.len() - 1);
                return;
            }
            KeyCode::Down if completions.len() > 1 => {
                self.completion_sel = (self.completion_sel + 1) % completions.len();
                return;
            }
            KeyCode::Up => self.editor.up(),
            KeyCode::Down => self.editor.down(),
            KeyCode::Left if ctrl || alt => self.editor.word_left(),
            KeyCode::Right if ctrl || alt => self.editor.word_right(),
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Home => self.editor.home(),
            KeyCode::End => self.editor.end(),
            KeyCode::Backspace if ctrl || alt => self.editor.delete_word_back(),
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Char('a') if ctrl => self.editor.home(),
            KeyCode::Char('e') if ctrl => self.editor.end(),
            KeyCode::Char('u') if ctrl => self.editor.kill_to_start(),
            KeyCode::Char('k') if ctrl => self.editor.kill_to_end(),
            KeyCode::Char('w') if ctrl => self.editor.delete_word_back(),
            KeyCode::Char('h') if ctrl => self.editor.backspace(),
            KeyCode::Char('d') if ctrl => {
                if self.editor.is_empty() && !self.is_busy() {
                    self.request_quit();
                } else {
                    self.editor.delete();
                }
            }
            KeyCode::Char('?') if !ctrl && !alt && !burst && self.editor.is_empty() => {
                self.show_keys()
            }
            KeyCode::Char(c) if !ctrl => self.editor.insert_char(c),
            _ => {}
        }
        self.completion_sel = 0;
        self.completion_hidden = false;
    }

    /// Put `/name` in place of the `/word` that starts at byte `start`,
    /// keeping the rest of the message.
    fn accept_completion(&mut self, start: usize, name: &str) {
        let at = self.editor.cursor();
        let spaced = self.editor.text()[at..].starts_with(char::is_whitespace);
        let with = if spaced { format!("/{name}") } else { format!("/{name} ") };
        self.editor.replace_before_cursor(start, &with);
    }

    fn ctrl_c(&mut self, now: Instant) {
        let double = self
            .ctrl_c_at
            .is_some_and(|t| now.duration_since(t) < DOUBLE_PRESS);
        self.ctrl_c_at = Some(now);
        if double {
            self.request_quit();
            return;
        }
        if self.prompt.is_some() {
            self.resolve_prompt(None);
        } else if self.picker.is_some() {
            self.resolve_picker(None, now);
        } else if self.confirm.is_some() {
            self.answer_confirm(false, now);
        } else if self.approval.is_some() {
            self.answer_approval('n', now);
        } else if !self.editor.is_empty() {
            self.editor.clear();
        } else if self.is_busy() {
            self.cancel_task();
        }
        self.hint = Some((
            "Press Ctrl-C again to quit".into(),
            Role::Warn,
            now + DOUBLE_PRESS,
        ));
    }

    fn cancel_task(&mut self) {
        if let Some(c) = &self.cancel {
            c.cancel();
        }
        self.cancelling = true;
        self.queued.clear();
    }

    fn request_quit(&mut self) {
        self.quit = true;
        if self.is_busy() {
            self.cancel_task();
        }
        if let Some(a) = &mut self.approval
            && let Some(tx) = a.tx.take()
        {
            let _ = tx.send(false);
        }
        self.approval = None;
        if let Some(tx) = self.waiter.take() {
            let _ = tx.send(UserInput::Command(UiCommand::Quit));
        }
    }

    fn submit(&mut self, now: Instant) {
        let text = self.editor.text().to_owned();
        if text.trim().is_empty() {
            return;
        }
        if text.trim_start().starts_with('/') && !text.trim_start().starts_with("//") {
            match commands::parse(&text, &self.extensions) {
                Ok(UiCommand::Help) => {
                    self.editor.submit();
                    self.help();
                }
                Ok(UiCommand::Quit) => {
                    self.editor.submit();
                    self.request_quit();
                }
                Ok(UiCommand::Mode(arg)) => match arg.as_deref() {
                    // Plain mode has no live region to draw the picker in.
                    None if self.opts.plain => {
                        self.editor.submit();
                        self.list_modes();
                    }
                    None => {
                        self.editor.submit();
                        self.open_mode_picker();
                    }
                    Some(name) => match PermissionMode::from_ui_name(&name.to_ascii_lowercase()) {
                        Some(m) => {
                            self.editor.submit();
                            self.request_mode(m, now);
                            if self.opts.plain && self.mode() == m {
                                let msg = format!("mode {}: {}", m.ui_name(), m.description());
                                self.notice(NoticeLevel::Info, &msg);
                            }
                        }
                        None => {
                            let msg = format!("Unknown mode {name}: use ask, auto or bypass");
                            self.hint = Some((msg, Role::Warn, now + Duration::from_secs(4)));
                        }
                    },
                },
                Ok(cmd) => {
                    self.editor.submit();
                    self.deliver(UserInput::Command(cmd));
                }
                Err(msg) => {
                    self.hint = Some((msg, Role::Warn, now + Duration::from_secs(4)));
                }
            }
            return;
        }
        let text = self.editor.submit();
        self.deliver(UserInput::Text(text));
    }

    fn completions(&self) -> Vec<CommandSpec> {
        self.completion_state().1
    }

    /// Where the `/word` at the cursor starts, and the commands it may
    /// complete to (none once Esc closed the palette).
    fn completion_state(&self) -> (usize, Vec<CommandSpec>) {
        if self.completion_hidden {
            return (0, Vec::new());
        }
        let mut all = commands::builtins();
        all.extend(self.extensions.iter().cloned());
        let (start, hits) = commands::complete_at(self.editor.text(), self.editor.cursor(), &all);
        (start, hits.into_iter().cloned().collect())
    }

    // ------------------------------------------------------------------
    // Live region

    /// Lay out the live region. Returns lines and the cursor position.
    ///
    /// Top to bottom: the upper part (streamed prose, the running chain,
    /// the thinking stream), the activity line, queued input, the input box
    /// (or the prompt that replaces it), completions and the status rows.
    /// On a short screen the upper part gives way first, then queued
    /// input, completions, status row 2 and the activity line; the input
    /// box and status row 1 go last.
    pub fn render_live(&self, now: Instant) -> (Vec<Line>, Option<(usize, usize)>) {
        let t = &self.theme;
        let g = t.glyphs;
        let w = self.usable();
        let frame = self.frame_no(now);

        // Upper part: what is happening.
        let mut upper: Vec<Line> = Vec::new();
        if self.stream.mode == StreamMode::Prose && !self.stream.partial.trim().is_empty() {
            let mut md = self.stream.md.clone();
            let rendered =
                markdown::render_line(&self.stream.partial, &mut md, t, self.prose_width());
            upper.extend(self.prose_lines(rendered, !self.stream.started_block));
        }
        if let Some(c) = &self.chain {
            let opts = RailOpts {
                predicates: self.opts.show_predicates,
                tail_lines: self.opts.live_output_lines,
                frame,
            };
            if !upper.is_empty() {
                upper.push(Line::new());
            }
            upper.extend(c.render(t, w, now, opts));
        }
        if self.thinking.is_some()
            && self.opts.show_thinking
            && !self.thinking_text.trim().is_empty()
        {
            if !upper.is_empty() {
                upper.push(Line::new());
            }
            let text: String = self
                .thinking_text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let st = t.style(Role::Muted).italic();
            let wrapped = wrap_text(&text, st, w, &indent(4), &indent(4));
            let skip = wrapped.len().saturating_sub(2);
            upper.extend(wrapped.into_iter().skip(skip));
        }
        if !upper.is_empty() {
            upper.push(Line::new());
        }
        if !self.last_commit_blank {
            upper.insert(0, Line::new());
        }

        // Lower part, anchored to the bottom. `keep` parts never give way;
        // the others go in rank order, lowest first.
        let mut parts: Vec<LivePart> = Vec::new();
        if let Some(l) = self.activity_line(w, now) {
            parts.push(LivePart::new(4, vec![l]));
        }
        let queued: Vec<Line> = self
            .queued
            .iter()
            .map(|q| {
                let text = match q {
                    UserInput::Text(s) => s.lines().next().unwrap_or("").to_owned(),
                    UserInput::Command(c) => format!("{c:?}"),
                };
                indent(2).push("queued  ", t.style(Role::Muted)).push(
                    truncate_str(&text, w.saturating_sub(12), g.ellipsis),
                    t.style(Role::Text),
                )
            })
            .collect();
        parts.push(LivePart::new(1, queued));

        let mode = self.mode();
        let mut status_hint: Option<Line> = None;
        let mut hide_status = false;
        let updown = format!("{} {}", g.up, g.down);
        if let Some(p) = &self.prompt {
            let (rows, cur) = self.render_prompt(p, w);
            parts.push(LivePart::keep(rows, Some(cur)));
            status_hint = Some(status::message_row(
                t,
                w,
                "enter to confirm · esc to cancel",
                Role::Muted,
            ));
        } else if let Some(p) = &self.picker {
            parts.push(LivePart::keep(self.render_picker(p, w), None));
            status_hint = Some(status::key_hint(
                t,
                w,
                &[(&updown, "choose"), ("enter", "select")],
                ("esc", "close"),
            ));
            hide_status = true;
        } else if let Some(c) = &self.confirm {
            parts.push(self.render_confirm(c, w, now));
            let esc = format!("esc stays in {}", c.from.ui_name());
            status_hint = Some(status::choice_hint(t, w, &['y', 'n'], &esc));
        } else if let Some(a) = &self.approval {
            parts.push(self.render_approval(a, w, now));
            status_hint = Some(status::choice_hint(t, w, &a.choices, "esc declines"));
        } else {
            let (rows, cur) = self.input_box(w);
            parts.push(LivePart::keep(rows, Some(cur)));
            let palette = self.completion_rows(w);
            if !palette.is_empty() {
                // The slash palette takes the place of the status rows.
                status_hint = Some(status::key_hint(
                    t,
                    w,
                    &[(&updown, "choose"), ("tab", "complete"), ("enter", "run")],
                    ("esc", "close"),
                ));
                hide_status = true;
            }
            parts.push(LivePart::new(2, palette));
        }
        if let Some((msg, role, _)) = &self.hint {
            status_hint = Some(status::message_row(t, w, msg, *role));
        } else if status_hint.is_none()
            && let Some((m, _)) = self.mode_hint
        {
            status_hint = Some(status::mode_hint(t, w, m));
        }

        if !hide_status
            && let Some(list) = &self.background
        {
            let labels = list();
            if !labels.is_empty() {
                parts.push(LivePart::new(2, vec![status::background_row(t, w, &labels)]));
            }
        }
        let info = self.status_info();
        if hide_status {
            if let Some(row) = status_hint {
                parts.push(LivePart::new(3, vec![row]));
            }
        } else if self.width < status::FOLD_BELOW {
            let started = self.ledger_started();
            parts.push(LivePart::keep(
                vec![status::status_folded(
                    t,
                    w,
                    &info,
                    &self.stats,
                    mode,
                    started,
                )],
                None,
            ));
            if let Some(row) = status_hint {
                parts.push(LivePart::new(3, vec![row]));
            }
        } else {
            parts.push(LivePart::keep(
                vec![status::status_row_1(t, w, &info, mode)],
                None,
            ));
            let row_2 = match status_hint {
                Some(row) => row,
                None => status::status_row_2_with(
                    t,
                    w,
                    &self.stats,
                    self.cap,
                    self.ctx_pct(),
                    &self.usage_limits,
                    self.ledger_started(),
                ),
            };
            parts.push(LivePart::new(3, vec![row_2]));
        }

        // Fit to the screen: drop whole parts by rank, then shrink a framed
        // prompt to its title and choices, then cut what is left from the
        // top so the bottom rows survive.
        let max = self.height.saturating_sub(1).max(1);
        let total = |parts: &[LivePart]| parts.iter().map(|p| p.lines.len()).sum::<usize>();
        while total(&parts) > max {
            let Some(i) = parts
                .iter()
                .enumerate()
                .filter(|(_, p)| p.rank > 0 && !p.lines.is_empty())
                .min_by_key(|(_, p)| p.rank)
                .map(|(i, _)| i)
            else {
                break;
            };
            parts.remove(i);
        }
        while total(&parts) > max {
            let Some(p) = parts.iter_mut().find(|p| !p.shrink.is_empty()) else {
                break;
            };
            p.lines = p.shrink.remove(0);
        }
        let mut lower: Vec<Line> = Vec::new();
        let mut cursor = None;
        for p in parts {
            if let Some((r, c)) = p.cursor {
                cursor = Some((lower.len() + r, c));
            }
            lower.extend(p.lines);
        }
        if lower.len() > max {
            let cut = lower.len() - max;
            lower.drain(..cut);
            cursor = cursor.filter(|(r, _)| *r >= cut).map(|(r, c)| (r - cut, c));
        }

        // The upper part gives way first, from the top.
        let room = max.saturating_sub(lower.len());
        if upper.len() > room {
            let cut = upper.len() - room + 1;
            let hidden = cut;
            upper.drain(..cut.min(upper.len()));
            if room > 0 {
                upper.insert(
                    0,
                    indent(2).push(
                        format!("{} {hidden} more lines above", g.up),
                        t.style(Role::Muted),
                    ),
                );
            }
            upper.truncate(room);
        }
        let offset = upper.len();
        upper.extend(lower);
        (upper, cursor.map(|(r, c)| (r + offset, c)))
    }

    /// One line above the input saying what runs, for how long, and how to
    /// stop it: `● Running c2  step 3 of 5   12.4s … esc to interrupt`.
    fn activity_line(&self, w: usize, now: Instant) -> Option<Line> {
        if self.approval.is_some()
            || self.confirm.is_some()
            || self.picker.is_some()
            || self.prompt.is_some()
        {
            return None;
        }
        let t = &self.theme;
        let elapsed = |since: Instant| fmt_duration(now.duration_since(since).as_millis() as u64);
        let (glyph, coal) = t.coal(self.frame_no(now));
        let mut l = indent(2).push(glyph, coal).push(" ", Style::PLAIN);
        if self.cancelling {
            l.add("cancelling", t.style(Role::Warn));
            if let Some(since) = self.busy_since {
                l.add(format!("   {}", elapsed(since)), t.style(Role::Muted));
            }
            return Some(l.truncate(w, t.glyphs.ellipsis));
        }
        if let Some((turn, since)) = self.thinking {
            let label = if self.stream.mode == StreamMode::Json {
                "writing a chain"
            } else {
                "thinking"
            };
            l.add(label, t.style(Role::Text).bold());
            l.add(format!("  turn {turn}"), t.style(Role::Muted));
            if self.stream.mode == StreamMode::Json && self.stream.chars > 0 {
                l.add(
                    format!("  {} chars", fmt_tokens(self.stream.chars as u64)),
                    t.style(Role::Muted),
                );
            }
            l.add(format!("   {}", elapsed(since)), t.style(Role::Muted));
        } else if let Some(c) = self.chain.as_ref().filter(|c| !c.is_finished()) {
            l.add(format!("Running {}", c.id), t.style(Role::Text).bold());
            if let Some(i) = c.steps.iter().position(|s| s.state == StepState::Running) {
                l.add(
                    format!("  step {} of {}", i + 1, c.steps.len()),
                    t.style(Role::Text),
                );
            }
            let since = self.busy_since.unwrap_or(c.started);
            l.add(format!("   {}", elapsed(since)), t.style(Role::Muted));
        } else {
            let since = self.busy_since?;
            l.add("working", t.style(Role::Text).bold());
            l.add(format!("   {}", elapsed(since)), t.style(Role::Muted));
        }
        if self.is_busy() {
            let hint = "esc to interrupt";
            let hw = str_width(hint);
            if l.width() + 3 + hw <= w {
                l.pad_to(w - hw);
                l.add(hint, t.style(Role::Muted));
            }
        }
        Some(l.truncate(w, t.glyphs.ellipsis))
    }

    /// The rounded input frame with the editor inside. In bypass the frame
    /// turns flare and says so in its title. Returns the rows and the
    /// cursor within them.
    fn input_box(&self, w: usize) -> (Vec<Line>, (usize, usize)) {
        let t = &self.theme;
        let bypass = self.mode() == PermissionMode::Autonomous;
        let (border, title) = if bypass {
            let st = t.style(Role::Surprise);
            let title =
                Line::styled("! bypass", st.bold()).push(" runs everything without asking", st);
            (st, Some(title))
        } else {
            (t.style(Role::Faint), None)
        };
        let (placeholder, prompt_style) = if self.is_busy() {
            (BUSY_PLACEHOLDER, t.style(Role::Muted))
        } else {
            (PLACEHOLDER, t.style(Role::Accent).bold())
        };
        let inner = frame::boxed_rows_inner_width(w);
        let (rows, (cr, cc)) = self.editor.render_box(t, inner, placeholder, prompt_style);
        let framed = frame::boxed(t, w, border, title, &rows);
        // One row for the top border, two columns for `│ `.
        (framed, (cr + 1, (cc + 2).min(w.saturating_sub(1))))
    }

    /// The slash palette under the input box: `› /model [provider:model]`
    /// and what it does, the selected row in the accent color and bold.
    fn completion_rows(&self, w: usize) -> Vec<Line> {
        let t = &self.theme;
        let g = t.glyphs;
        let comps = self.completions();
        let mut out = Vec::new();
        if comps.is_empty() {
            return out;
        }
        let sel = self.completion_sel.min(comps.len() - 1);
        let name_w = comps
            .iter()
            .map(|c| {
                let args = if c.args.is_empty() {
                    0
                } else {
                    1 + str_width(&c.args)
                };
                1 + str_width(&c.name) + args
            })
            .max()
            .unwrap_or(8);
        // Scroll so the selection stays in view.
        let first = (sel + 1).saturating_sub(PALETTE_ROWS);
        for (i, c) in comps.iter().enumerate().skip(first).take(PALETTE_ROWS) {
            let picked = i == sel;
            let mut l = indent(2);
            if picked {
                l.add(g.select, t.style(Role::Accent));
                l.add(" ", Style::PLAIN);
            } else {
                l.add("  ", Style::PLAIN);
            }
            let name_style = if picked {
                t.style(Role::Accent).bold()
            } else {
                t.style(Role::Text)
            };
            l.add(format!("/{}", c.name), name_style);
            if !c.args.is_empty() {
                l.add(" ", Style::PLAIN);
                l.add(c.args.clone(), t.style(Role::Muted));
            }
            l.pad_to(4 + name_w + 3);
            let about_style = if picked {
                t.style(Role::Text).bold()
            } else {
                t.style(Role::Muted)
            };
            l.add(c.about.clone(), about_style);
            out.push(l.truncate(w, g.ellipsis));
        }
        out
    }

    /// Session info for the status rows, falling back to the raw model spec
    /// and the `SessionStarted` cwd until the CLI sends a [`SessionInfo`].
    fn status_info(&self) -> SessionInfo {
        let mut info = SessionInfo {
            model_display: self.info.model_display.clone(),
            route: self.info.route.clone(),
            cwd: self.info.cwd.clone(),
            branch: self.info.branch.clone(),
            ..SessionInfo::default()
        };
        if info.model_display.is_empty() {
            info.model_display = self.model.clone();
            info.route.clear();
        }
        if info.cwd.is_empty() {
            info.cwd = self.cwd.clone();
        }
        info
    }

    /// Status row 2 shows the ledger once a task has been sent.
    fn ledger_started(&self) -> bool {
        self.task_started || self.stats.turns > 0
    }

    /// How full the context window was on the last model call.
    fn ctx_pct(&self) -> Option<u32> {
        let window = self.info.context_window.filter(|w| *w > 0)?;
        if self.last_input_tokens == 0 {
            return None;
        }
        Some(((self.last_input_tokens as f64 / window as f64) * 100.0).round() as u32)
    }

    /// The approval frame in the accent color: `Run chain c2?`, the summary, then
    /// the choices.
    fn render_approval(&self, a: &Approval, w: usize, now: Instant) -> LivePart {
        let t = &self.theme;
        let inner = frame::boxed_rows_inner_width(w);
        let mut text = Vec::new();
        if !a.summary.is_empty() {
            let mut l = Line::new();
            for (i, (d, role)) in a.summary.iter().enumerate() {
                if i > 0 {
                    l.add("  ", Style::PLAIN);
                }
                l.add(d.clone(), t.style(*role));
            }
            text.extend(wrap(&l, inner, &Line::new(), &Line::new()));
        }
        if !a.reason.is_empty() {
            text.extend(wrap_text(
                &a.reason,
                t.style(Role::Muted),
                inner,
                &Line::new(),
                &Line::new(),
            ));
        }
        let choices: Vec<(char, String)> = a
            .choices
            .iter()
            .map(|k| (*k, approval_label(*k).to_owned()))
            .collect();
        let title = Line::styled(
            format!("Run chain {}?", a.chain_id),
            t.style(Role::Accent).bold(),
        );
        let border = t.style(Role::Accent);
        self.choice_frame(w, border, title, text, &choices, a.sel, a.chosen, now)
    }

    /// The confirm before the first switch into bypass, in flare.
    fn render_confirm(&self, c: &BypassConfirm, w: usize, now: Instant) -> LivePart {
        let t = &self.theme;
        let flare = t.style(Role::Surprise);
        let (text, code) = (t.style(Role::Text), t.style(Role::Code));
        let body = Line::styled(
            "Proneia will run every chain without asking, including steps that cannot be undone: ",
            text,
        )
        .push("git push", code)
        .push(", deploys, ", text)
        .push("kubectl", code)
        .push(", anything matched by ", text)
        .push("safety.irreversible", code)
        .push(
            ". File edits are still checkpointed. Meant for a sandbox or a throwaway branch.",
            text,
        );
        let inner = frame::boxed_rows_inner_width(w);
        let rows = wrap(&body, inner, &Line::new(), &Line::new());
        let choices = [
            ('n', format!("Stay in {}", c.from.ui_name())),
            ('y', "Bypass until this session ends".to_owned()),
        ];
        let title = Line::styled("! Switch to bypass?", flare.bold());
        self.choice_frame(w, flare, title, rows, &choices, c.sel, None, now)
    }

    /// A rounded frame holding `text`, a blank row and one row per choice
    /// (`› y  Run it`). On a short screen the text rows give way from the
    /// bottom, so the title and the choices stay.
    #[allow(clippy::too_many_arguments)]
    fn choice_frame(
        &self,
        w: usize,
        border: Style,
        title: Line,
        text: Vec<Line>,
        choices: &[(char, String)],
        sel: usize,
        chosen: Option<(char, Instant)>,
        now: Instant,
    ) -> LivePart {
        let t = &self.theme;
        let rows: Vec<Line> = choices
            .iter()
            .enumerate()
            .map(|(i, (k, label))| {
                let picked = i == sel;
                let flash = chosen.is_some_and(|(c, at)| {
                    c == *k && now.duration_since(at) < Duration::from_millis(350)
                });
                let key_style = if flash {
                    t.style(Role::PassFlash)
                } else if chosen.is_some_and(|(c, _)| c == *k) {
                    t.style(Role::Pass).bold()
                } else {
                    t.style(Role::Accent).bold()
                };
                let mark = if picked { t.glyphs.select } else { " " };
                Line::styled(mark, t.style(Role::Accent))
                    .push(" ", Style::PLAIN)
                    .push(k.to_string(), key_style)
                    .push("  ", Style::PLAIN)
                    .push(
                        label.clone(),
                        if picked {
                            t.style(Role::Text).bold()
                        } else {
                            t.style(Role::Text)
                        },
                    )
            })
            .collect();
        let build = |keep: usize| {
            let mut body: Vec<Line> = text[..keep].to_vec();
            if keep > 0 {
                body.push(Line::new());
            }
            body.extend(rows.iter().cloned());
            frame::boxed(t, w, border, Some(title.clone()), &body)
        };
        let n = text.len();
        LivePart {
            rank: 0,
            lines: build(n),
            cursor: None,
            shrink: (0..n).rev().map(build).collect(),
        }
    }

    /// A picker in place of the input box: its title, then one row per
    /// item with the label, the extra columns aligned across rows, and the
    /// hint.
    fn render_picker(&self, p: &Picker, w: usize) -> Vec<Line> {
        let t = &self.theme;
        let g = t.glyphs;
        let mut out = vec![indent(2).push(sanitize(&p.title), t.style(Role::Text).bold())];
        let label_w = p.items.iter().map(|i| str_width(&i.label)).max().unwrap_or(0);
        let ncols = p.items.iter().map(|i| i.columns.len()).max().unwrap_or(0);
        let col_w: Vec<usize> = (0..ncols)
            .map(|j| {
                p.items
                    .iter()
                    .filter_map(|i| i.columns.get(j))
                    .map(|c| str_width(c))
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let cell_style = |s: &str| {
            if s == "current" {
                t.style(Role::Pass)
            } else {
                t.style(Role::Muted)
            }
        };
        for (i, item) in p.items.iter().enumerate() {
            let picked = i == p.sel;
            let mut l = indent(2);
            if picked {
                l.add(g.select, t.style(Role::Accent));
                l.add(" ", Style::PLAIN);
            } else {
                l.add("  ", Style::PLAIN);
            }
            let label_style = if picked {
                t.style(Role::Accent).bold()
            } else {
                t.style(Role::Text)
            };
            l.add(sanitize(&item.label), label_style);
            let mut at = 4 + label_w;
            for (j, cw) in col_w.iter().enumerate() {
                if let Some(c) = item.columns.get(j).filter(|c| !c.is_empty()) {
                    l.pad_to(at + PICK_GAP);
                    l.add(sanitize(c), cell_style(c));
                }
                at += PICK_GAP + cw;
            }
            if !item.hint.is_empty() {
                l.pad_to(at + PICK_GAP);
                l.add(sanitize(&item.hint), cell_style(&item.hint));
            }
            out.push(l.truncate(w, g.ellipsis));
        }
        out
    }

    /// Returns the rows and the cursor position within them.
    fn render_prompt(&self, p: &Prompt, w: usize) -> (Vec<Line>, (usize, usize)) {
        let t = &self.theme;
        let g = t.glyphs;
        let shown: String = if p.mask {
            g.mask.to_string().repeat(p.buf.chars().count())
        } else {
            p.buf.clone()
        };
        let mut l = indent(1)
            .push(g.prompt, t.style(Role::Accent).bold())
            .push(" ", Style::PLAIN)
            .push(format!("{}  ", p.label), t.style(Role::Text));
        let col = l.width();
        l.add(shown, t.style(Role::Text));
        let l = l.truncate(w, g.ellipsis);
        (vec![l], (0, col.min(w.saturating_sub(1))))
    }
}

/// `▰▰▰▱▱▱▱▱▱▱`: model calls used (accent) against calls saved (pass gold).
pub fn savings_bar(t: &Theme, used: u32, saved: u32, cells: usize) -> Line {
    let total = used + saved;
    let mut l = Line::new();
    if total == 0 || cells == 0 {
        return l;
    }
    // Small counts get one cell per model call.
    if (total as usize) <= cells.min(16) {
        l.add(t.glyphs.bar_used.repeat(used as usize), t.style(Role::Accent));
        l.add(t.glyphs.bar_saved.repeat(saved as usize), t.style(Role::Pass));
        return l;
    }
    let mut used_cells = ((used as f64 / total as f64) * cells as f64).round() as usize;
    used_cells = used_cells.clamp(1, cells);
    if saved > 0 && used_cells == cells {
        used_cells = cells - 1;
    }
    l.add(t.glyphs.bar_used.repeat(used_cells), t.style(Role::Accent));
    l.add(
        t.glyphs.bar_saved.repeat(cells - used_cells),
        t.style(Role::Pass),
    );
    l
}

/// Lay `units` out three columns apart in rows of at most `width`. A unit
/// that does not fit starts a new row, indented by `hang`; one wider than
/// a whole row is cut.
fn pack(units: Vec<Line>, width: usize, hang: usize, ellipsis: &str) -> Vec<Line> {
    let mut rows = Vec::new();
    let mut cur = Line::new();
    let mut empty = true;
    for u in units {
        if !empty && cur.width() + 3 + u.width() > width {
            rows.push(std::mem::replace(&mut cur, indent(hang)));
            empty = true;
        }
        if !empty {
            cur.add("   ", Style::PLAIN);
        }
        cur.extend(u);
        empty = false;
    }
    if !empty {
        rows.push(cur);
    }
    rows.into_iter().map(|r| r.truncate(width, ellipsis)).collect()
}

/// `1 model call`, `3 model calls`.
fn model_calls(n: u32) -> String {
    if n == 1 {
        "1 model call".to_owned()
    } else {
        format!("{n} model calls")
    }
}

/// `950`, `41.2k`, `1.3M`.
pub fn fmt_tokens(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

pub(crate) fn short_home(path: &str) -> String {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    if !home.is_empty() && path.starts_with(&home) {
        format!("~{}", &path[home.len()..])
    } else {
        path.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorDepth, Glyphs};
    use crossterm::event::KeyEventKind;

    fn app() -> App {
        let theme = Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE);
        App::new(theme, AppOptions::default(), 80, 30)
    }

    fn texts(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.plain_text().trim_end().to_owned())
            .collect()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent {
            code: KeyCode::Char(c),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    /// A time at which a prompt opened just before is past its grace.
    fn answer_at() -> Instant {
        Instant::now() + ANSWER_GRACE
    }

    fn type_str(a: &mut App, s: &str) {
        let now = Instant::now();
        for c in s.chars() {
            a.on_key(key(KeyCode::Char(c)), false, now);
        }
    }

    #[test]
    fn prose_streams_line_by_line_without_duplication() {
        let mut a = app();
        let now = Instant::now();
        a.on_event(Event::TurnStarted { turn: 1 }, now);
        a.on_event(
            Event::ModelTextDelta {
                text: "First line\nSecond ".into(),
            },
            now,
        );
        assert_eq!(texts(&a.take_commits()), vec!["\u{25b2} First line"]);
        let (live, _) = a.render_live(now);
        assert!(texts(&live).iter().any(|l| l == "  Second"));
        a.on_event(
            Event::ModelTextDelta {
                text: "line\n".into(),
            },
            now,
        );
        a.on_event(
            Event::AssistantText {
                text: "First line\nSecond line\nThird".into(),
            },
            now,
        );
        assert_eq!(texts(&a.take_commits()), vec!["  Second line", "  Third"]);
    }

    fn color_app() -> App {
        let theme = Theme::builtin("ember", ColorDepth::TrueColor, &Glyphs::UNICODE);
        App::new(theme, AppOptions::default(), 80, 30)
    }

    #[test]
    fn user_message_is_bold_at_column_zero() {
        let mut a = color_app();
        a.echo_user("fix the bug");
        let lines = a.take_commits();
        let l = lines.iter().find(|l| !l.is_empty()).unwrap();
        assert_eq!(l.plain_text(), "\u{203a} fix the bug");
        let body = l.spans.iter().find(|s| s.text.contains("fix")).unwrap();
        assert!(body.style.bold, "{:?}", body.style);
    }

    #[test]
    fn prose_block_starts_with_mark() {
        let mut a = app();
        let now = Instant::now();
        a.on_event(Event::TurnStarted { turn: 1 }, now);
        a.on_event(
            Event::ModelTextDelta {
                text: "Hello\nworld\n".into(),
            },
            now,
        );
        assert_eq!(texts(&a.take_commits()), vec!["\u{25b2} Hello", "  world"]);
    }

    #[test]
    fn mark_once_per_block_across_deltas() {
        let mut a = app();
        let now = Instant::now();
        a.on_event(Event::TurnStarted { turn: 1 }, now);
        for d in ["Hel", "lo wor", "ld\nsecond li", "ne\n", "third"] {
            a.on_event(Event::ModelTextDelta { text: d.into() }, now);
        }
        let (live, _) = a.render_live(now);
        assert!(
            texts(&live).iter().any(|l| l == "  third"),
            "{:?}",
            texts(&live)
        );
        a.on_event(
            Event::AssistantText {
                text: "Hello world\nsecond line\nthird".into(),
            },
            now,
        );
        assert_eq!(
            texts(&a.take_commits()),
            vec!["\u{25b2} Hello world", "  second line", "  third"]
        );
    }

    #[test]
    fn partial_first_line_shows_mark_live() {
        let mut a = app();
        let now = Instant::now();
        a.on_event(Event::TurnStarted { turn: 1 }, now);
        a.on_event(Event::ModelTextDelta { text: "Hel".into() }, now);
        let (live, _) = a.render_live(now);
        assert!(texts(&live).iter().any(|l| l == "\u{25b2} Hel"));
    }

    #[test]
    fn json_stream_has_no_mark() {
        let mut a = app();
        let now = Instant::now();
        a.on_event(Event::TurnStarted { turn: 2 }, now);
        a.on_event(
            Event::ModelTextDelta {
                text: "{\"steps\": [".into(),
            },
            now,
        );
        assert!(a.take_commits().is_empty());
        let (live, _) = a.render_live(now);
        assert!(!texts(&live).iter().any(|l| l.contains('\u{25b2}')));
    }

    #[test]
    fn markdown_blocks_get_mark_and_wrapped_rows_hang() {
        let mut a = app();
        a.commit_markdown(
            "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen",
        );
        let t = texts(&a.take_commits());
        assert!(t[0].starts_with("\u{25b2} one two"), "{t:?}");
        assert!(
            t.len() > 1 && t[1].starts_with("  ") && !t[1].starts_with("   "),
            "{t:?}"
        );
    }

    #[test]
    fn finished_chain_recedes() {
        use proneia_protocol::{StepKind, StepReport, StepStatus};
        let mut a = color_app();
        let now = Instant::now();
        let chain: Chain = serde_json::from_str(
            r#"{"steps":[{"id":"s1","do":"shell","cmd":"make","expect":{"exit":0}}]}"#,
        )
        .unwrap();
        a.on_event(
            Event::ChainParsed {
                chain_id: "c1".into(),
                chain,
            },
            now,
        );
        let step = StepReport {
            id: "s1".into(),
            kind: StepKind::Shell,
            verb: "shell".into(),
            summary: String::new(),
            status: StepStatus::Passed,
            predicates: vec![],
            duration_ms: 5,
            checkpoint: None,
            output: None,
        };
        a.on_event(
            Event::StepFinished {
                chain_id: "c1".into(),
                report: step.clone(),
            },
            now,
        );
        a.on_event(
            Event::ChainFinished {
                report: ChainReport {
                    chain_id: "c1".into(),
                    note: String::new(),
                    atomic: false,
                    steps: vec![step],
                    outcome: ChainOutcome::Clean,
                    duration_ms: 5,
                    model_text: String::new(),
                },
            },
            now,
        );
        let lines = a.take_commits();
        let row = lines
            .iter()
            .find(|l| l.plain_text().contains("s1"))
            .expect("step row");
        let span = |needle: &str| {
            row.spans
                .iter()
                .find(|s| s.text.contains(needle))
                .unwrap_or_else(|| panic!("{needle}: {:?}", row.spans))
        };
        let t = &a.theme;
        assert_eq!(span("make").style, t.style(Role::Muted));
        assert_eq!(span("s1").style, t.style(Role::Dim));
        // the pass mark and the prediction keep their gold
        assert_eq!(span("\u{2713}").style, t.style(Role::Pass).bold());
        // the prediction may sit inline or on its own row below the step
        let pred = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.text.contains("exit 0"))
            .expect("prediction span");
        assert_eq!(pred.style, t.style(Role::Pass));
    }

    #[test]
    fn json_streams_are_hidden_and_counted() {
        let mut a = app();
        let now = Instant::now();
        a.on_event(Event::TurnStarted { turn: 2 }, now);
        a.on_event(
            Event::ModelTextDelta {
                text: "  {\"steps\": [".into(),
            },
            now,
        );
        assert!(a.take_commits().is_empty());
        let (live, _) = a.render_live(now);
        assert!(
            texts(&live)
                .iter()
                .any(|l| l.contains("writing a chain") && l.contains("turn 2"))
        );
    }

    #[test]
    fn enter_submits_and_burst_enter_inserts_newline() {
        let mut a = app();
        let (tx, mut rx) = oneshot::channel();
        a.request_input(tx);
        type_str(&mut a, "line one");
        a.on_key(key(KeyCode::Enter), true, Instant::now());
        type_str(&mut a, "line two");
        a.on_key(key(KeyCode::Enter), false, Instant::now());
        assert_eq!(
            rx.try_recv().unwrap(),
            UserInput::Text("line one\nline two".into())
        );
        assert!(a.is_busy());
        assert_eq!(texts(&a.take_commits()), vec!["› line one", "  line two"]);
    }

    #[test]
    fn slash_commands_complete_and_validate() {
        let mut a = app();
        let (tx, mut rx) = oneshot::channel();
        a.request_input(tx);
        type_str(&mut a, "/ca");
        a.on_key(key(KeyCode::Tab), false, Instant::now());
        assert_eq!(a.editor.text(), "/cap ");
        type_str(&mut a, "x");
        a.on_key(key(KeyCode::Enter), false, Instant::now());
        assert!(rx.try_recv().is_err());
        assert!(a.hint.as_ref().unwrap().0.contains("not a number"));
        a.on_key(key(KeyCode::Backspace), false, Instant::now());
        type_str(&mut a, "10");
        a.on_key(key(KeyCode::Enter), false, Instant::now());
        assert_eq!(
            rx.try_recv().unwrap(),
            UserInput::Command(UiCommand::Cap(10))
        );
    }

    #[test]
    fn skills_complete_mid_message_and_shift_enter_adds_a_line() {
        let mut a = app();
        a.set_extensions(vec![CommandSpec::new("review", "[task]", "skill: review code").inline()]);
        let (tx, mut rx) = oneshot::channel();
        a.request_input(tx);
        type_str(&mut a, "please /rev");
        assert_eq!(a.completions().len(), 1);
        a.on_key(key(KeyCode::Tab), false, Instant::now());
        assert_eq!(a.editor.text(), "please /review ");
        type_str(&mut a, "/mo");
        assert!(a.completions().is_empty(), "built-ins complete only at the start");
        a.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), false, Instant::now());
        type_str(&mut a, "x /re");
        a.on_key(key(KeyCode::Esc), false, Instant::now());
        assert!(a.completions().is_empty());
        assert_eq!(a.editor.text(), "please /review /mo\nx /re");
        a.on_key(key(KeyCode::Enter), false, Instant::now());
        assert_eq!(rx.try_recv().unwrap(), UserInput::Text("please /review /mo\nx /re".into()));
    }

    #[test]
    fn usage_limits_show_after_ctx_and_merge_by_label() {
        let mut a = app();
        a.set_model("claude-code:opus");
        let now = Instant::now();
        let lim = |label: &str, used: f32| proneia_protocol::UsageLimit { label: label.into(), used_pct: used, resets_at: None };
        a.on_event(Event::UsageLimits { limits: vec![lim("5h", 12.0), lim("week", 3.0)] }, now);
        a.on_event(Event::UsageLimits { limits: vec![lim("5h", 14.0)] }, now);
        a.on_event(Event::StatsUpdated { stats: SessionStats { turns: 1, ..Default::default() } }, now);
        let (live, _) = a.render_live(now);
        let row = texts(&live).last().cloned().unwrap();
        assert!(row.contains("5h 14%") && row.contains("week 3%"), "{row}");
        a.set_model("claude-code:sonnet");
        assert_eq!(a.usage_limits.len(), 2, "same account");
        a.set_model("openai:gpt-5.5");
        assert!(a.usage_limits.is_empty());
    }

    #[test]
    fn new_session_resets_the_ledger() {
        let mut a = app();
        let now = Instant::now();
        a.on_event(Event::StatsUpdated { stats: SessionStats { turns: 3, ..Default::default() } }, now);
        assert!(a.ledger_started());
        a.new_session();
        assert!(!a.ledger_started());
        assert_eq!(a.stats.turns, 0);
    }

    #[test]
    fn ctrl_c_twice_quits_and_esc_cancels() {
        let mut a = app();
        let cancel = Cancel::new();
        a.set_cancel(Some(cancel.clone()));
        let (tx, _rx) = oneshot::channel();
        a.request_input(tx);
        type_str(&mut a, "go");
        a.on_key(key(KeyCode::Enter), false, Instant::now());
        assert!(a.is_busy());
        a.on_key(key(KeyCode::Esc), false, Instant::now());
        assert!(cancel.is_cancelled());
        let now = Instant::now();
        a.on_key(ctrl('c'), false, now);
        assert!(!a.quit);
        a.on_key(ctrl('c'), false, now + Duration::from_millis(300));
        assert!(a.quit);
        let (tx, mut rx) = oneshot::channel();
        a.request_input(tx);
        assert_eq!(rx.try_recv().unwrap(), UserInput::Command(UiCommand::Quit));
    }

    #[test]
    fn input_typed_while_busy_is_queued() {
        let mut a = app();
        let (tx, _rx) = oneshot::channel();
        a.request_input(tx);
        type_str(&mut a, "first");
        a.on_key(key(KeyCode::Enter), false, Instant::now());
        type_str(&mut a, "second");
        a.on_key(key(KeyCode::Enter), false, Instant::now());
        let (live, _) = a.render_live(Instant::now());
        assert!(
            texts(&live)
                .iter()
                .any(|l| l.contains("queued") && l.contains("second"))
        );
        let (tx, mut rx) = oneshot::channel();
        a.request_input(tx);
        assert_eq!(rx.try_recv().unwrap(), UserInput::Text("second".into()));
    }

    #[test]
    fn approval_takes_the_input_slot_and_answers() {
        let mut a = app();
        let chain: Chain = serde_json::from_str(
            r#"{"steps":[{"id":"s1","do":"edit","path":"a.py","find":"x","replace":"y","expect":{"applied":1}},
                         {"id":"s2","do":"shell","cmd":"git push","expect":{"exit":0}}]}"#,
        )
        .unwrap();
        let now = Instant::now();
        a.on_event(
            Event::ChainParsed {
                chain_id: "c1".into(),
                chain: chain.clone(),
            },
            now,
        );
        let (tx, mut rx) = oneshot::channel();
        a.request_approval(
            "c1",
            &chain,
            "",
            &[SideEffect::Reversible, SideEffect::Irreversible],
            tx,
            None,
        );
        let (live, cursor) = a.render_live(now);
        let t = texts(&live);
        let top = t
            .iter()
            .position(|l| l.starts_with("╭─ Run chain c1? ─"))
            .unwrap_or_else(|| panic!("{t:#?}"));
        assert!(
            t[top + 1].starts_with("│ 1 step changes files, checkpointed first")
                && t[top + 1].contains("1 step is irreversible (s2)"),
            "{t:#?}"
        );
        assert!(
            t.iter()
                .any(|l| l.contains("irreversible") && l.contains("s2 shell"))
        );
        assert!(cursor.is_none());
        a.on_key(key(KeyCode::Char('y')), false, answer_at());
        assert!(rx.try_recv().unwrap());
    }

    #[test]
    fn streamed_steps_grow_the_rail_and_the_whole_chain_reconciles() {
        let mut a = app();
        let chain: Chain = serde_json::from_str(
            r#"{"note":"build it","steps":[
                {"id":"s1","do":"write","path":"a.txt","content":"x","expect":{"file_exists":true}},
                {"id":"s2","do":"shell","cmd":"make","expect":{"exit":0}},
                {"id":"s3","do":"finish","summary":"done"}]}"#,
        )
        .unwrap();
        let now = Instant::now();
        let step = |i: usize| Event::ChainStepParsed {
            chain_id: "c1".into(),
            step: Box::new(chain.steps[i].clone()),
        };
        a.on_event(step(0), now);
        a.on_event(
            Event::StepStarted {
                chain_id: "c1".into(),
                step_id: "s1".into(),
                summary: "write a.txt".into(),
            },
            now,
        );
        a.on_event(step(1), now);
        let live = texts(&a.render_live(now).0).join("
");
        assert!(live.contains("s1") && live.contains("s2") && !live.contains("s3"), "{live}");
        assert_eq!(a.chain.as_ref().unwrap().steps.len(), 2);
        // A repeated step is not added twice.
        a.on_event(step(1), now);
        a.on_event(step(2), now);
        assert_eq!(a.chain.as_ref().unwrap().steps.len(), 3);
        // The whole chain fills in the note and keeps the running step.
        a.on_event(
            Event::ChainParsed {
                chain_id: "c1".into(),
                chain: chain.clone(),
            },
            now,
        );
        let c = a.chain.as_ref().unwrap();
        assert_eq!(c.note, "build it");
        assert_eq!(c.steps.len(), 3);
        assert!(c.running_step().is_some_and(|s| s.id == "s1"));
        // A new chain commits the old rail.
        a.on_event(
            Event::ChainStepParsed {
                chain_id: "c2".into(),
                step: Box::new(chain.steps[0].clone()),
            },
            now,
        );
        assert_eq!(a.chain.as_ref().unwrap().id, "c2");
        assert!(texts(&a.take_commits()).iter().any(|l| l.contains("c1")));
    }

    #[test]
    fn live_region_fits_short_terminals() {
        let mut a = app();
        a.resize(80, 8);
        let chain: Chain = serde_json::from_str(&format!(
            r#"{{"steps":[{}]}}"#,
            (1..=10)
                .map(|i| format!(
                    r#"{{"id":"s{i}","do":"shell","cmd":"echo {i}","expect":{{"exit":0}}}}"#
                ))
                .collect::<Vec<_>>()
                .join(",")
        ))
        .unwrap();
        a.on_event(
            Event::ChainParsed {
                chain_id: "c1".into(),
                chain,
            },
            Instant::now(),
        );
        let (live, cursor) = a.render_live(Instant::now());
        assert!(live.len() <= 7, "{}", live.len());
        assert!(texts(&live)[0].contains("more lines above"));
        let (r, _) = cursor.unwrap();
        assert!(r < live.len());
    }

    #[test]
    fn status_row_2_drops_segments_to_fit() {
        let t = Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE);
        let stats = SessionStats {
            turns: 4,
            turns_saved: 9,
            chains: 4,
            clean_chains: 3,
            input_tokens: 40_000,
            output_tokens: 3_900,
            max_chain_len: 8,
            ..Default::default()
        };
        let wide = crate::status::status_row_2(&t, 120, &stats, 8, Some(14), true);
        let text = wide.plain_text();
        assert!(
            text.contains("calls 4")
                && text.contains("saved 9 (69%)")
                && text.contains("clean 75%")
                && text.contains("cap 8")
                && text.contains("ctx 14%")
                && text.contains("43.9k tokens")
                && text.trim_end().ends_with("? shortcuts"),
            "{text}"
        );
        assert!(wide.width() <= 120);
        let narrow = crate::status::status_row_2(&t, 40, &stats, 8, Some(14), true);
        assert!(narrow.width() <= 40, "{}", narrow.plain_text());
        assert!(
            narrow.plain_text().contains("saved 9"),
            "{}",
            narrow.plain_text()
        );
    }

    // ------------------------------------------------------------------
    // Live region chrome

    fn info() -> crate::SessionInfo {
        crate::SessionInfo {
            model_display: "Opus 5.5".into(),
            route: "claude-code".into(),
            auth: "subscription".into(),
            cwd: "/srv/code/tokenly".into(),
            branch: Some("main".into()),
            context_window: Some(200_000),
            last_task: None,
            instructions: Vec::new(),
        }
    }

    fn sized(width: usize, height: usize) -> App {
        let theme = Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE);
        let mut a = App::new(theme, AppOptions::default(), width, height);
        a.set_session_info(info());
        a
    }

    fn chain_of(n: usize) -> Chain {
        serde_json::from_str(&format!(
            r#"{{"steps":[{}]}}"#,
            (1..=n)
                .map(|i| format!(
                    r#"{{"id":"s{i}","do":"shell","cmd":"echo {i}","expect":{{"exit":0}}}}"#
                ))
                .collect::<Vec<_>>()
                .join(",")
        ))
        .unwrap()
    }

    /// Submit a task so the app is busy, as the CLI would see it.
    fn start_task(a: &mut App) {
        let (tx, rx) = oneshot::channel();
        std::mem::forget(rx);
        a.request_input(tx);
        type_str(a, "fix it");
        a.on_key(key(KeyCode::Enter), false, Instant::now());
        assert!(a.is_busy());
        a.take_commits();
    }

    fn finished_stats() -> SessionStats {
        SessionStats {
            turns: 2,
            turns_saved: 3,
            chains: 1,
            clean_chains: 1,
            input_tokens: 20_000,
            cached_input_tokens: 4_000,
            output_tokens: 900,
            max_chain_len: 6,
            ..Default::default()
        }
    }

    #[test]
    fn idle_live_region_layout() {
        let a = sized(100, 30);
        let (live, cursor) = a.render_live(Instant::now());
        let t = texts(&live);
        assert_eq!(t.len(), 5, "{t:#?}");
        assert!(t[0].starts_with('╭') && t[0].ends_with('╮'), "{t:#?}");
        assert!(
            t[1].starts_with("│ ›  Describe a task, or type / for commands"),
            "{t:#?}"
        );
        assert!(t[1].ends_with('│'));
        assert!(t[2].starts_with('╰') && t[2].ends_with('╯'));
        for row in &live[..3] {
            assert_eq!(row.width(), a.usable());
        }
        for needle in ["Opus 5.5", "claude-code", "tokenly", "(main)"] {
            assert!(t[3].contains(needle), "{needle}: {}", t[3]);
        }
        assert!(t[3].ends_with("mode auto (shift+tab)"), "{}", t[3]);
        assert!(t[4].contains("enter send"), "{}", t[4]);
        assert!(t[4].ends_with("? shortcuts"), "{}", t[4]);
        assert_eq!(cursor, Some((1, 4)));
    }

    #[test]
    fn model_falls_back_to_the_raw_spec() {
        let theme = Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE);
        let mut a = App::new(theme, AppOptions::default(), 100, 30);
        a.set_model("claude-code:opus");
        let (live, _) = a.render_live(Instant::now());
        let t = texts(&live);
        assert!(t[3].contains("claude-code:opus"), "{t:#?}");
    }

    #[test]
    fn busy_shows_activity_line() {
        let mut a = sized(100, 30);
        start_task(&mut a);
        let now = Instant::now();
        a.on_event(
            Event::ChainParsed {
                chain_id: "c2".into(),
                chain: chain_of(5),
            },
            now,
        );
        a.on_event(
            Event::StepStarted {
                chain_id: "c2".into(),
                step_id: "s3".into(),
                summary: "echo 3".into(),
            },
            now,
        );
        let (live, cursor) = a.render_live(now);
        let t = texts(&live);
        let i = t
            .iter()
            .position(|l| l.contains("Running c2"))
            .unwrap_or_else(|| panic!("{t:#?}"));
        assert!(t[i].contains("step 3 of 5"), "{}", t[i]);
        assert!(t[i].ends_with("esc to interrupt"), "{}", t[i]);
        // The box follows the activity line, with the busy placeholder.
        assert!(t[i + 1].starts_with('╭'), "{t:#?}");
        assert!(t[i + 2].contains("›  Type to queue a follow-up"), "{t:#?}");
        assert_eq!(cursor, Some((i + 2, 4)));
        // The rule and its old "esc to cancel" hint are gone.
        assert!(!t.iter().any(|l| l.contains("esc to cancel")), "{t:#?}");
    }

    #[test]
    fn thinking_shows_in_the_activity_line() {
        let mut a = sized(100, 30);
        start_task(&mut a);
        let now = Instant::now();
        a.on_event(Event::TurnStarted { turn: 2 }, now);
        let (live, _) = a.render_live(now);
        let t = texts(&live);
        let row = t
            .iter()
            .find(|l| l.contains("thinking"))
            .unwrap_or_else(|| panic!("{t:#?}"));
        assert!(
            row.contains("turn 2") && row.ends_with("esc to interrupt"),
            "{row}"
        );
    }

    #[test]
    fn ledger_after_first_task() {
        let mut a = sized(100, 30);
        start_task(&mut a);
        let now = Instant::now();
        a.on_event(
            Event::TurnFinished {
                turn: 2,
                usage: proneia_protocol::Usage {
                    input_tokens: 20_000,
                    cached_input_tokens: 8_000,
                    ..Default::default()
                },
                latency_ms: 900,
            },
            now,
        );
        a.on_event(
            Event::TaskFinished {
                summary: "Done".into(),
                stats: finished_stats(),
            },
            now,
        );
        let (live, _) = a.render_live(now);
        let t = texts(&live);
        let last = t.last().unwrap();
        for needle in [
            "calls 2",
            "▰▰▱▱▱",
            "saved 3 (60%)",
            "clean 100%",
            "cap 6",
            "ctx 14%",
        ] {
            assert!(last.contains(needle), "{needle}: {last}");
        }
        assert!(last.ends_with("? shortcuts"), "{last}");
        assert!(!last.contains("enter send"), "{last}");
    }

    #[test]
    fn hint_replaces_status_row_2() {
        let mut a = sized(100, 30);
        a.on_key(ctrl('c'), false, Instant::now());
        let (live, _) = a.render_live(Instant::now());
        let t = texts(&live);
        assert!(
            t.last().unwrap().contains("Press Ctrl-C again to quit"),
            "{t:#?}"
        );
        assert!(t[t.len() - 2].contains("mode auto"), "{t:#?}");
    }

    #[test]
    fn bypass_titles_and_colors_input_box() {
        let theme = Theme::builtin("ember", ColorDepth::TrueColor, &Glyphs::UNICODE);
        let mut a = App::new(theme, AppOptions::default(), 100, 30);
        a.set_session_info(info());
        a.mode_cell.set(PermissionMode::Autonomous);
        let (live, _) = a.render_live(Instant::now());
        let t = texts(&live);
        assert!(
            t[0].contains("! bypass runs everything without asking"),
            "{t:#?}"
        );
        let surprise = a.theme.style(Role::Surprise);
        assert_eq!(live[0].spans[0].style, surprise);
        assert_eq!(live[1].spans[0].style, surprise);
        assert_eq!(live[2].spans[0].style, surprise);
        assert!(t[3].ends_with("! bypass (shift+tab)"), "{}", t[3]);
        let bang = live[3]
            .spans
            .iter()
            .find(|s| s.text.contains("! bypass"))
            .unwrap();
        assert_eq!(bang.style, surprise.bold());

        // Out of bypass the frame is faint and untitled.
        a.mode_cell.set(PermissionMode::AskMutating);
        let (live, _) = a.render_live(Instant::now());
        assert_eq!(live[0].spans[0].style, a.theme.style(Role::Faint));
        assert!(!live[0].plain_text().contains("bypass"));
        assert!(
            live[3]
                .plain_text()
                .trim_end()
                .ends_with("mode ask (shift+tab)")
        );
    }

    #[test]
    fn narrow_folds_status_rows() {
        let mut a = sized(68, 30);
        let (live, _) = a.render_live(Instant::now());
        let t = texts(&live);
        assert_eq!(t.len(), 4, "{t:#?}");
        let row = &t[3];
        assert!(
            row.contains("Opus 5.5") && row.contains("tokenly (main)"),
            "{row}"
        );
        assert!(!row.contains("claude-code"), "{row}");
        assert!(row.ends_with("mode auto"), "{row}");

        a.on_event(
            Event::TaskFinished {
                summary: "Done".into(),
                stats: finished_stats(),
            },
            Instant::now(),
        );
        a.take_commits();
        let (live, _) = a.render_live(Instant::now());
        let t = texts(&live);
        let row = t.last().unwrap();
        assert!(row.contains("▰▰▱▱▱ 3 saved"), "{t:#?}");
        assert!(row.ends_with("mode auto"), "{row}");
        assert_eq!(t.iter().filter(|l| l.contains("mode auto")).count(), 1);
    }

    #[test]
    fn short_terminal_keeps_input_and_status() {
        let mut a = sized(80, 10);
        start_task(&mut a);
        let now = Instant::now();
        a.on_event(
            Event::ChainParsed {
                chain_id: "c1".into(),
                chain: chain_of(20),
            },
            now,
        );
        let (live, cursor) = a.render_live(now);
        let t = texts(&live);
        assert!(live.len() <= 9, "{t:#?}");
        assert!(t[0].contains("more lines above"), "{t:#?}");
        let n = t.len();
        assert!(t[n - 5].starts_with('╭'), "{t:#?}");
        assert!(t[n - 4].starts_with("│ ›"), "{t:#?}");
        assert!(t[n - 3].starts_with('╰'), "{t:#?}");
        assert!(t[n - 2].contains("mode auto"), "{t:#?}");
        assert_eq!(cursor, Some((n - 4, 4)));

        // Shorter still: the upper part, the activity line and status
        // row 2 give way; the box and status row 1 stay.
        a.resize(80, 5);
        let (live, cursor) = a.render_live(now);
        let t = texts(&live);
        assert_eq!(t.len(), 4, "{t:#?}");
        assert!(t[0].starts_with('╭') && t[2].starts_with('╰'), "{t:#?}");
        assert!(t[3].contains("mode auto"), "{t:#?}");
        assert_eq!(cursor, Some((1, 4)));
    }

    #[test]
    fn multi_line_input_grows_the_box() {
        let mut a = sized(100, 30);
        type_str(&mut a, "one");
        a.on_key(key(KeyCode::Enter), true, Instant::now());
        type_str(&mut a, "two");
        let (live, cursor) = a.render_live(Instant::now());
        let t = texts(&live);
        assert!(t[1].starts_with("│ › one"), "{t:#?}");
        assert!(t[2].starts_with("│   two"), "{t:#?}");
        assert!(t[3].starts_with('╰'), "{t:#?}");
        assert_eq!(cursor, Some((2, 7)));
    }

    #[test]
    fn every_live_row_fits() {
        for width in [40, 68, 100, 160] {
            for mode in [PermissionMode::AskIrreversible, PermissionMode::Autonomous] {
                let mut a = sized(width, 40);
                a.mode_cell.set(mode);
                a.set_session_info(crate::SessionInfo {
                    cwd: "/srv/a/very/long/path/to/some/deeply/nested/project/tokenly".into(),
                    branch: Some("feature/a-rather-long-branch-name-for-testing".into()),
                    ..info()
                });
                let check = |a: &App, what: &str| {
                    let (live, _) = a.render_live(Instant::now());
                    for l in &live {
                        assert!(
                            l.width() <= a.usable(),
                            "{width} cols, {what}: {:?} is {} wide",
                            l.plain_text(),
                            l.width()
                        );
                    }
                };
                check(&a, "idle");
                start_task(&mut a);
                a.on_event(
                    Event::ChainParsed {
                        chain_id: "c2".into(),
                        chain: chain_of(5),
                    },
                    Instant::now(),
                );
                a.on_event(
                    Event::StepStarted {
                        chain_id: "c2".into(),
                        step_id: "s3".into(),
                        summary: "echo 3".into(),
                    },
                    Instant::now(),
                );
                type_str(&mut a, &"a long follow-up message ".repeat(8));
                check(&a, "busy");
                a.on_event(
                    Event::TaskFinished {
                        summary: "Done".into(),
                        stats: SessionStats {
                            turns: 40,
                            turns_saved: 90,
                            chains: 30,
                            clean_chains: 25,
                            input_tokens: 4_000_000,
                            output_tokens: 300_000,
                            max_chain_len: 12,
                            ..Default::default()
                        },
                    },
                    Instant::now(),
                );
                check(&a, "ledger");
                a.on_key(ctrl('c'), false, Instant::now());
                check(&a, "hint");
                a.hint = None;
                a.mode_cell.set(PermissionMode::AskMutating);
                let _rx = ask_c2(&mut a, &"a long reason ".repeat(12));
                check(&a, "approval");
                a.on_key(back_tab(), false, Instant::now());
                check(&a, "mode hint");
                a.on_key(back_tab(), false, Instant::now());
                check(&a, "bypass confirm");
            }
        }
    }

    #[test]
    fn question_mark_shows_keys() {
        let mut a = sized(100, 30);
        a.on_key(key(KeyCode::Char('?')), false, Instant::now());
        let t = texts(&a.take_commits());
        assert!(t.iter().any(|l| l.trim() == "Keys"), "{t:#?}");
        assert!(t.iter().any(|l| l.contains("Enter") && l.contains("send")));
        assert!(
            t.iter()
                .any(|l| l.contains("Shift-Tab") && l.contains("next permission mode")),
            "{t:#?}"
        );
        assert!(!t.iter().any(|l| l.trim() == "Commands"), "{t:#?}");
        assert!(a.editor.is_empty());

        type_str(&mut a, "why");
        a.on_key(key(KeyCode::Char('?')), false, Instant::now());
        assert_eq!(a.editor.text(), "why?");
        assert!(a.take_commits().is_empty());
    }

    #[test]
    fn task_card_explains_savings() {
        let mut a = app();
        let stats = SessionStats {
            turns: 4,
            turns_saved: 9,
            chains: 4,
            clean_chains: 3,
            steps_run: 13,
            wall_ms: 72_000,
            ..Default::default()
        };
        a.on_event(
            Event::TaskFinished {
                summary: "Expired tokens refresh".into(),
                stats,
            },
            Instant::now(),
        );
        let t = texts(&a.take_commits());
        let top = t
            .iter()
            .position(|l| l.starts_with("╭─ ◆ Done ─"))
            .unwrap_or_else(|| panic!("{t:#?}"));
        assert!(t[top + 1].starts_with("│ Expired tokens refresh"), "{t:#?}");
        assert!(t[top + 2].trim_end_matches('│').trim() == "│", "{t:#?}");
        assert!(
            t[top + 3].starts_with("│ ▰▰▰▰▱▱▱▱▱▱▱▱▱  4 model calls instead of 13   69% saved"),
            "{t:#?}"
        );
        assert!(
            t[top + 4].starts_with("│ 4 chains, 3 clean   13 steps   1m 12s"),
            "{t:#?}"
        );
        assert!(t[top + 5].starts_with('╰'), "{t:#?}");
        let w = t[top].chars().count();
        assert!(t[top..].iter().all(|l| l.chars().count() == w), "{t:#?}");
    }

    #[test]
    fn savings_bar_splits_cells() {
        let t = Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE);
        assert_eq!(savings_bar(&t, 4, 9, 13).plain_text(), "▰▰▰▰▱▱▱▱▱▱▱▱▱");
        assert_eq!(savings_bar(&t, 10, 1, 4).plain_text(), "▰▰▰▱");
    }

    #[test]
    fn savings_bar_one_cell_per_call() {
        let t = Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE);
        assert_eq!(savings_bar(&t, 2, 3, 16).plain_text(), "▰▰▱▱▱");
        assert_eq!(savings_bar(&t, 1, 0, 16).plain_text(), "▰");
        let big = savings_bar(&t, 10, 20, 16).plain_text();
        assert_eq!(big.chars().count(), 16);
        assert_eq!(big.chars().filter(|c| *c == '▰').count(), 5);
    }

    #[test]
    fn tokens_format() {
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(41_234), "41.2k");
        assert_eq!(fmt_tokens(1_300_000), "1.3M");
    }

    // ------------------------------------------------------------------
    // Permission modes

    use PermissionMode::{AskIrreversible as Auto, AskMutating as Ask, Autonomous as Bypass};

    fn back_tab() -> KeyEvent {
        KeyEvent {
            code: KeyCode::BackTab,
            modifiers: KeyModifiers::SHIFT,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    fn live_at(a: &App, now: Instant) -> Vec<String> {
        texts(&a.render_live(now).0)
    }

    fn approval_chain() -> Chain {
        serde_json::from_str(
            r#"{"steps":[{"id":"s1","do":"edit","path":"a.py","find":"x","replace":"y","expect":{"applied":1}},
                         {"id":"s2","do":"shell","cmd":"pytest -q","expect":{"exit":0}}]}"#,
        )
        .unwrap()
    }

    /// Ask for approval of `c2` (an edit and a test run).
    fn ask_c2(a: &mut App, reason: &str) -> oneshot::Receiver<bool> {
        let chain = approval_chain();
        a.on_event(
            Event::ChainParsed {
                chain_id: "c2".into(),
                chain: chain.clone(),
            },
            Instant::now(),
        );
        let (tx, rx) = oneshot::channel();
        a.request_approval(
            "c2",
            &chain,
            reason,
            &[SideEffect::Reversible, SideEffect::ReadOnly],
            tx,
            None,
        );
        rx
    }

    #[test]
    fn burst_keys_do_not_answer_approval_or_confirm() {
        // A paste (keys in one burst) never answers an approval.
        let mut a = sized(100, 30);
        let mut rx = ask_c2(&mut a, "");
        let later = Instant::now() + ANSWER_GRACE * 2;
        for k in [KeyCode::Char('y'), KeyCode::Char('a'), KeyCode::Char('1'), KeyCode::Enter] {
            a.on_key(key(k), true, later);
        }
        assert!(rx.try_recv().is_err(), "a burst answered the approval");
        assert!(a.approval.as_ref().is_some_and(|p| p.chosen.is_none()));
        a.on_key(key(KeyCode::Char('y')), false, later);
        assert!(rx.try_recv().unwrap());

        // Nor the bypass confirm.
        let mut a = sized(100, 30);
        let now = Instant::now();
        a.on_key(back_tab(), false, now);
        for k in [KeyCode::Char('y'), KeyCode::Down, KeyCode::Enter] {
            a.on_key(key(k), true, now + ANSWER_GRACE * 2);
        }
        assert!(a.confirm.is_some());
        assert_eq!(a.mode(), Auto);

        // Nor a picker.
        let mut a = sized(100, 30);
        let (tx, mut prx) = oneshot::channel();
        let item = |s: &str| PickItem {
            label: s.into(),
            hint: String::new(),
            columns: Vec::new(),
        };
        a.open_picker("Pick", vec![item("one"), item("two")], tx);
        for k in [KeyCode::Char('2'), KeyCode::Enter, KeyCode::Esc] {
            a.on_key(key(k), true, now);
        }
        assert!(prx.try_recv().is_err(), "a burst answered the picker");
        assert!(a.picker.is_some());
    }

    #[test]
    fn enter_right_after_approval_opens_is_ignored() {
        let mut a = sized(100, 30);
        let mut rx = ask_c2(&mut a, "");
        let opened = a.approval.as_ref().unwrap().opened;
        let soon = opened + Duration::from_millis(100);
        for k in [KeyCode::Enter, KeyCode::Char('y'), KeyCode::Char('n')] {
            a.on_key(key(k), false, soon);
        }
        assert!(rx.try_recv().is_err(), "answered right after it opened");
        assert!(a.approval.as_ref().is_some_and(|p| p.chosen.is_none()));
        a.on_key(key(KeyCode::Enter), false, opened + ANSWER_GRACE);
        assert!(rx.try_recv().unwrap(), "enter runs it once the grace is over");

        // The bypass confirm too.
        let mut a = sized(100, 30);
        let now = Instant::now();
        a.on_key(back_tab(), false, now);
        a.on_key(key(KeyCode::Down), false, now);
        for k in [KeyCode::Enter, KeyCode::Char('y')] {
            a.on_key(key(k), false, now + Duration::from_millis(100));
        }
        assert!(a.confirm.is_some());
        assert_eq!(a.mode(), Auto);
        a.on_key(key(KeyCode::Enter), false, now + ANSWER_GRACE);
        assert_eq!(a.mode(), Bypass);
    }

    #[test]
    fn done_card_for_cli_started_task_after_resume() {
        // `proneia --resume <id> "task"`: restored totals, then the
        // task the CLI started itself, with no request_input.
        let mut a = sized(100, 30);
        a.on_event(
            Event::StatsUpdated {
                stats: SessionStats {
                    turns: 40,
                    turns_saved: 90,
                    chains: 30,
                    clean_chains: 25,
                    steps_run: 200,
                    input_tokens: 4_000_000,
                    wall_ms: 600_000,
                    max_chain_len: 8,
                    ..Default::default()
                },
            },
            Instant::now(),
        );
        let t0 = Instant::now();
        a.on_event(Event::UserMessage { text: "fix it".into() }, t0);
        assert!(a.is_busy(), "Esc can cancel a CLI-started task");
        let t = texts(&a.take_commits()).join("\n");
        assert!(t.contains("fix it"), "{t}");
        a.on_event(
            Event::TaskFinished {
                summary: "Fixed".into(),
                stats: SessionStats {
                    turns: 43,
                    turns_saved: 95,
                    chains: 32,
                    clean_chains: 26,
                    steps_run: 210,
                    input_tokens: 4_050_000,
                    wall_ms: 600_000,
                    max_chain_len: 8,
                    ..Default::default()
                },
            },
            t0 + Duration::from_secs(9),
        );
        let t = texts(&a.take_commits()).join("\n");
        assert!(t.contains("3 model calls instead of 8"), "{t}");
        assert!(t.contains("2 chains, 1 clean   10 steps   50.0k tokens"), "{t}");
        assert!(t.contains("9.0s"), "{t}");
        assert!(!t.contains("43 model calls"), "{t}");
    }

    #[test]
    fn plain_mode_welcome_is_the_compact_header() {
        let theme = Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE);
        let opts = AppOptions {
            plain: true,
            ..AppOptions::default()
        };
        let mut a = App::new(theme, opts, 100, 1000);
        a.set_session_info(info());
        a.on_event(
            Event::SessionStarted {
                session_id: "s".into(),
                model: "claude-code:opus".into(),
                cwd: "/srv/code/tokenly".into(),
                max_chain_len: 6,
            },
            Instant::now(),
        );
        let t = texts(&a.take_commits());
        let body: Vec<&String> = t.iter().filter(|l| !l.is_empty()).collect();
        assert_eq!(body.len(), 3, "{t:#?}");
        assert!(body[0].contains("proneia"), "{t:#?}");
        assert!(t.iter().all(|l| !l.contains('╭') && !l.contains('│')), "{t:#?}");
    }

    #[test]
    fn plain_mode_mode_command_prints_notices() {
        let theme = Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE);
        let opts = AppOptions {
            plain: true,
            ..AppOptions::default()
        };
        let mut a = App::new(theme, opts, 100, 1000);
        let now = Instant::now();
        a.on_line("/mode", now);
        assert!(a.picker.is_none(), "plain mode cannot draw a picker");
        let t = texts(&a.take_commits()).join("\n");
        for m in MODES {
            assert!(t.contains(m.ui_name()), "{t}");
        }
        assert!(t.contains("auto (current)"), "{t}");

        a.on_line("/mode ask", now);
        assert_eq!(a.mode(), Ask);
        let t = texts(&a.take_commits()).join("\n");
        assert!(t.contains(&format!("mode ask: {}", Ask.description())), "{t}");
        a.on_line("/mode auto", now);
        assert_eq!(a.mode(), Auto);
        let t = texts(&a.take_commits()).join("\n");
        assert!(t.contains(&format!("mode auto: {}", Auto.description())), "{t}");
    }

    #[test]
    fn shift_tab_cycles_modes() {
        let mut a = sized(100, 30);
        let now = Instant::now();
        assert_eq!(a.mode(), Auto);

        // auto -> bypass asks first.
        a.on_key(back_tab(), false, now);
        assert_eq!(a.mode(), Auto);
        let t = live_at(&a, now);
        let top = t
            .iter()
            .position(|l| l.starts_with("╭─ ! Switch to bypass? ─"))
            .unwrap_or_else(|| panic!("{t:#?}"));
        assert!(t[top + 1].starts_with("│ Proneia will run every chain without asking"), "{t:#?}");
        assert!(t.iter().any(|l| l.starts_with("│ › n  Stay in auto")), "{t:#?}");
        assert!(t.iter().any(|l| l.starts_with("│   y  Bypass until this session ends")), "{t:#?}");
        let last = t.last().unwrap();
        assert!(last.starts_with("  press y / n, or ↑ ↓ and enter"), "{last}");
        assert!(last.ends_with("esc stays in auto"), "{last}");
        // The body is wrapped to the frame, never cut.
        let body = t.join("\n");
        assert!(body.contains("Meant for a sandbox or a throwaway branch."), "{body}");
        assert!(!body.contains('…'), "{body}");

        a.on_key(key(KeyCode::Char('n')), false, now + ANSWER_GRACE);
        assert_eq!(a.mode(), Auto);
        assert!(!live_at(&a, now).iter().any(|l| l.contains("Switch to bypass")));

        // ask -> auto switches at once and explains the mode in status row 2.
        a.mode_cell.set(Ask);
        a.on_key(back_tab(), false, now);
        assert_eq!(a.mode(), Auto);
        let t = live_at(&a, now);
        let last = t.last().unwrap();
        assert!(
            last.starts_with(&format!("  auto  {}", Auto.description())),
            "{last}"
        );
        assert!(last.ends_with("shift+tab next"), "{last}");
        assert!(t[t.len() - 2].contains("mode auto (shift+tab)"), "{t:#?}");
        // A few seconds later the row returns to the keys.
        a.tick(now + Duration::from_secs(4));
        let t = live_at(&a, now + Duration::from_secs(4));
        assert!(t.last().unwrap().contains("enter send"), "{t:#?}");
    }

    #[test]
    fn bypass_confirm_once_per_session() {
        let theme = Theme::builtin("ember", ColorDepth::TrueColor, &Glyphs::UNICODE);
        let mut a = App::new(theme, AppOptions::default(), 100, 30);
        let now = Instant::now();
        a.on_key(back_tab(), false, now);
        let (live, _) = a.render_live(now);
        let top = live
            .iter()
            .find(|l| l.plain_text().contains("Switch to bypass?"))
            .unwrap();
        assert_eq!(top.spans[0].style, a.theme.style(Role::Surprise));
        a.on_key(key(KeyCode::Char('y')), false, now + ANSWER_GRACE);
        assert_eq!(a.mode(), Bypass);
        assert!(!live_at(&a, now).iter().any(|l| l.contains("Switch to bypass")));

        a.on_key(back_tab(), false, now);
        assert_eq!(a.mode(), Ask);
        a.on_key(back_tab(), false, now);
        a.on_key(back_tab(), false, now);
        assert_eq!(a.mode(), Bypass);
        assert!(!live_at(&a, now).iter().any(|l| l.contains("Switch to bypass")));
    }

    #[test]
    fn bypass_needs_no_confirm_when_the_session_starts_in_it() {
        let mut a = sized(100, 30);
        a.set_mode_cell(ModeCell::new(Bypass));
        let now = Instant::now();
        a.on_key(back_tab(), false, now);
        a.on_key(back_tab(), false, now);
        a.on_key(back_tab(), false, now);
        assert_eq!(a.mode(), Bypass);
    }

    #[test]
    fn esc_in_bypass_confirm_stays() {
        let mut a = sized(100, 30);
        let now = Instant::now();
        a.on_key(back_tab(), false, now);
        a.on_key(key(KeyCode::Esc), false, now);
        assert_eq!(a.mode(), Auto);
        assert!(!live_at(&a, now).iter().any(|l| l.contains("Switch to bypass")));

        // Arrows and Enter work too: n is preselected, Enter on it stays.
        a.on_key(back_tab(), false, now);
        a.on_key(key(KeyCode::Enter), false, now + ANSWER_GRACE);
        assert_eq!(a.mode(), Auto);
        a.on_key(back_tab(), false, now);
        a.on_key(key(KeyCode::Down), false, now);
        let t = live_at(&a, now);
        assert!(t.iter().any(|l| l.starts_with("│ › y  Bypass")), "{t:#?}");
        a.on_key(key(KeyCode::Enter), false, now + ANSWER_GRACE);
        assert_eq!(a.mode(), Bypass);
    }

    #[test]
    fn mode_command_sets_mode() {
        let mut a = sized(100, 30);
        let (tx, mut rx) = oneshot::channel();
        a.request_input(tx);
        let now = Instant::now();

        type_str(&mut a, "/mode ask");
        a.on_key(key(KeyCode::Enter), false, now);
        assert_eq!(a.mode(), Ask);
        assert!(a.editor.is_empty());
        assert!(rx.try_recv().is_err(), "/mode stays inside the UI");

        type_str(&mut a, "/mode plan");
        a.on_key(key(KeyCode::Enter), false, now);
        assert_eq!(a.mode(), Ask);
        let t = live_at(&a, now);
        assert!(
            t.last()
                .unwrap()
                .contains("Unknown mode plan: use ask, auto or bypass"),
            "{t:#?}"
        );
        a.editor.clear();

        type_str(&mut a, "/mode");
        a.on_key(key(KeyCode::Enter), false, now);
        let t = live_at(&a, now);
        for m in [Ask, Auto, Bypass] {
            assert!(
                t.iter()
                    .any(|l| l.contains(m.ui_name()) && l.contains(m.description())),
                "{m:?}: {t:#?}"
            );
        }
        assert!(t.iter().any(|l| l.contains("› ask")), "current mode preselected: {t:#?}");
        a.on_key(key(KeyCode::Down), false, now);
        a.on_key(key(KeyCode::Enter), false, now);
        assert_eq!(a.mode(), Auto);
        assert!(rx.try_recv().is_err());

        // `/mode bypass` asks first, like shift+tab.
        type_str(&mut a, "/mode bypass");
        a.on_key(key(KeyCode::Enter), false, now);
        assert_eq!(a.mode(), Auto);
        assert!(live_at(&a, now).iter().any(|l| l.contains("Switch to bypass?")));
    }

    #[test]
    fn approval_is_framed_with_choices() {
        let mut a = sized(100, 30);
        a.mode_cell.set(Ask);
        let _rx = ask_c2(&mut a, "");
        let now = Instant::now();
        let t = live_at(&a, now);
        let top = t
            .iter()
            .position(|l| l.starts_with("╭─ Run chain c2? ─"))
            .unwrap_or_else(|| panic!("{t:#?}"));
        assert!(t[top + 1].contains("1 step changes files, checkpointed first"), "{t:#?}");
        assert!(t[top + 2].trim_end_matches('│').trim() == "│", "{t:#?}");
        assert!(t[top + 3].starts_with("│ › y  Run it"), "{t:#?}");
        assert!(
            t[top + 4].starts_with(
                "│   a  Run it, and switch to auto: chains that can be undone stop asking"
            ),
            "{t:#?}"
        );
        assert!(t[top + 5].starts_with("│   n  Don't run it"), "{t:#?}");
        assert!(t[top + 6].starts_with('╰'), "{t:#?}");
        let last = t.last().unwrap();
        assert!(last.starts_with("  press y / a / n, or ↑ ↓ and enter"), "{last}");
        assert!(last.ends_with("esc declines"), "{last}");
        assert!(t[t.len() - 2].contains("mode ask"), "{t:#?}");

        let theme = Theme::builtin("ember", ColorDepth::TrueColor, &Glyphs::UNICODE);
        let mut c = App::new(theme, AppOptions::default(), 100, 30);
        let _rx = ask_c2(&mut c, "");
        let (live, _) = c.render_live(now);
        let top = live
            .iter()
            .find(|l| l.plain_text().contains("Run chain c2?"))
            .unwrap();
        assert_eq!(top.spans[0].style, c.theme.style(Role::Accent));
    }

    #[test]
    fn approval_a_switches_to_auto() {
        let mut a = sized(100, 30);
        a.mode_cell.set(Ask);
        let mut rx = ask_c2(&mut a, "");
        a.on_key(key(KeyCode::Char('a')), false, answer_at());
        assert!(rx.try_recv().unwrap());
        assert_eq!(a.mode_cell.get(), Auto);
    }

    #[test]
    fn approval_in_auto_offers_y_n_only() {
        let mut a = sized(100, 30);
        let mut rx = ask_c2(&mut a, "");
        let now = Instant::now();
        let t = live_at(&a, now);
        assert!(t.iter().any(|l| l.starts_with("│ › y  Run it")), "{t:#?}");
        assert!(t.iter().any(|l| l.starts_with("│   n  Don't run it")), "{t:#?}");
        assert!(!t.iter().any(|l| l.contains("switch to auto")), "{t:#?}");
        let last = t.last().unwrap();
        assert!(last.starts_with("  press y / n, or ↑ ↓ and enter"), "{last}");
        assert!(last.ends_with("esc declines"), "{last}");
        a.on_key(key(KeyCode::Char('a')), false, answer_at());
        assert!(rx.try_recv().is_err(), "a is not offered in auto");
        a.on_key(key(KeyCode::Char('n')), false, answer_at());
        assert!(!rx.try_recv().unwrap());
        assert_eq!(a.mode(), Auto);
    }

    #[test]
    fn approval_arrows_and_enter() {
        let mut a = sized(100, 30);
        a.mode_cell.set(Ask);
        let mut rx = ask_c2(&mut a, "");
        let now = Instant::now();
        a.on_key(key(KeyCode::Down), false, now);
        let t = live_at(&a, now);
        assert!(t.iter().any(|l| l.starts_with("│ › a  Run it, and switch")), "{t:#?}");
        a.on_key(key(KeyCode::Enter), false, answer_at());
        assert!(rx.try_recv().unwrap());
        assert_eq!(a.mode(), Auto);
    }

    #[test]
    fn mode_change_during_pending_approval_does_not_resolve_it() {
        let mut a = sized(100, 30);
        a.mode_cell.set(Ask);
        let mut rx = ask_c2(&mut a, "");
        let now = Instant::now();
        a.on_key(back_tab(), false, now);
        assert_eq!(a.mode(), Auto);
        assert!(rx.try_recv().is_err());
        a.request_mode(Ask, now);
        a.mode_cell.set(Bypass);
        assert!(rx.try_recv().is_err());
        // The prompt is not re-evaluated: it still offers what it offered.
        let t = live_at(&a, now);
        assert!(t.iter().any(|l| l.starts_with("╭─ Run chain c2?")), "{t:#?}");
        assert!(t.iter().any(|l| l.contains("a  Run it, and switch to auto")), "{t:#?}");
        a.on_key(key(KeyCode::Char('y')), false, answer_at());
        assert!(rx.try_recv().unwrap());
    }

    #[test]
    fn approval_on_a_short_terminal_keeps_title_and_choices() {
        let reason = "Step s2 runs the whole test suite, which takes a while and writes coverage files into the build folder.";
        for h in [7, 8, 9, 10] {
            let mut a = sized(80, h);
            a.mode_cell.set(Ask);
            let _rx = ask_c2(&mut a, reason);
            let t = live_at(&a, Instant::now());
            assert!(t.len() < h, "{h}: {t:#?}");
            let top = t
                .iter()
                .position(|l| l.starts_with("╭─ Run chain c2?"))
                .unwrap_or_else(|| panic!("{h}: {t:#?}"));
            assert!(t[top + 1..].iter().any(|l| l.starts_with("│ › y  Run it")), "{h}: {t:#?}");
            assert!(t.iter().any(|l| l.starts_with("│   a  Run it")), "{h}: {t:#?}");
            assert!(t.iter().any(|l| l.starts_with("│   n  Don't run it")), "{h}: {t:#?}");
            assert!(t.iter().any(|l| l.starts_with('╰')), "{h}: {t:#?}");
            assert!(t.iter().any(|l| l.contains("mode ask")), "{h}: {t:#?}");
        }
        // With a little more room the first summary row comes back.
        let mut a = sized(80, 9);
        a.mode_cell.set(Ask);
        let _rx = ask_c2(&mut a, reason);
        let t = live_at(&a, Instant::now());
        assert!(t.iter().any(|l| l.contains("checkpointed first")), "{t:#?}");

        // The bypass confirm shrinks the same way.
        let mut a = sized(80, 8);
        a.on_key(back_tab(), false, Instant::now());
        let t = live_at(&a, Instant::now());
        assert!(t.len() < 8, "{t:#?}");
        assert!(t.iter().any(|l| l.starts_with("╭─ ! Switch to bypass?")), "{t:#?}");
        assert!(t.iter().any(|l| l.starts_with("│ › n  Stay in auto")), "{t:#?}");
        assert!(t.iter().any(|l| l.starts_with("│   y  Bypass")), "{t:#?}");
    }

    #[test]
    fn question_mark_in_a_paste_is_text() {
        let mut a = sized(100, 30);
        a.on_key(key(KeyCode::Char('?')), true, Instant::now());
        assert_eq!(a.editor.text(), "?");
        assert!(a.take_commits().is_empty());
    }

    #[test]
    fn new_context_window_resets_ctx() {
        let mut a = sized(100, 30);
        a.on_event(
            Event::TurnFinished {
                turn: 1,
                usage: proneia_protocol::Usage {
                    input_tokens: 28_000,
                    ..Default::default()
                },
                latency_ms: 10,
            },
            Instant::now(),
        );
        assert_eq!(a.ctx_pct(), Some(14));
        a.set_session_info(info());
        assert_eq!(a.ctx_pct(), Some(14), "same window keeps the reading");
        a.set_session_info(crate::SessionInfo {
            context_window: Some(1_000_000),
            ..info()
        });
        assert_eq!(a.ctx_pct(), None, "a new model's window starts fresh");
    }

    // ------------------------------------------------------------------
    // Welcome card, Done card, palette and pickers

    fn welcome_app(width: usize, glyphs: &'static Glyphs) -> App {
        let theme = Theme::builtin("ember", ColorDepth::None, glyphs);
        let opts = AppOptions {
            version: "0.1.0".into(),
            ..AppOptions::default()
        };
        let mut a = App::new(theme, opts, width, 30);
        a.set_session_info(info());
        a.set_cap(6);
        a
    }

    fn last_task() -> crate::LastTask {
        crate::LastTask {
            summary: "Paginate the /v1/keys listing".into(),
            turns: 3,
            baseline: 9,
            age: "yesterday".into(),
        }
    }

    /// Display column where `needle` starts in `line`.
    fn col(line: &str, needle: &str) -> usize {
        let at = line
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in {line:?}"));
        str_width(&line[..at])
    }

    #[test]
    fn welcome_card_at_100_cols() {
        let mut a = welcome_app(100, &Glyphs::UNICODE);
        a.welcome();
        let lines = a.take_commits();
        let t = texts(&lines);
        let top = t
            .iter()
            .position(|l| l.starts_with("╭─ ▲ proneia 0.1.0 ─"))
            .unwrap_or_else(|| panic!("{t:#?}"));
        assert!(t.last().unwrap().starts_with('╰'), "{t:#?}");
        for l in &lines[top..] {
            assert_eq!(l.width(), a.usable(), "{:?}", l.plain_text());
        }
        let all = t.join("\n");
        for needle in [
            "Runs ahead of the model.",
            "model  Opus 5.5 claude-code, subscription",
            "(main)",
            "chain  up to 6 steps per model call",
            "Reading the rail",
            "○ pending",
            "✓ held",
            "✗ surprise",
            "↩ undone",
            "Try  describe a bug, a failing test, or a small feature",
        ] {
            assert!(all.contains(needle), "{needle}: {all}");
        }
        assert!(!all.contains("Last session here"), "{all}");
        // The legend is one column, beside the description.
        let row = |needle: &str| t.iter().find(|l| l.contains(needle)).unwrap();
        let legend = col(row("Reading the rail"), "Reading the rail");
        for needle in ["○ pending", "✓ held", "✗ surprise", "↩ undone"] {
            assert_eq!(col(row(needle), needle), legend, "{needle}: {t:#?}");
        }
        assert!(row("Reading the rail").contains("Runs ahead"), "{t:#?}");
        assert_eq!(col(row("Runs ahead"), "Runs ahead"), 3, "{t:#?}");

        let mut a = welcome_app(100, &Glyphs::UNICODE);
        a.set_session_info(crate::SessionInfo {
            last_task: Some(last_task()),
            ..info()
        });
        a.welcome();
        let t = texts(&a.take_commits());
        let all = t.join("\n");
        for needle in [
            "Last session here",
            "◆ Paginate the /v1/keys listing",
            "3 model calls instead of 9  yesterday",
        ] {
            assert!(all.contains(needle), "{needle}: {all}");
            let r = t.iter().find(|l| l.contains(needle)).unwrap();
            assert_eq!(col(r, needle), legend, "{needle}: {t:#?}");
        }
    }

    #[test]
    fn welcome_card_narrow() {
        let mut a = welcome_app(70, &Glyphs::UNICODE);
        a.set_session_info(crate::SessionInfo {
            last_task: Some(last_task()),
            ..info()
        });
        a.welcome();
        let lines = a.take_commits();
        let t = texts(&lines);
        assert!(t[0].starts_with("╭─ ▲ proneia 0.1.0 ─"), "{t:#?}");
        let all = t.join("\n");
        assert!(!all.contains("Reading the rail"), "{all}");
        assert!(!all.contains("Last session here"), "{all}");
        assert!(all.contains("Opus 5.5") && all.contains("(main)"), "{all}");
        assert!(all.contains("up to 6 steps per model call"), "{all}");
        assert!(!all.contains("rules"), "no instruction files, no row: {all}");
        for l in &lines {
            assert_eq!(l.width(), a.usable(), "{:?}", l.plain_text());
        }

        let mut a = welcome_app(70, &Glyphs::UNICODE);
        a.set_session_info(crate::SessionInfo {
            instructions: vec!["~/.proneia/AGENTS.md".into(), "CLAUDE.md".into()],
            ..info()
        });
        a.welcome();
        let all = texts(&a.take_commits()).join("\n");
        assert!(all.contains("rules  ~/.proneia/AGENTS.md, CLAUDE.md"), "{all}");

        let mut a = welcome_app(45, &Glyphs::UNICODE);
        a.welcome();
        let lines = a.take_commits();
        let t = texts(&lines);
        assert_eq!(t.len(), 3, "{t:#?}");
        assert!(!t.iter().any(|l| l.contains('╭') || l.contains('│')), "{t:#?}");
        assert!(t[0].contains("▲ proneia 0.1.0"), "{t:#?}");
        assert!(t[1].contains("Opus 5.5"), "{t:#?}");
        assert!(t[1].ends_with("/srv/code/tokenly (main)"), "{t:#?}");
        for l in &lines {
            assert!(l.width() <= a.usable(), "{:?}", l.plain_text());
        }
    }

    #[test]
    fn welcome_only_once() {
        let mut a = welcome_app(100, &Glyphs::UNICODE);
        a.welcome();
        a.welcome();
        a.on_event(
            Event::SessionStarted {
                session_id: "s".into(),
                model: "claude-code:opus".into(),
                cwd: "/srv/code/tokenly".into(),
                max_chain_len: 6,
            },
            Instant::now(),
        );
        let t = texts(&a.take_commits());
        assert_eq!(
            t.iter().filter(|l| l.contains("proneia 0.1.0")).count(),
            1,
            "{t:#?}"
        );

        // Without an explicit welcome (the demo, or a caller that never
        // calls it), the session start still shows it, once.
        let mut a = welcome_app(100, &Glyphs::UNICODE);
        let started = Event::SessionStarted {
            session_id: "s".into(),
            model: "claude-code:opus".into(),
            cwd: "/srv/code/tokenly".into(),
            max_chain_len: 6,
        };
        a.on_event(started.clone(), Instant::now());
        a.on_event(started, Instant::now());
        let t = texts(&a.take_commits());
        assert_eq!(
            t.iter().filter(|l| l.contains("proneia 0.1.0")).count(),
            1,
            "{t:#?}"
        );
    }

    #[test]
    fn welcome_and_done_cards_fit_and_go_ascii() {
        for glyphs in [&Glyphs::UNICODE, &Glyphs::ASCII] {
            for width in [30, 45, 50, 68, 79, 80, 100, 160] {
                let mut a = welcome_app(width, glyphs);
                a.set_session_info(crate::SessionInfo {
                    cwd: "/srv/a/very/long/path/to/some/deeply/nested/project/tokenly".into(),
                    branch: Some("feature/a-rather-long-branch-name-for-testing".into()),
                    last_task: Some(crate::LastTask {
                        summary: "A very long summary of what the last task did, much wider than the column".into(),
                        ..last_task()
                    }),
                    ..info()
                });
                a.welcome();
                start_task(&mut a);
                a.on_event(
                    Event::TaskFinished {
                        summary: "Expired tokens now refresh inside load_session instead of logging the user out.".into(),
                        stats: finished_stats(),
                    },
                    Instant::now(),
                );
                for l in a.take_commits() {
                    assert!(
                        l.width() <= a.usable(),
                        "{width}: {:?} is {} wide",
                        l.plain_text(),
                        l.width()
                    );
                    if glyphs.ellipsis == Glyphs::ASCII.ellipsis {
                        assert!(l.plain_text().is_ascii(), "{width}: {}", l.plain_text());
                    }
                }
            }
        }
    }

    #[test]
    fn done_card_matches_the_mockup() {
        let theme = Theme::builtin("ember", ColorDepth::TrueColor, &Glyphs::UNICODE);
        let mut a = App::new(theme, AppOptions::default(), 100, 30);
        a.set_session_info(info());
        start_task(&mut a);
        a.on_event(
            Event::TaskFinished {
                summary: "Expired tokens now refresh inside load_session instead of logging the user out.".into(),
                stats: SessionStats {
                    turns: 3,
                    turns_saved: 8,
                    chains: 3,
                    clean_chains: 2,
                    steps_run: 11,
                    input_tokens: 50_000,
                    cached_input_tokens: 8_000,
                    output_tokens: 3_200,
                    wall_ms: 41_700,
                    ..Default::default()
                },
            },
            Instant::now(),
        );
        let lines = a.take_commits();
        let t = texts(&lines);
        let top = t
            .iter()
            .position(|l| l.starts_with("╭─ ◆ Done ─"))
            .unwrap_or_else(|| panic!("{t:#?}"));
        assert!(
            t[top + 1].starts_with("│ Expired tokens now refresh inside load_session instead of logging the user out."),
            "{t:#?}"
        );
        assert!(
            t[top + 3].starts_with("│ ▰▰▰▱▱▱▱▱▱▱▱  3 model calls instead of 11   73% saved"),
            "{t:#?}"
        );
        assert!(
            t[top + 4].starts_with(
                "│ 3 chains, 2 clean   11 steps   61.2k tokens   Opus 5.5, subscription   41.7s"
            ),
            "{t:#?}"
        );
        let border = a.theme.style(Role::Faint);
        assert_eq!(lines[top].spans[0].style, border);
        assert_eq!(lines[top + 1].spans[0].style, border);
        let pass = a.theme.style(Role::Pass);
        let glyph = lines[top].spans.iter().find(|s| s.text.contains('◆')).unwrap();
        assert_eq!(glyph.style, pass);
        let done = lines[top].spans.iter().find(|s| s.text.contains("Done")).unwrap();
        assert_eq!(done.style.fg, pass.fg);
    }

    #[test]
    fn done_card_wraps_whole_facts() {
        let mut a = sized(60, 30);
        start_task(&mut a);
        a.on_event(
            Event::TaskFinished {
                summary: "Fixed".into(),
                stats: SessionStats {
                    turns: 3,
                    turns_saved: 8,
                    chains: 3,
                    clean_chains: 2,
                    steps_run: 11,
                    input_tokens: 61_200,
                    wall_ms: 41_700,
                    ..Default::default()
                },
            },
            Instant::now(),
        );
        let t = texts(&a.take_commits());
        assert!(
            t.iter().any(|l| l.starts_with("│ 3 chains, 2 clean   11 steps   61.2k tokens")),
            "{t:#?}"
        );
        assert!(
            t.iter().any(|l| l.starts_with("│ Opus 5.5, subscription   41.7s")),
            "{t:#?}"
        );
    }

    #[test]
    fn done_card_times_the_task_in_core_order() {
        // Core sends TaskFinished before it adds the run's wall time, then
        // StatsUpdated with it; the next task starts after that.
        let mut a = sized(100, 30);
        start_task(&mut a);
        let stats = |turns: u32, wall_ms: u64| SessionStats {
            turns,
            turns_saved: 3,
            wall_ms,
            ..Default::default()
        };
        a.on_event(
            Event::TaskFinished {
                summary: "First".into(),
                stats: stats(2, 0),
            },
            Instant::now() + Duration::from_secs(12),
        );
        let t = texts(&a.take_commits()).join("
");
        assert!(t.contains("12.0s"), "{t}");
        a.on_event(
            Event::StatsUpdated {
                stats: stats(2, 12_000),
            },
            Instant::now(),
        );

        start_task(&mut a);
        a.on_event(
            Event::TaskFinished {
                summary: "Second".into(),
                stats: stats(4, 12_000),
            },
            Instant::now() + Duration::from_secs(7),
        );
        let t = texts(&a.take_commits()).join("
");
        assert!(t.contains("│ Second"), "{t}");
        assert!(t.contains("7.0s"), "{t}");
        assert!(!t.contains("12.0s") && !t.contains("19.0s"), "{t}");
    }

    #[test]
    fn done_card_after_resume_counts_only_the_task() {
        // A resumed session's totals arrive before the first task.
        let mut a = sized(100, 30);
        a.on_event(
            Event::StatsUpdated {
                stats: SessionStats {
                    turns: 40,
                    turns_saved: 90,
                    chains: 30,
                    clean_chains: 25,
                    steps_run: 200,
                    input_tokens: 4_000_000,
                    wall_ms: 600_000,
                    max_chain_len: 8,
                    ..Default::default()
                },
            },
            Instant::now(),
        );
        start_task(&mut a);
        a.on_event(
            Event::TaskFinished {
                summary: "Fixed".into(),
                stats: SessionStats {
                    turns: 43,
                    turns_saved: 95,
                    chains: 32,
                    clean_chains: 26,
                    steps_run: 210,
                    input_tokens: 4_050_000,
                    wall_ms: 600_000,
                    max_chain_len: 8,
                    ..Default::default()
                },
            },
            Instant::now() + Duration::from_secs(9),
        );
        let t = texts(&a.take_commits()).join("
");
        assert!(t.contains("3 model calls instead of 8   63% saved"), "{t}");
        assert!(
            t.contains("2 chains, 1 clean   10 steps   50.0k tokens   Opus 5.5, subscription   9.0s"),
            "{t}"
        );
        assert!(!t.contains("43 model calls"), "{t}");
        // Status row 2 keeps the session totals.
        let live = live_at(&a, Instant::now());
        let last = live.last().unwrap();
        assert!(last.contains("calls 43") && last.contains("cap 8"), "{last}");
    }

    #[test]
    fn done_card_lists_surprised_edits_that_stayed() {
        use proneia_protocol::{StepKind, StepStatus};
        let mut a = sized(100, 30);
        start_task(&mut a);
        let now = Instant::now();
        let chain: Chain = serde_json::from_str(
            r#"{"steps":[
                {"id":"s1","do":"edit","path":"src/kept.py","find":"x","replace":"y","expect":{"applied":1}},
                {"id":"s2","do":"edit","path":"src/undone.py","find":"x","replace":"y","expect":{"applied":1}}]}"#,
        )
        .unwrap();
        a.on_event(
            Event::ChainParsed {
                chain_id: "c1".into(),
                chain,
            },
            now,
        );
        for id in ["s1", "s2"] {
            a.on_event(
                Event::StepFinished {
                    chain_id: "c1".into(),
                    report: step_report(id, StepKind::Edit, StepStatus::Surprised),
                },
                now,
            );
        }
        a.on_event(
            Event::ChainFinished {
                report: ChainReport {
                    chain_id: "c1".into(),
                    note: String::new(),
                    atomic: false,
                    steps: vec![
                        step_report("s1", StepKind::Edit, StepStatus::Surprised),
                        step_report("s2", StepKind::Edit, StepStatus::RolledBack),
                    ],
                    outcome: ChainOutcome::Clean,
                    duration_ms: 5,
                    model_text: String::new(),
                },
            },
            now,
        );
        a.on_event(
            Event::TaskFinished {
                summary: "Partly".into(),
                stats: finished_stats(),
            },
            now,
        );
        let t = texts(&a.take_commits());
        let row = t
            .iter()
            .find(|l| l.starts_with("│ changed"))
            .unwrap_or_else(|| panic!("{t:#?}"));
        assert!(row.starts_with("│ changed  src/kept.py"), "{row}");
        assert!(!row.contains("undone.py"), "{row}");
    }

    #[test]
    fn done_card_is_per_task() {
        let mut a = sized(100, 30);
        start_task(&mut a);
        a.on_event(
            Event::TaskFinished {
                summary: "First".into(),
                stats: SessionStats {
                    turns: 2,
                    turns_saved: 3,
                    chains: 1,
                    clean_chains: 1,
                    steps_run: 5,
                    wall_ms: 10_000,
                    ..Default::default()
                },
            },
            Instant::now(),
        );
        let t = texts(&a.take_commits()).join("\n");
        assert!(t.contains("2 model calls instead of 5   60% saved"), "{t}");

        start_task(&mut a);
        a.on_event(
            Event::TaskFinished {
                summary: "Second".into(),
                stats: SessionStats {
                    turns: 5,
                    turns_saved: 10,
                    chains: 3,
                    clean_chains: 2,
                    steps_run: 12,
                    wall_ms: 25_000,
                    ..Default::default()
                },
            },
            Instant::now(),
        );
        let t = texts(&a.take_commits()).join("\n");
        assert!(t.contains("3 model calls instead of 10   70% saved"), "{t}");
        assert!(
            t.contains("2 chains, 1 clean   7 steps   Opus 5.5, subscription   15.0s"),
            "{t}"
        );
        // Status row 2 keeps the session totals.
        let live = live_at(&a, Instant::now());
        assert!(live.last().unwrap().contains("calls 5"), "{live:#?}");
        assert!(live.last().unwrap().contains("saved 10 (67%)"), "{live:#?}");
    }

    #[test]
    fn queued_follow_up_gets_own_card() {
        let mut a = sized(100, 30);
        start_task(&mut a);
        type_str(&mut a, "and the docs");
        a.on_key(key(KeyCode::Enter), false, Instant::now());
        a.on_event(
            Event::TaskFinished {
                summary: "First".into(),
                stats: SessionStats {
                    turns: 2,
                    turns_saved: 3,
                    ..Default::default()
                },
            },
            Instant::now(),
        );
        a.take_commits();
        // The CLI asks for the next input: the queued follow-up goes out.
        let (tx, mut rx) = oneshot::channel();
        a.request_input(tx);
        assert_eq!(rx.try_recv().unwrap(), UserInput::Text("and the docs".into()));
        a.on_event(
            Event::TaskFinished {
                summary: "Second".into(),
                stats: SessionStats {
                    turns: 3,
                    turns_saved: 3,
                    ..Default::default()
                },
            },
            Instant::now(),
        );
        let t = texts(&a.take_commits()).join("\n");
        assert!(t.contains("│ Second"), "{t}");
        assert!(t.contains("▰  1 model call"), "{t}");
        assert!(!t.contains("instead of"), "{t}");
    }

    fn step_report(
        id: &str,
        kind: proneia_protocol::StepKind,
        status: proneia_protocol::StepStatus,
    ) -> proneia_protocol::StepReport {
        proneia_protocol::StepReport {
            id: id.into(),
            kind,
            verb: kind.as_str().into(),
            summary: String::new(),
            status,
            predicates: vec![],
            duration_ms: 5,
            checkpoint: None,
            output: None,
        }
    }

    #[test]
    fn done_card_lists_changed_files() {
        use proneia_protocol::{StepKind, StepStatus};
        let mut a = sized(100, 30);
        start_task(&mut a);
        let now = Instant::now();
        let chain: Chain = serde_json::from_str(
            r#"{"steps":[
                {"id":"s1","do":"edit","path":"src/auth/session.py","find":"x","replace":"y","expect":{"applied":1}},
                {"id":"s2","do":"edit","path":"src/auth/old.py","find":"x","replace":"y","expect":{"applied":1}},
                {"id":"s3","do":"shell","cmd":"pytest -q","expect":{"exit":0}}]}"#,
        )
        .unwrap();
        a.on_event(
            Event::ChainParsed {
                chain_id: "c1".into(),
                chain,
            },
            now,
        );
        for id in ["s1", "s2"] {
            a.on_event(
                Event::StepFinished {
                    chain_id: "c1".into(),
                    report: step_report(id, StepKind::Edit, StepStatus::Passed),
                },
                now,
            );
        }
        a.on_event(
            Event::StepFinished {
                chain_id: "c1".into(),
                report: step_report("s3", StepKind::Shell, StepStatus::Passed),
            },
            now,
        );
        a.on_event(
            Event::ChainFinished {
                report: ChainReport {
                    chain_id: "c1".into(),
                    note: String::new(),
                    atomic: false,
                    steps: vec![
                        step_report("s1", StepKind::Edit, StepStatus::Passed),
                        step_report("s2", StepKind::Edit, StepStatus::RolledBack),
                        step_report("s3", StepKind::Shell, StepStatus::Passed),
                    ],
                    outcome: ChainOutcome::Clean,
                    duration_ms: 5,
                    model_text: String::new(),
                },
            },
            now,
        );
        let write: Chain = serde_json::from_str(
            r#"{"steps":[{"id":"s1","do":"write","path":"src/auth/tokens.py","content":"x","expect":{"file_exists":true}}]}"#,
        )
        .unwrap();
        a.on_event(
            Event::ChainParsed {
                chain_id: "c2".into(),
                chain: write,
            },
            now,
        );
        a.on_event(
            Event::StepFinished {
                chain_id: "c2".into(),
                report: step_report("s1", StepKind::Write, StepStatus::Passed),
            },
            now,
        );
        a.on_event(
            Event::TaskFinished {
                summary: "Fixed".into(),
                stats: finished_stats(),
            },
            now,
        );
        let t = texts(&a.take_commits());
        let row = t
            .iter()
            .find(|l| l.contains("changed"))
            .unwrap_or_else(|| panic!("{t:#?}"));
        assert!(
            row.starts_with("│ changed  src/auth/session.py   src/auth/tokens.py"),
            "{row}"
        );
        assert!(!row.contains("old.py"), "{row}");

        // The next task starts with nothing changed.
        start_task(&mut a);
        a.on_event(
            Event::TaskFinished {
                summary: "Nothing to do".into(),
                stats: finished_stats(),
            },
            now,
        );
        let t = texts(&a.take_commits());
        assert!(!t.iter().any(|l| l.contains("changed")), "{t:#?}");
    }

    #[test]
    fn slash_palette_framed_hint() {
        let mut a = sized(100, 30);
        type_str(&mut a, "/");
        let t = live_at(&a, Instant::now());
        assert!(t[0].starts_with('╭') && t[1].starts_with("│ › /"), "{t:#?}");
        assert!(t[2].starts_with('╰'), "{t:#?}");
        assert!(
            t[3].starts_with("  › /model [provider:model]"),
            "{t:#?}"
        );
        let mode = t
            .iter()
            .find(|l| l.starts_with("    /mode [ask|auto|bypass]"))
            .unwrap_or_else(|| panic!("{t:#?}"));
        assert_eq!(
            col(&t[3], "Show or switch the model"),
            col(mode, "Choose when Proneia asks before acting"),
            "{t:#?}"
        );
        for c in commands::builtins() {
            assert!(
                t.iter().any(|l| l.contains(&format!("/{}", c.name))),
                "{}: {t:#?}",
                c.name
            );
        }
        let last = t.last().unwrap();
        assert!(
            last.starts_with("  ↑ ↓ choose   tab complete   enter run"),
            "{last}"
        );
        assert!(last.ends_with("esc close"), "{last}");
        assert!(!t.iter().any(|l| l.contains("mode auto")), "{t:#?}");
        assert!(!t.iter().any(|l| l.contains("enter send")), "{t:#?}");

        // The selection moves with the arrows; the status rows come back
        // once the palette closes.
        a.on_key(key(KeyCode::Down), false, Instant::now());
        let t = live_at(&a, Instant::now());
        assert!(t[3].starts_with("    /model"), "{t:#?}");
        assert!(t[4].starts_with("  › /cap <n>"), "{t:#?}");
        a.on_key(key(KeyCode::Esc), false, Instant::now());
        let t = live_at(&a, Instant::now());
        assert!(t.iter().any(|l| l.contains("mode auto")), "{t:#?}");

        // Selected row: mark and name in the accent color, name bold.
        let theme = Theme::builtin("ember", ColorDepth::TrueColor, &Glyphs::UNICODE);
        let mut c = App::new(theme, AppOptions::default(), 100, 30);
        type_str(&mut c, "/");
        let (live, _) = c.render_live(Instant::now());
        let name = live[3].spans.iter().find(|s| s.text == "/model").unwrap();
        assert_eq!(name.style, c.theme.style(Role::Accent).bold());
        let args = live[3]
            .spans
            .iter()
            .find(|s| s.text.contains("[provider:model]"))
            .unwrap();
        assert_eq!(args.style, c.theme.style(Role::Muted));
    }

    #[test]
    fn picker_columns_align() {
        let theme = Theme::builtin("ember", ColorDepth::TrueColor, &Glyphs::UNICODE);
        let mut a = App::new(theme, AppOptions::default(), 100, 30);
        a.set_session_info(info());
        let item = |label: &str, cols: &[&str]| PickItem {
            label: label.into(),
            hint: String::new(),
            columns: cols.iter().map(|c| c.to_string()).collect(),
        };
        let (tx, _rx) = oneshot::channel();
        a.open_picker(
            "Choose a model",
            vec![
                item("Opus 5.5", &["claude-code", "subscription", "current"]),
                item("Sonnet 5.5", &["claude-code", "subscription"]),
                item("gpt-5.1", &["openrouter", "api key"]),
            ],
            tx,
        );
        let (live, _) = a.render_live(Instant::now());
        let t = texts(&live);
        let row = |needle: &str| t.iter().find(|l| l.contains(needle)).unwrap().clone();
        let (opus, sonnet, gpt) = (row("Opus 5.5"), row("Sonnet 5.5"), row("gpt-5.1"));
        assert!(opus.starts_with("  › Opus 5.5"), "{t:#?}");
        assert!(sonnet.starts_with("    Sonnet 5.5"), "{t:#?}");
        assert_eq!(col(&opus, "claude-code"), col(&gpt, "openrouter"), "{t:#?}");
        assert_eq!(col(&sonnet, "claude-code"), col(&gpt, "openrouter"), "{t:#?}");
        assert_eq!(col(&opus, "subscription"), col(&gpt, "api key"), "{t:#?}");
        assert!(col(&opus, "current") > col(&opus, "subscription"), "{t:#?}");
        let r = live.iter().find(|l| l.plain_text().contains("Opus")).unwrap();
        let current = r.spans.iter().find(|s| s.text == "current").unwrap();
        assert_eq!(current.style, a.theme.style(Role::Pass));
        let route = r.spans.iter().find(|s| s.text == "claude-code").unwrap();
        assert_eq!(route.style, a.theme.style(Role::Muted));
        // A hint row replaces both status rows.
        let last = t.last().unwrap();
        assert!(last.starts_with("  ↑ ↓ choose   enter select"), "{last}");
        assert!(last.ends_with("esc close"), "{last}");
        assert!(!t.iter().any(|l| l.contains("mode auto")), "{t:#?}");
        for l in &live {
            assert!(l.width() <= a.usable());
        }
    }

    #[test]
    fn plain_mode_bypass_confirm_is_printed_and_needs_yes() {
        let theme = Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE);
        let opts = AppOptions {
            plain: true,
            ..AppOptions::default()
        };
        let mut a = App::new(theme, opts, 100, 1000);
        let now = Instant::now();
        let (tx, mut rx) = oneshot::channel();
        a.request_input(tx);

        a.on_line("/mode bypass", now);
        assert_eq!(a.mode(), Auto);
        // Wrapped to the width: compare the words.
        let t = texts(&a.take_commits()).join(" ");
        let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(t.contains("Switch to bypass?"), "{t}");
        assert!(t.contains("including steps that cannot be undone"), "{t}");
        assert!(t.contains("Type yes to switch"), "{t}");

        // A line that is not an answer stays in auto and is used up: a
        // reply is never sent as a task.
        for reply in ["yellow paint everywhere", "ok", "Yes please"] {
            a.on_line(reply, now);
            assert_eq!(a.mode(), Auto, "{reply}");
            assert!(rx.try_recv().is_err(), "{reply} was sent");
            assert!(
                texts(&a.take_commits()).join("\n").contains("Stayed in auto"),
                "{reply}"
            );
            a.on_line("/mode bypass", now);
        }
        // A command stays in auto and then runs.
        a.on_line("/mode ask", now);
        assert_eq!(a.mode(), Ask);
        a.on_line("/mode auto", now);
        a.take_commits();

        // `n` stays and is not sent anywhere.
        a.on_line("/mode bypass", now);
        a.on_line("n", now);
        assert_eq!(a.mode(), Auto);
        assert!(a.queued.is_empty(), "{:?}", a.queued);

        a.on_line("/mode bypass", now);
        a.on_line("yes", now);
        assert_eq!(a.mode(), Bypass);
        assert!(a.queued.is_empty(), "{:?}", a.queued);
    }

    #[test]
    fn stale_a_never_lowers_the_mode() {
        let mut a = sized(100, 30);
        a.mode_cell.set(Ask);
        let mut rx = ask_c2(&mut a, "");
        // Bypass was switched on while the prompt waited.
        a.mode_cell.set(Bypass);
        a.on_key(key(KeyCode::Char('a')), false, answer_at());
        assert!(rx.try_recv().unwrap());
        assert_eq!(a.mode(), Bypass);
    }

    #[test]
    fn mode_argument_ignores_case() {
        let mut a = sized(100, 30);
        type_str(&mut a, "/mode ASK");
        a.on_key(key(KeyCode::Enter), false, Instant::now());
        assert_eq!(a.mode(), Ask);
        assert!(a.hint.is_none(), "{:?}", a.hint);
    }
}
