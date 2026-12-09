//! All UI state, owned by the render thread. Events, keys and requests come
//! in; committed lines and the live region go out. No I/O happens here, so
//! the whole UI can be driven and inspected in tests.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use prometheus_protocol::event::NoticeLevel;
use prometheus_protocol::{
    Cancel, Chain, ChainOutcome, ChainReport, Event, SessionStats, SideEffect,
};
use tokio::sync::oneshot;

use crate::commands::{self, CommandSpec, UiCommand};
use crate::input::Editor;
use crate::markdown::{self, MdState};
use crate::rail::{ChainView, RailOpts, fmt_duration};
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

#[derive(Debug, Clone)]
pub struct AppOptions {
    pub show_predicates: bool,
    pub live_output_lines: usize,
    pub show_thinking: bool,
    pub version: String,
}

impl Default for AppOptions {
    fn default() -> Self {
        Self {
            show_predicates: true,
            live_output_lines: 4,
            show_thinking: false,
            version: env!("CARGO_PKG_VERSION").into(),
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
    headline: String,
    detail: Vec<(String, Role)>,
    reason: String,
    tx: Option<oneshot::Sender<bool>>,
    /// Demo mode: answer by itself at this time.
    auto: Option<(Instant, char)>,
    chosen: Option<(char, Instant)>,
}

/// One row of a [`Picker`].
pub struct PickItem {
    pub label: String,
    /// Dim text shown to the right (status, example, key found, ...).
    pub hint: String,
}

/// An inline arrow-key menu: ↑/↓ to move, Enter to choose, Esc to cancel.
struct Picker {
    title: String,
    items: Vec<PickItem>,
    sel: usize,
    tx: Option<oneshot::Sender<Option<usize>>>,
}

/// An inline single-line prompt, e.g. for an API key (optionally masked).
struct Prompt {
    label: String,
    mask: bool,
    buf: String,
    tx: Option<oneshot::Sender<Option<String>>>,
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

    thinking: Option<(u32, Instant)>,
    thinking_text: String,
    stream: Stream,
    chain: Option<ChainView>,
    approval: Option<Approval>,
    picker: Option<Picker>,
    prompt: Option<Prompt>,
    pub approve_all: bool,

    editor: Editor,
    completion_sel: usize,
    extensions: Vec<CommandSpec>,
    busy_since: Option<Instant>,
    waiter: Option<oneshot::Sender<UserInput>>,
    queued: VecDeque<UserInput>,
    last_echo: Option<String>,
    ctrl_c_at: Option<Instant>,
    hint: Option<(String, Role, Instant)>,
    cancelling: bool,
    cancel: Option<Cancel>,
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
            thinking: None,
            thinking_text: String::new(),
            stream: Stream::default(),
            chain: None,
            approval: None,
            picker: None,
            prompt: None,
            approve_all: false,
            editor: Editor::new(),
            completion_sel: 0,
            extensions: Vec::new(),
            busy_since: None,
            waiter: None,
            queued: VecDeque::new(),
            last_echo: None,
            ctrl_c_at: None,
            hint: None,
            cancelling: false,
            cancel: None,
            quit: false,
        }
    }

    pub fn set_cancel(&mut self, c: Option<Cancel>) {
        self.cancel = c;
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
        self.model = m.to_owned();
    }

    pub fn set_cap(&mut self, cap: u32) {
        self.cap = cap;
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

    pub fn welcome(&mut self) {
        if self.header_shown {
            return;
        }
        self.header_shown = true;
        let g = self.theme.glyphs;
        let t = &self.theme;
        let w = self.usable();
        let mut lines = vec![
            indent(2)
                .push(g.mark, t.style(Role::Accent))
                .push(" ", Style::PLAIN)
                .push("prometheus", t.style(Role::Accent).bold())
                .push(format!("  {}", self.opts.version), t.style(Role::Muted)),
        ];
        let mut info = indent(4);
        if !self.model.is_empty() {
            info.add(self.model.clone(), t.style(Role::Text));
            info.add("   ", Style::PLAIN);
        }
        if !self.cwd.is_empty() {
            let room = w.saturating_sub(info.width() + 20).max(12);
            info.add(
                truncate_str_start(&short_home(&self.cwd), room, g.ellipsis),
                t.style(Role::Text),
            );
            info.add("   ", Style::PLAIN);
        }
        if self.cap > 0 {
            info.add("chain cap ", t.style(Role::Muted));
            info.add(self.cap.to_string(), t.style(Role::Text));
        }
        lines.push(info.truncate(w, g.ellipsis));
        let hint = "Enter sends, Alt-Enter adds a line, Esc cancels a run, Ctrl-C twice quits, /help lists commands.";
        lines.extend(wrap_text(
            hint,
            t.style(Role::Muted),
            w,
            &indent(4),
            &indent(4),
        ));
        self.commit_block(lines);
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
        lines.push(indent(2).push("Keys", t.style(Role::Text).bold()));
        let keys = [
            ("Enter", "send"),
            ("Alt-Enter, Ctrl-J, \\ Enter", "new line"),
            ("Up / Down", "history"),
            ("Tab", "complete a command"),
            ("Esc", "cancel the running task"),
            ("Ctrl-C", "clear input, cancel, or press twice to quit"),
            ("Ctrl-U / Ctrl-K / Ctrl-W", "delete to start / end / word"),
        ];
        for (k, d) in keys {
            let mut l = indent(4).push(k, t.style(Role::Muted));
            l.pad_to(32);
            l.add(d, t.style(Role::Text));
            lines.push(l.truncate(self.usable(), t.glyphs.ellipsis));
        }
        self.commit_block(lines);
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
                if self.last_echo.as_deref() != Some(text.as_str()) {
                    self.echo_user(&text);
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
            Event::TurnFinished { .. } => {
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
            Event::ChainFinished { report } => self.finish_chain(&report),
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
                self.task_card(&summary);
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

    fn task_card(&mut self, summary: &str) {
        let t = &self.theme;
        let g = t.glyphs;
        let s = &self.stats;
        let w = self.usable();
        let mut lines = Vec::new();
        let first = indent(2)
            .push(g.done, t.style(Role::Pass))
            .push(" ", Style::PLAIN)
            .push("Done", t.style(Role::Pass).bold())
            .push("  ", Style::PLAIN);
        let summary = sanitize(summary.lines().next().unwrap_or(""));
        lines.extend(wrap_text(
            &summary,
            t.style(Role::Text),
            w,
            &first,
            &indent(10),
        ));

        let baseline = s.turns + s.turns_saved;
        if baseline > 0 {
            let mut l = indent(4);
            l.extend(savings_bar(t, s.turns, s.turns_saved, 16));
            l.add("  ", Style::PLAIN);
            let calls = |n: u32| {
                if n == 1 {
                    "1 model call".to_owned()
                } else {
                    format!("{n} model calls")
                }
            };
            l.add(calls(s.turns), t.style(Role::Text));
            if s.turns_saved > 0 {
                l.add(format!(" instead of {baseline}"), t.style(Role::Text));
                l.add(
                    format!("  {}% saved", (s.savings_ratio() * 100.0).round() as u32),
                    t.style(Role::Pass).bold(),
                );
            }
            lines.push(l.truncate(w, g.ellipsis));
        }
        let sep = format!("  {}  ", g.sep);
        let mut facts: Vec<(String, Role)> = Vec::new();
        if s.chains > 0 {
            facts.push((
                format!(
                    "{} chain{}, {} clean",
                    s.chains,
                    if s.chains == 1 { "" } else { "s" },
                    s.clean_chains
                ),
                Role::Text,
            ));
        }
        if s.steps_run > 0 {
            facts.push((format!("{} steps", s.steps_run), Role::Text));
        }
        let tokens = s.input_tokens + s.cached_input_tokens + s.output_tokens;
        if tokens > 0 {
            facts.push((format!("{} tokens", fmt_tokens(tokens)), Role::Text));
        }
        if let Some(cost) = self.cost_label() {
            facts.push((cost, Role::Text));
        }
        if s.wall_ms > 0 {
            facts.push((fmt_duration(s.wall_ms), Role::Text));
        }
        if !facts.is_empty() {
            let mut l = Line::new();
            for (i, (f, r)) in facts.into_iter().enumerate() {
                if i > 0 {
                    l.add(sep.clone(), t.style(Role::Faint));
                }
                l.add(f, t.style(r));
            }
            lines.extend(wrap(&l, w, &indent(4), &indent(4)));
        }
        self.commit_block(lines);
    }

    fn cost_label(&self) -> Option<String> {
        match self.stats.cost_usd {
            Some(c) if c >= 0.0 => Some(format!("${c:.2}")),
            _ if self.model.starts_with("claude-code") => Some("subscription".into()),
            _ => None,
        }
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
            self.echo_user(t);
            self.busy_since = Some(Instant::now());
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
        if self.approve_all && auto.is_none() {
            let _ = tx.send(true);
            return;
        }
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
                    "{} change files, checkpointed first",
                    plural(rev, "1 step", "steps")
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
        self.approval = Some(Approval {
            chain_id: chain_id.to_owned(),
            headline: format!("Run {chain_id}?"),
            detail,
            reason: sanitize(reason),
            tx: Some(tx),
            auto: auto.map(|(d, c)| (now + d, c)),
            chosen: None,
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
        self.picker = Some(Picker { title: title.to_owned(), items, sel: 0, tx: Some(tx) });
    }

    /// Open a single-line prompt. `mask` hides the typed characters.
    pub fn open_prompt(&mut self, label: &str, mask: bool, tx: oneshot::Sender<Option<String>>) {
        self.prompt = Some(Prompt { label: label.to_owned(), mask, buf: String::new(), tx: Some(tx) });
    }

    fn picker_key(&mut self, key: KeyCode) {
        let Some(p) = &mut self.picker else { return };
        let n = p.items.len();
        match key {
            KeyCode::Up | KeyCode::Char('k') => p.sel = (p.sel + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') => p.sel = (p.sel + 1) % n,
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i < n {
                    self.resolve_picker(Some(i));
                }
            }
            KeyCode::Enter => {
                let sel = p.sel;
                self.resolve_picker(Some(sel));
            }
            KeyCode::Esc => self.resolve_picker(None),
            _ => {}
        }
    }

    fn resolve_picker(&mut self, choice: Option<usize>) {
        if let Some(mut p) = self.picker.take()
            && let Some(tx) = p.tx.take()
        {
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

    fn answer_approval(&mut self, key: char, now: Instant) {
        let Some(a) = &mut self.approval else { return };
        if a.chosen.is_some() {
            return;
        }
        let approved = match key {
            'y' | 'Y' => true,
            'a' | 'A' => {
                self.approve_all = true;
                true
            }
            'n' | 'N' => false,
            _ => return,
        };
        if let Some(tx) = a.tx.take() {
            let _ = tx.send(approved);
        }
        a.chosen = Some((key.to_ascii_lowercase(), now));
        let id = a.chain_id.clone();
        if let Some(c) = self.chain.as_mut().filter(|c| c.id == id) {
            c.show_effects = false;
        }
        if key.eq_ignore_ascii_case(&'a') {
            self.notice(
                NoticeLevel::Info,
                "Approving every chain for the rest of this session.",
            );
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
    }

    pub fn on_paste(&mut self, s: &str) {
        if self.approval.is_none() {
            self.editor.insert_str(s);
            self.completion_sel = 0;
        }
    }

    /// Plain (non-interactive) mode: a whole line from stdin.
    pub fn on_line(&mut self, line: &str, now: Instant) {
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
        self.echo_user(&t);
        self.busy_since = Some(Instant::now());
    }

    pub fn on_key(&mut self, key: KeyEvent, burst: bool, now: Instant) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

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
        if self.picker.is_some() {
            self.picker_key(key.code);
            return;
        }
        if self.approval.is_some() {
            match key.code {
                KeyCode::Char(c) => self.answer_approval(c, now),
                KeyCode::Esc => self.answer_approval('n', now),
                KeyCode::Enter => self.answer_approval('y', now),
                _ => {}
            }
            return;
        }
        let completions = self.completions();
        match key.code {
            KeyCode::Esc => {
                if !completions.is_empty() && !self.editor.is_empty() {
                    self.editor.clear();
                } else if self.is_busy() {
                    self.cancel_task();
                }
            }
            KeyCode::Enter if alt || burst => self.editor.insert_char('\n'),
            KeyCode::Char('j') if ctrl => self.editor.insert_char('\n'),
            KeyCode::Enter => {
                if self.editor.text().ends_with('\\') {
                    self.editor.backspace();
                    self.editor.insert_char('\n');
                } else if let Some(spec) =
                    completions.get(self.completion_sel.min(completions.len().saturating_sub(1)))
                {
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
                    let suffix = if spec.args.is_empty() { "" } else { " " };
                    self.editor.set_text(&format!("/{}{suffix}", spec.name));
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
            KeyCode::Char(c) if !ctrl => self.editor.insert_char(c),
            _ => {}
        }
        self.completion_sel = 0;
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
            self.resolve_picker(None);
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
        let mut all = commands::builtins();
        all.extend(self.extensions.iter().cloned());
        commands::complete(self.editor.text(), &all)
            .into_iter()
            .cloned()
            .collect()
    }

    // ------------------------------------------------------------------
    // Live region

    /// Lay out the live region. Returns lines and the cursor position.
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
        if let Some((turn, since)) = self.thinking {
            if !upper.is_empty() {
                upper.push(Line::new());
            }
            let (glyph, st) = t.coal(frame);
            let label = if self.stream.mode == StreamMode::Json {
                "writing a chain"
            } else {
                "thinking"
            };
            let mut l = indent(2)
                .push(glyph, st)
                .push(" ", Style::PLAIN)
                .push(label, t.style(Role::Text));
            l.add(
                format!(
                    "  turn {turn}  {}",
                    fmt_duration(now.duration_since(since).as_millis() as u64)
                ),
                t.style(Role::Muted),
            );
            if self.stream.mode == StreamMode::Json && self.stream.chars > 0 {
                l.add(
                    format!("  {} chars", fmt_tokens(self.stream.chars as u64)),
                    t.style(Role::Muted),
                );
            }
            upper.push(l);
            if self.opts.show_thinking && !self.thinking_text.trim().is_empty() {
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
        } else if let Some(since) = self.busy_since
            && self.chain.is_none()
            && self.approval.is_none()
        {
            let (glyph, st) = t.coal(frame);
            let label = if self.cancelling {
                "cancelling"
            } else {
                "working"
            };
            upper.push(
                indent(2)
                    .push(glyph, st)
                    .push(" ", Style::PLAIN)
                    .push(label, t.style(Role::Text))
                    .push(
                        format!(
                            "  {}",
                            fmt_duration(now.duration_since(since).as_millis() as u64)
                        ),
                        t.style(Role::Muted),
                    ),
            );
        }
        if self.cancelling && (self.chain.is_some() || self.thinking.is_some()) {
            upper.push(
                indent(2)
                    .push(g.warn, t.style(Role::Warn))
                    .push(" cancelling", t.style(Role::Warn)),
            );
        }
        for q in &self.queued {
            let text = match q {
                UserInput::Text(s) => s.lines().next().unwrap_or("").to_owned(),
                UserInput::Command(c) => format!("{c:?}"),
            };
            upper.push(indent(2).push("queued  ", t.style(Role::Muted)).push(
                truncate_str(&text, w.saturating_sub(12), g.ellipsis),
                t.style(Role::Text),
            ));
        }
        if !upper.is_empty() {
            if !self.last_commit_blank {
                upper.insert(0, Line::new());
            }
            upper.push(Line::new());
        }

        // Lower part: rule, input (or approval), completions, footer.
        let mut lower: Vec<Line> = Vec::new();
        let rule_hint = if self.prompt.is_some() {
            "enter to confirm · esc to cancel"
        } else if self.picker.is_some() {
            "↑↓ to move · enter to choose · esc to cancel"
        } else if self.approval.is_some() {
            ""
        } else if self.is_busy() {
            "esc to cancel"
        } else {
            ""
        };
        let mut rule = Line::new();
        let hint_w = if rule_hint.is_empty() {
            0
        } else {
            str_width(rule_hint) + 2
        };
        rule.add(
            g.rule.repeat(w.saturating_sub(hint_w + 1)),
            t.style(Role::Faint),
        );
        if !rule_hint.is_empty() {
            rule.add(format!(" {rule_hint} "), t.style(Role::Muted));
            rule.add(g.rule, t.style(Role::Faint));
        }
        lower.push(rule);

        let mut cursor = None;
        if let Some(p) = &self.prompt {
            let (rows, cur) = self.render_prompt(p, w);
            cursor = Some((lower.len() + cur.0, cur.1));
            lower.extend(rows);
        } else if let Some(p) = &self.picker {
            lower.extend(self.render_picker(p, w));
        } else if let Some(a) = &self.approval {
            lower.extend(self.render_approval(a, w, now));
        } else {
            let (rows, (cr, cc)) =
                self.editor
                    .render(t, w, if self.is_busy() { "" } else { PLACEHOLDER });
            cursor = Some((lower.len() + cr, cc));
            lower.extend(rows);
            let comps = self.completions();
            if !comps.is_empty() {
                let sel = self.completion_sel.min(comps.len() - 1);
                let name_w = comps
                    .iter()
                    .map(|c| str_width(&c.name) + str_width(&c.args) + 2)
                    .max()
                    .unwrap_or(8);
                for (i, c) in comps.iter().enumerate().take(8) {
                    let picked = i == sel;
                    let mark = if picked { g.select } else { " " };
                    let mut l = indent(3)
                        .push(mark, t.style(Role::Accent))
                        .push(" ", Style::PLAIN);
                    l.add(
                        format!("/{}", c.name),
                        if picked {
                            t.style(Role::Accent).bold()
                        } else {
                            t.style(Role::Text)
                        },
                    );
                    if !c.args.is_empty() {
                        l.add(format!(" {}", c.args), t.style(Role::Muted));
                    }
                    l.pad_to(5 + name_w + 2);
                    l.add(c.about.clone(), t.style(Role::Muted));
                    lower.push(l.truncate(w, g.ellipsis));
                }
            }
        }
        lower.push(self.footer(w, now));

        // Fit to the screen: the upper part gives way first, from the top.
        let max = self.height.saturating_sub(1).max(1);
        if lower.len() > max {
            let footer = lower.pop();
            lower.truncate(max.saturating_sub(1));
            lower.extend(footer);
            cursor = cursor.filter(|(r, _)| *r < lower.len());
        }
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

    fn render_approval(&self, a: &Approval, w: usize, now: Instant) -> Vec<Line> {
        let t = &self.theme;
        let g = t.glyphs;
        let mut out = Vec::new();
        let mut l = indent(1)
            .push(g.ask, t.style(Role::Accent).bold())
            .push(" ", Style::PLAIN);
        l.add(a.headline.clone(), t.style(Role::Text).bold());
        for (d, role) in &a.detail {
            l.add("  ", Style::PLAIN);
            l.add(d.clone(), t.style(*role));
        }
        out.extend(wrap(&l, w, &Line::new(), &indent(3)));
        if !a.reason.is_empty() {
            out.extend(wrap_text(
                &a.reason,
                t.style(Role::Muted),
                w,
                &indent(3),
                &indent(3),
            ));
        }
        let mut keys = indent(3);
        for (k, label) in [('y', "run"), ('n', "don't run"), ('a', "always run")] {
            let chosen = a.chosen.is_some_and(|(c, _)| c == k);
            let flash = a.chosen.is_some_and(|(c, at)| {
                c == k && now.duration_since(at) < Duration::from_millis(350)
            });
            let key_style = if flash {
                t.style(Role::PassFlash)
            } else if chosen {
                t.style(Role::Pass).bold()
            } else {
                t.style(Role::Accent).bold()
            };
            keys.add(k.to_string(), key_style);
            keys.add(
                format!(" {label}"),
                if chosen {
                    t.style(Role::Text)
                } else {
                    t.style(Role::Muted)
                },
            );
            keys.add("    ", Style::PLAIN);
        }
        out.push(keys.truncate(w, g.ellipsis));
        out
    }

    fn render_picker(&self, p: &Picker, w: usize) -> Vec<Line> {
        let t = &self.theme;
        let g = t.glyphs;
        let mut out = Vec::new();
        out.push(
            indent(1)
                .push(g.ask, t.style(Role::Accent).bold())
                .push(" ", Style::PLAIN)
                .push(p.title.clone(), t.style(Role::Text).bold()),
        );
        let label_w = p.items.iter().map(|i| str_width(&i.label)).max().unwrap_or(0);
        for (i, item) in p.items.iter().enumerate() {
            let picked = i == p.sel;
            let mark = if picked { g.select } else { " " };
            let mut l = indent(3)
                .push(mark, t.style(Role::Accent))
                .push(" ", Style::PLAIN);
            l.add(
                item.label.clone(),
                if picked { t.style(Role::Accent).bold() } else { t.style(Role::Text) },
            );
            if !item.hint.is_empty() {
                l.pad_to(5 + label_w + 2);
                l.add(item.hint.clone(), t.style(Role::Muted));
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

    /// The status bar.
    fn footer(&self, w: usize, now: Instant) -> Line {
        let t = &self.theme;
        let g = t.glyphs;
        if let Some((msg, role, _)) = &self.hint {
            return indent(1).push(
                truncate_str(msg, w.saturating_sub(2), g.ellipsis),
                t.style(*role),
            );
        }
        let _ = now;
        let s = &self.stats;
        // Segments in priority order; the least important drop first.
        let mut segs: Vec<(u8, Line)> = Vec::new();
        if !self.model.is_empty() {
            segs.push((3, Line::styled(self.model.clone(), t.style(Role::Text))));
        }
        let turns = Line::new()
            .push("turns ", t.style(Role::Muted))
            .push(s.turns.to_string(), t.style(Role::Text));
        segs.push((1, turns));
        if s.turns_saved > 0 {
            segs.push((5, savings_bar(t, s.turns, s.turns_saved, 10)));
            let mut l = Line::new().push("saved ", t.style(Role::Muted));
            l.add(s.turns_saved.to_string(), t.style(Role::Pass));
            l.add(
                format!(" ({}%)", (s.savings_ratio() * 100.0).round() as u32),
                t.style(Role::Pass),
            );
            segs.push((1, l));
        }
        if s.chains > 0 {
            segs.push((
                4,
                Line::new().push("clean ", t.style(Role::Muted)).push(
                    format!("{}%", (s.clean_rate() * 100.0).round() as u32),
                    t.style(Role::Text),
                ),
            ));
        }
        if self.cap > 0 {
            segs.push((
                2,
                Line::new()
                    .push("cap ", t.style(Role::Muted))
                    .push(self.cap.to_string(), t.style(Role::Text)),
            ));
        }
        if let Some(cost) = self.cost_label() {
            segs.push((6, Line::styled(cost, t.style(Role::Muted))));
        }
        let tokens = s.input_tokens + s.cached_input_tokens + s.output_tokens;
        if tokens > 0 {
            segs.push((
                7,
                Line::new()
                    .push(fmt_tokens(tokens), t.style(Role::Text))
                    .push(" tokens", t.style(Role::Muted)),
            ));
        }
        let gap = "   ";
        loop {
            let total: usize = 1
                + segs.iter().map(|(_, l)| l.width()).sum::<usize>()
                + gap.len() * segs.len().saturating_sub(1);
            if total <= w || segs.len() <= 1 {
                break;
            }
            let worst = segs
                .iter()
                .enumerate()
                .max_by_key(|(_, (p, _))| *p)
                .map(|(i, _)| i)
                .unwrap_or(0);
            segs.remove(worst);
        }
        let mut l = indent(1);
        for (i, (_, seg)) in segs.into_iter().enumerate() {
            if i > 0 {
                l.add(gap, Style::PLAIN);
            }
            l.extend(seg);
        }
        l.truncate(w, g.ellipsis)
    }
}

/// `▰▰▰▱▱▱▱▱▱▱`: model calls used (ember) against calls saved (gold).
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

fn short_home(path: &str) -> String {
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
        use prometheus_protocol::{StepKind, StepReport, StepStatus};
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
        assert!(
            t.iter()
                .any(|l| l.contains("Run c1?") && l.contains("1 step is irreversible (s2)")),
            "{t:#?}"
        );
        assert!(
            t.iter()
                .any(|l| l.contains("irreversible") && l.contains("s2 shell"))
        );
        assert!(cursor.is_none());
        a.on_key(key(KeyCode::Char('y')), false, now);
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
    fn footer_drops_segments_to_fit() {
        let mut a = app();
        a.set_model("claude-code:opus");
        a.set_cap(8);
        a.stats = SessionStats {
            turns: 4,
            turns_saved: 9,
            chains: 4,
            clean_chains: 3,
            input_tokens: 40_000,
            output_tokens: 3_900,
            max_chain_len: 8,
            ..Default::default()
        };
        let wide = a.footer(120, Instant::now()).plain_text();
        assert!(
            wide.contains("saved 9 (69%)")
                && wide.contains("subscription")
                && wide.contains("43.9k tokens"),
            "{wide}"
        );
        let narrow = a.footer(40, Instant::now());
        assert!(narrow.width() <= 40);
        assert!(narrow.plain_text().contains("saved 9"));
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
        assert!(t.iter().any(|l| l.contains("Done  Expired tokens refresh")));
        assert!(
            t.iter()
                .any(|l| l.contains("4 model calls instead of 13") && l.contains("69% saved")),
            "{t:#?}"
        );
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
}
