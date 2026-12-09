//! The chain rail: the whole plan drawn at once, then updated in place as
//! predictions are checked.
//!
//! ```text
//!   ▸ c2  Refresh expired tokens in the session helper            atomic
//!     ✓ s1 edit   src/auth/session.py      1 match              ⟲  0.1s
//!     ✓ s2 shell  pytest tests/test_login  exit 0, has "passed"     2.4s
//!     ● s3 shell  pytest -q                exit 0, no "FAILED"      3.1s
//!         │ tests/test_api.py ......F.
//!     ○ s4 finish Expired tokens refresh   final checks
//! ```

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use prometheus_protocol::{
    Action, Chain, ChainOutcome, ChainReport, Expect, FileExists, SideEffect, Step, StepKind,
    StepReport, StepStatus, StrOrList,
};

use crate::style::{Line, Style, sanitize, str_width, truncate_str};
use crate::theme::{Role, Theme};
use crate::wrap::{indent, wrap_text};

/// How long a fresh pass glows and a fresh surprise flares.
pub const PASS_FLASH: Duration = Duration::from_millis(450);
pub const SURPRISE_FLASH: Duration = Duration::from_millis(900);
/// The rail never grows wider than this, so the eye does not travel across
/// a 200-column terminal to find a duration.
pub const MAX_RAIL_WIDTH: usize = 112;
/// Lines of live output kept per running step.
const TAIL_KEEP: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    Pending,
    Running,
    Passed,
    Observed,
    Surprised,
    /// Ran, then rolled back.
    Undone,
    Skipped,
}

#[derive(Debug, Clone)]
pub struct StepView {
    pub id: String,
    pub verb: String,
    pub kind: StepKind,
    pub target: String,
    /// The compact prediction, e.g. `exit 0, has "passed"`.
    pub prediction: String,
    pub has_expect: bool,
    pub state: StepState,
    /// True once its prediction has held (kept through a rollback).
    pub held: bool,
    pub checkpoint: bool,
    pub duration_ms: Option<u64>,
    pub started: Option<Instant>,
    pub changed: Option<Instant>,
    pub tail: VecDeque<String>,
    partial: String,
    /// (expected, got) pairs for failed predicates.
    pub failures: Vec<(String, String)>,
    pub effect: Option<SideEffect>,
    pub output_lines: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct ChainView {
    pub id: String,
    pub note: String,
    pub atomic: bool,
    pub steps: Vec<StepView>,
    pub started: Instant,
    pub rollback: Option<String>,
    pub outcome: Option<ChainOutcome>,
    pub duration_ms: Option<u64>,
    pub turns_saved: usize,
    /// Show side-effect tags (while an approval is pending).
    pub show_effects: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct RailOpts {
    pub predicates: bool,
    pub tail_lines: usize,
    /// Animation frame for the running coal.
    pub frame: usize,
}

impl Default for RailOpts {
    fn default() -> Self {
        Self {
            predicates: true,
            tail_lines: 4,
            frame: 0,
        }
    }
}

impl ChainView {
    pub fn new(chain_id: &str, chain: &Chain, now: Instant) -> Self {
        Self {
            id: chain_id.to_owned(),
            note: sanitize(chain.note.lines().next().unwrap_or("")),
            atomic: chain.atomic,
            steps: chain.steps.iter().map(StepView::new).collect(),
            started: now,
            rollback: None,
            outcome: None,
            duration_ms: None,
            turns_saved: 0,
            show_effects: false,
        }
    }

    /// Add a step that streamed in while the model was still writing.
    pub fn push_step(&mut self, step: &Step) {
        if self.step_mut(&step.id).is_none() {
            self.steps.push(StepView::new(step));
        }
    }

    /// Take the whole chain once it is known: note, atomic, and the steps
    /// in its order. Steps already shown keep their state.
    pub fn update(&mut self, chain: &Chain) {
        self.note = sanitize(chain.note.lines().next().unwrap_or(""));
        self.atomic = chain.atomic;
        let mut old = std::mem::take(&mut self.steps);
        self.steps = chain
            .steps
            .iter()
            .map(|s| match old.iter().position(|v| v.id == s.id) {
                Some(i) => old.remove(i),
                None => StepView::new(s),
            })
            .collect();
    }

    fn step_mut(&mut self, id: &str) -> Option<&mut StepView> {
        self.steps.iter_mut().find(|s| s.id == id)
    }

    pub fn is_finished(&self) -> bool {
        self.outcome.is_some()
    }

    pub fn is_animating(&self, now: Instant) -> bool {
        self.steps.iter().any(|s| {
            s.state == StepState::Running
                || s.changed
                    .is_some_and(|c| now.duration_since(c) < SURPRISE_FLASH.max(PASS_FLASH))
        })
    }

    pub fn set_effects(&mut self, effects: &[SideEffect]) {
        for (s, e) in self.steps.iter_mut().zip(effects) {
            s.effect = Some(*e);
        }
    }

    pub fn step_started(&mut self, step_id: &str, now: Instant) {
        if let Some(s) = self.step_mut(step_id) {
            s.state = StepState::Running;
            s.started = Some(now);
            s.tail.clear();
            s.partial.clear();
        }
    }

    pub fn output(&mut self, step_id: &str, text: &str) {
        if let Some(s) = self.step_mut(step_id) {
            s.push_output(text);
        }
    }

    pub fn checkpointed(&mut self, step_id: &str) {
        if let Some(s) = self.step_mut(step_id) {
            s.checkpoint = true;
        }
    }

    pub fn step_finished(&mut self, report: &StepReport, now: Instant) {
        if let Some(s) = self.step_mut(&report.id) {
            s.apply_report(report);
            s.changed = Some(now);
        }
    }

    pub fn surprise(&mut self, step_id: &str, expected: &str, got: &str, now: Instant) {
        if let Some(s) = self.step_mut(step_id) {
            if s.state != StepState::Surprised {
                s.changed = Some(now);
            }
            s.state = StepState::Surprised;
            // The same failed predicate may arrive in the step report and
            // again in the surprise event; keep one entry, with the fuller got.
            match s.failures.iter_mut().find(|(e, _)| e == expected) {
                Some(f) if got.len() > f.1.len() => f.1 = got.to_owned(),
                Some(_) => {}
                None => s.failures.push((expected.to_owned(), got.to_owned())),
            }
        }
    }

    pub fn rolled_back(&mut self, description: &str) {
        self.rollback = Some(sanitize(description));
    }

    /// Reconcile with the final report; the report is authoritative.
    pub fn finish(&mut self, report: &ChainReport) {
        for r in &report.steps {
            if let Some(s) = self.step_mut(&r.id) {
                s.apply_report(r);
            }
        }
        for s in &mut self.steps {
            if matches!(s.state, StepState::Pending | StepState::Running) {
                s.state = StepState::Skipped;
            }
            s.tail.clear();
        }
        if let ChainOutcome::Surprise { workspace, .. } = &report.outcome
            && self.rollback.is_none()
            && !workspace.is_empty()
        {
            self.rollback = Some(sanitize(workspace));
        }
        self.turns_saved = report.turns_saved();
        self.duration_ms = Some(report.duration_ms);
        self.outcome = Some(report.outcome.clone());
    }

    pub fn running_step(&self) -> Option<&StepView> {
        self.steps.iter().find(|s| s.state == StepState::Running)
    }

    /// Render the rail. `width` is the usable width of the terminal.
    pub fn render(&self, theme: &Theme, width: usize, now: Instant, opts: RailOpts) -> Vec<Line> {
        let width = width.min(MAX_RAIL_WIDTH);
        let g = theme.glyphs;
        let mut out = Vec::new();

        // Header: chain id and the model's one-line intent.
        let mut head = indent(2)
            .push(g.chain, theme.style(Role::Accent))
            .push(" ", Style::PLAIN)
            .push(self.id.clone(), theme.style(Role::Accent).bold())
            .push("  ", Style::PLAIN);
        let tag = if self.atomic { "atomic" } else { "" };
        let room = width.saturating_sub(head.width() + str_width(tag) + 2);
        let note = if self.note.is_empty() {
            format!("{} steps", self.steps.len())
        } else {
            self.note.clone()
        };
        head.add(
            truncate_str(&note, room, g.ellipsis),
            theme.style(Role::Text).bold(),
        );
        let cols = Columns::compute(self, width, now, theme, opts);
        if !tag.is_empty() {
            // Right-align the tag with the step meta column when it fits.
            let pad = cols
                .total
                .saturating_sub(head.width() + str_width(tag))
                .max(2);
            head.add(" ".repeat(pad), Style::PLAIN);
            head.add(tag, theme.style(Role::Rewind));
        }
        out.push(head);

        for step in &self.steps {
            out.extend(self.render_step(step, &cols, theme, now, opts));
        }
        if let Some(rb) = &self.rollback {
            let l = indent(4)
                .push(g.rollback, theme.style(Role::Rewind))
                .push(" ", Style::PLAIN);
            out.extend(wrap_text(
                rb,
                theme.style(Role::Rewind),
                width,
                &l,
                &indent(6),
            ));
        }
        if let Some(summary) = self.summary_line(theme, width) {
            out.push(summary);
        }
        out.into_iter()
            .map(|l| l.truncate(width, g.ellipsis))
            .collect()
    }

    fn render_step(
        &self,
        s: &StepView,
        cols: &Columns,
        theme: &Theme,
        now: Instant,
        opts: RailOpts,
    ) -> Vec<Line> {
        let g = theme.glyphs;
        let fresh = |d: Duration| s.changed.is_some_and(|c| now.duration_since(c) < d);
        let (glyph, gstyle) = match s.state {
            StepState::Pending => (g.pending, theme.style(Role::Muted)),
            StepState::Running => theme.coal(opts.frame),
            StepState::Passed if fresh(PASS_FLASH) => (g.pass, theme.style(Role::PassFlash)),
            StepState::Passed => (g.pass, theme.style(Role::Pass).bold()),
            StepState::Observed => (g.observed, theme.style(Role::Muted)),
            StepState::Surprised if fresh(SURPRISE_FLASH) => {
                (g.surprise, theme.style(Role::SurpriseFlash))
            }
            StepState::Surprised => (g.surprise, theme.style(Role::Surprise)),
            StepState::Undone => (g.undone, theme.style(Role::Rewind)),
            StepState::Skipped => (g.skipped, theme.style(Role::Dim)),
        };
        let out_of_play = matches!(s.state, StepState::Undone | StepState::Skipped);
        let finished = self.outcome.is_some();
        let (id_st, verb_st, target_st) = match s.state {
            _ if out_of_play => (
                theme.style(Role::Dim),
                theme.style(Role::Dim),
                theme.style(Role::Dim),
            ),
            StepState::Pending => (
                theme.style(Role::Muted),
                theme.style(Role::Muted),
                theme.style(Role::Muted),
            ),
            StepState::Running => (
                theme.style(Role::Muted),
                theme.style(Role::Text),
                theme.style(Role::Text).bold(),
            ),
            // A finished chain recedes: ids dim, targets muted. Surprises
            // keep their target bright, and gold predictions stay gold.
            StepState::Passed | StepState::Observed if finished => (
                theme.style(Role::Dim),
                theme.style(Role::Muted),
                theme.style(Role::Muted),
            ),
            _ => (
                theme.style(Role::Muted),
                theme.style(Role::Muted),
                theme.style(Role::Text),
            ),
        };
        let pred_st = match s.state {
            _ if out_of_play => theme.style(Role::Dim),
            StepState::Passed => theme.style(Role::Pass),
            StepState::Surprised => theme.style(Role::Surprise),
            _ => theme.style(Role::Muted),
        };

        let mut line = indent(4).push(glyph, gstyle).push(" ", Style::PLAIN);
        line.add(pad(&s.id, cols.id), id_st);
        line.add(" ", Style::PLAIN);
        line.add(
            pad(&truncate_str(&s.verb, cols.verb, g.ellipsis), cols.verb),
            verb_st,
        );
        line.add(" ", Style::PLAIN);
        let target = truncate_str(&s.target, cols.target, g.ellipsis);
        let pred_text = s.prediction_text(g);
        let mut lines = Vec::new();
        if cols.inline_pred {
            line.add(pad(&target, cols.target), target_st);
            if cols.pred > 0 {
                line.add("  ", Style::PLAIN);
                line.add(truncate_str(&pred_text, cols.pred, g.ellipsis), pred_st);
            }
        } else {
            line.add(target, target_st);
        }
        let meta = s.meta(theme, now, self.show_effects);
        if !meta.is_empty() {
            let gap = cols.total.saturating_sub(line.width() + meta.width());
            line.add(" ".repeat(gap.max(1)), Style::PLAIN);
            line.extend(meta);
        }
        lines.push(line);
        if !cols.inline_pred && opts.predicates && !pred_text.is_empty() {
            let mut l = indent(cols.prefix);
            l.add(
                truncate_str(
                    &pred_text,
                    cols.total.saturating_sub(cols.prefix),
                    g.ellipsis,
                ),
                pred_st,
            );
            lines.push(l);
        }

        // Expected vs got, under a surprise: a small table under the target.
        if s.state == StepState::Surprised {
            lines.extend(self.failure_table(s, cols, theme, cols.avail));
        }

        // Live tail under the running step.
        if s.state == StepState::Running && opts.tail_lines > 0 {
            let mut tail: Vec<&str> = s.tail.iter().map(String::as_str).collect();
            if !s.partial.is_empty() {
                tail.push(&s.partial);
            }
            let skip = tail.len().saturating_sub(opts.tail_lines);
            for t in &tail[skip..] {
                let l = indent(cols.prefix)
                    .push(g.tail, theme.style(Role::Faint))
                    .push(" ", Style::PLAIN);
                let room = cols.avail.saturating_sub(cols.prefix + 2);
                lines.push(l.push(truncate_str(t, room, g.ellipsis), theme.style(Role::Muted)));
            }
        }
        lines
    }

    fn failure_table(
        &self,
        s: &StepView,
        cols: &Columns,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line> {
        let g = theme.glyphs;
        let mut out = Vec::new();
        let muted = theme.style(Role::Muted);
        let fails: Vec<(String, Vec<String>)> = s
            .failures
            .iter()
            .take(3)
            .map(|(e, got)| {
                let got: Vec<String> = sanitize(got)
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(str::to_owned)
                    .collect();
                (one_line(e), got)
            })
            .collect();
        if fails.is_empty() {
            return out;
        }
        let exp_w = fails
            .iter()
            .map(|(e, _)| str_width(e))
            .max()
            .unwrap_or(0)
            .min(28);
        let label_w = 9; // "expected "
        let got_col = cols.prefix + label_w + exp_w + 2 + 4;
        let side_by_side = width.saturating_sub(got_col) >= 18;
        for (i, (exp, got)) in fails.iter().enumerate() {
            let first_got = got.first().cloned().unwrap_or_else(|| "(no output)".into());
            let mut l =
                indent(cols.prefix).push(pad(if i == 0 { "expected" } else { "" }, label_w), muted);
            if side_by_side {
                l.add(
                    pad(&truncate_str(exp, exp_w, g.ellipsis), exp_w),
                    theme.style(Role::Text),
                );
                l.add("  ", Style::PLAIN);
                l.add(if i == 0 { "got " } else { "    " }, muted);
                l.add(
                    truncate_str(&first_got, width.saturating_sub(got_col), g.ellipsis),
                    theme.style(Role::Surprise),
                );
                out.push(l);
            } else {
                let room = width.saturating_sub(cols.prefix + label_w);
                l.add(truncate_str(exp, room, g.ellipsis), theme.style(Role::Text));
                out.push(l);
                let gl = indent(cols.prefix).push(pad("got", label_w), muted);
                out.push(gl.push(
                    truncate_str(&first_got, room, g.ellipsis),
                    theme.style(Role::Surprise),
                ));
            }
        }
        // With a single failed predicate there is room for more of what came out.
        if fails.len() == 1 {
            let col = if side_by_side {
                got_col
            } else {
                cols.prefix + label_w
            };
            for extra in fails[0].1.iter().skip(1).take(2) {
                out.push(indent(col).push(
                    truncate_str(extra, width.saturating_sub(col), g.ellipsis),
                    muted,
                ));
            }
        }
        out
    }

    fn summary_line(&self, theme: &Theme, width: usize) -> Option<Line> {
        let outcome = self.outcome.as_ref()?;
        let g = theme.glyphs;
        let n = self.steps.len();
        let held = self.steps.iter().filter(|s| s.held).count();
        let sep = format!(" {} ", g.sep);
        let mut l = indent(4);
        let dur = self.duration_ms.map(fmt_duration).unwrap_or_default();
        let saved = match self.turns_saved {
            0 => String::new(),
            1 => "1 turn saved".to_owned(),
            k => format!("{k} turns saved"),
        };
        let mut tail: Vec<(String, Style)> = Vec::new();
        match outcome {
            ChainOutcome::Clean => {
                l.add(
                    format!("{held}/{n} as expected"),
                    theme.style(Role::Pass).bold(),
                );
                if !saved.is_empty() {
                    tail.push((saved, theme.style(Role::Pass)));
                }
            }
            ChainOutcome::Finished { checks_passed, .. } => {
                l.add(
                    format!("{held}/{n} as expected"),
                    theme.style(Role::Pass).bold(),
                );
                if !saved.is_empty() {
                    tail.push((saved, theme.style(Role::Pass)));
                }
                if *checks_passed {
                    tail.push(("final checks passed".into(), theme.style(Role::Pass)));
                } else {
                    tail.push(("final checks failed".into(), theme.style(Role::Surprise)));
                }
            }
            ChainOutcome::Surprise { step_id, .. } => {
                l.add(format!("{held}/{n} as expected"), theme.style(Role::Muted));
                tail.push((
                    format!("surprise at {step_id}"),
                    theme.style(Role::Surprise),
                ));
                if !saved.is_empty() {
                    tail.push((saved, theme.style(Role::Muted)));
                }
                tail.push(("back to the model".into(), theme.style(Role::Muted)));
            }
            ChainOutcome::Rejected { errors } => {
                let k = errors.len();
                l.add(
                    format!("rejected: {k} problem{}", if k == 1 { "" } else { "s" }),
                    theme.style(Role::Surprise),
                );
            }
            ChainOutcome::Declined { reason } => {
                l.add("declined", theme.style(Role::Warn));
                if !reason.is_empty() {
                    tail.push((sanitize(reason), theme.style(Role::Muted)));
                }
            }
        }
        if !dur.is_empty()
            && !matches!(
                outcome,
                ChainOutcome::Rejected { .. } | ChainOutcome::Declined { .. }
            )
        {
            tail.push((dur, theme.style(Role::Muted)));
        }
        for (t, st) in tail {
            l.add(sep.clone(), theme.style(Role::Faint));
            l.add(t, st);
        }
        Some(l.truncate(width, g.ellipsis))
    }
}

struct Columns {
    id: usize,
    verb: usize,
    target: usize,
    pred: usize,
    prefix: usize,
    total: usize,
    /// Everything the terminal offers (for output that should not be cut
    /// at the rail's own width).
    avail: usize,
    inline_pred: bool,
}

impl Columns {
    fn compute(
        chain: &ChainView,
        width: usize,
        now: Instant,
        theme: &Theme,
        opts: RailOpts,
    ) -> Columns {
        let g = theme.glyphs;
        let id = chain
            .steps
            .iter()
            .map(|s| str_width(&s.id))
            .max()
            .unwrap_or(2)
            .min(6);
        let verb = chain
            .steps
            .iter()
            .map(|s| str_width(&s.verb))
            .max()
            .unwrap_or(4)
            .clamp(4, 10);
        // indent(4) + glyph + space + id + space + verb + space
        let prefix = 4 + str_width(g.pass).max(1) + 1 + id + 1 + verb + 1;
        let meta = chain
            .steps
            .iter()
            .map(|s| s.meta(theme, now, chain.show_effects).width())
            .max()
            .unwrap_or(0)
            .max(8);
        let max_t = chain
            .steps
            .iter()
            .map(|s| str_width(&s.target))
            .max()
            .unwrap_or(0);
        let max_p = chain
            .steps
            .iter()
            .map(|s| str_width(&s.prediction_text(g)))
            .max()
            .unwrap_or(0);
        let show_pred = opts.predicates && max_p > 0;
        // The rail is as wide as its content needs, so durations sit next
        // to their predictions instead of at the far edge.
        let natural = prefix + max_t + if show_pred { 2 + max_p } else { 0 } + 3 + meta;
        let total = width.min(natural.max(48));
        let rem = total.saturating_sub(prefix + meta + 3);
        if !show_pred {
            return Columns {
                id,
                verb,
                target: rem,
                pred: 0,
                prefix,
                total,
                avail: width,
                inline_pred: true,
            };
        }
        if rem >= 36 {
            let min_t = rem * 55 / 100;
            let target = max_t.min(rem.saturating_sub(max_p + 2).max(min_t));
            let pred = rem.saturating_sub(target + 2);
            Columns {
                id,
                verb,
                target,
                pred,
                prefix,
                total,
                avail: width,
                inline_pred: true,
            }
        } else {
            Columns {
                id,
                verb,
                target: rem,
                pred: 0,
                prefix,
                total,
                avail: width,
                inline_pred: false,
            }
        }
    }
}

impl StepView {
    fn new(step: &Step) -> Self {
        Self {
            id: step.id.clone(),
            verb: step.action.verb().to_owned(),
            kind: step.action.kind(),
            target: target_of(&step.action),
            prediction: predict(step),
            has_expect: step.expect.as_ref().is_some_and(|e| !e.is_empty()),
            state: StepState::Pending,
            held: false,
            checkpoint: false,
            duration_ms: None,
            started: None,
            changed: None,
            tail: VecDeque::new(),
            partial: String::new(),
            failures: Vec::new(),
            effect: None,
            output_lines: None,
        }
    }

    fn push_output(&mut self, text: &str) {
        let clean = sanitize(&text.replace("\r\n", "\n"));
        for (i, piece) in clean.split('\n').enumerate() {
            if i > 0 {
                let done = std::mem::take(&mut self.partial);
                if !done.trim().is_empty() {
                    self.tail.push_back(done);
                }
                while self.tail.len() > TAIL_KEEP {
                    self.tail.pop_front();
                }
            }
            self.partial.push_str(piece);
        }
        if self.partial.len() > 4096 {
            let cut = self.partial.len() - 4096;
            let cut = (cut..self.partial.len())
                .find(|i| self.partial.is_char_boundary(*i))
                .unwrap_or(0);
            self.partial.drain(..cut);
        }
    }

    fn apply_report(&mut self, r: &StepReport) {
        self.duration_ms = Some(r.duration_ms);
        if r.checkpoint.is_some() {
            self.checkpoint = true;
        }
        if let Some(o) = &r.output {
            self.output_lines = Some(o.total_lines);
        }
        self.state = match r.status {
            StepStatus::Passed => {
                self.held = true;
                StepState::Passed
            }
            StepStatus::Observed => {
                self.held = true;
                StepState::Observed
            }
            StepStatus::Surprised => {
                for p in r.predicates.iter().filter(|p| !p.passed) {
                    let pair = (p.expected.clone(), p.got.clone());
                    if !self.failures.iter().any(|(e, _)| *e == pair.0) {
                        self.failures.push(pair);
                    }
                }
                StepState::Surprised
            }
            StepStatus::RolledBack => {
                if matches!(self.state, StepState::Passed | StepState::Observed) {
                    self.held = true;
                }
                StepState::Undone
            }
            StepStatus::Skipped => StepState::Skipped,
            StepStatus::Pending => StepState::Pending,
            StepStatus::Running => StepState::Running,
        };
    }

    fn prediction_text(&self, g: &crate::theme::Glyphs) -> String {
        if self.prediction.is_empty() && !self.has_expect {
            return match self.kind {
                StepKind::Read | StepKind::Shell => match self.output_lines {
                    Some(n) => format!("{} model, {n} lines", g.arrow),
                    None => format!("{} model", g.arrow),
                },
                _ => String::new(),
            };
        }
        self.prediction.clone()
    }

    /// Right-hand column: checkpoint marker and duration, or a side-effect
    /// tag while approval is pending.
    fn meta(&self, theme: &Theme, now: Instant, show_effects: bool) -> Line {
        let g = theme.glyphs;
        let mut l = Line::new();
        if show_effects && self.state == StepState::Pending {
            match self.effect {
                Some(SideEffect::Reversible) => {
                    l.add(
                        format!("{} reversible", g.checkpoint),
                        theme.style(Role::Rewind),
                    );
                }
                Some(SideEffect::Compensable) => l.add("no checkpoint", theme.style(Role::Warn)),
                Some(SideEffect::Irreversible) => {
                    l.add("irreversible", theme.style(Role::Surprise))
                }
                _ => {}
            }
            return l;
        }
        let cp = if self.checkpoint { g.checkpoint } else { " " };
        let cp_st = theme.style(Role::Rewind);
        let dur = match self.state {
            StepState::Running => self
                .started
                .map(|s| fmt_duration(now.duration_since(s).as_millis() as u64)),
            StepState::Undone => Some("undone".to_owned()),
            StepState::Skipped => Some("skipped".to_owned()),
            _ => self.duration_ms.map(fmt_duration),
        };
        let Some(dur) = dur else { return l };
        if self.checkpoint || !dur.is_empty() {
            l.add(cp, cp_st);
            l.add(" ", Style::PLAIN);
            let st = match self.state {
                StepState::Undone | StepState::Skipped => theme.style(Role::Dim),
                _ => theme.style(Role::Muted),
            };
            l.add(format!("{dur:>6}"), st);
        }
        l
    }
}

fn pad(s: &str, w: usize) -> String {
    let sw = str_width(s);
    if sw >= w {
        s.to_owned()
    } else {
        format!("{s}{}", " ".repeat(w - sw))
    }
}

fn one_line(s: &str) -> String {
    sanitize(s).lines().next().unwrap_or("").to_owned()
}

/// What a step acts on, without its verb.
pub fn target_of(a: &Action) -> String {
    let t = match a {
        Action::Read {
            path,
            lines: Some(r),
        } => format!("{path}:{}-{}", r.start, r.end),
        Action::Read { path, lines: None } => path.clone(),
        Action::Shell { cmd, .. } => {
            let first = cmd.lines().next().unwrap_or("");
            if cmd.lines().count() > 1 {
                format!("{first} …")
            } else {
                first.to_owned()
            }
        }
        Action::Edit { path, .. } | Action::Write { path, .. } => path.clone(),
        Action::Finish { summary } => summary.clone(),
        Action::Custom { args, .. } => args
            .values()
            .find_map(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| {
                args.iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            }),
    };
    sanitize(&t)
}

/// The compact human form of a step's prediction.
pub fn predict(step: &Step) -> String {
    if matches!(step.action, Action::Finish { .. })
        && step.expect.as_ref().is_none_or(Expect::is_empty)
    {
        return "final checks".into();
    }
    let Some(e) = &step.expect else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(code) = e.exit {
        parts.push(format!("exit {code}"));
    }
    if e.exit_nonzero == Some(true) {
        parts.push("fails".into());
    }
    if let Some(c) = &e.contains {
        parts.extend(items(c).into_iter().map(|s| format!("has {}", quote(s))));
    }
    if let Some(c) = &e.not_contains {
        parts.extend(items(c).into_iter().map(|s| format!("no {}", quote(s))));
    }
    if let Some(m) = &e.matches {
        parts.push(format!("/{}/", truncate_str(m, 24, "…")));
    }
    if let Some(t) = &e.tests {
        match t.pass.len() {
            0 => {}
            1 => parts.push(format!("{} passes", short_test(&t.pass[0]))),
            n => parts.push(format!("{n} tests pass")),
        }
        match t.fail.len() {
            0 => {}
            1 => parts.push(format!("{} fails", short_test(&t.fail[0]))),
            n => parts.push(format!("{n} tests fail")),
        }
    }
    if let Some(n) = e.applied {
        parts.push(if n == 1 {
            "1 match".into()
        } else {
            format!("{n} matches")
        });
    }
    match &e.file_exists {
        Some(FileExists::Flag(true)) => parts.push("exists".into()),
        Some(FileExists::Flag(false)) => parts.push("absent".into()),
        Some(FileExists::Path(p)) => parts.push(format!("{p} exists")),
        None => {}
    }
    if let Some(n) = e.max_lines_changed {
        parts.push(format!("≤{n} lines"));
    }
    for (k, v) in &e.custom {
        match v.as_str() {
            Some(text) => parts.push(format!("{k} {}", quote(text))),
            None => parts.push(format!("{k} {v}")),
        }
    }
    sanitize(&parts.join(", "))
}

fn items(s: &StrOrList) -> Vec<&str> {
    s.items()
}

fn quote(s: &str) -> String {
    format!("\"{}\"", truncate_str(&s.replace('\n', "⏎"), 28, "…"))
}

fn short_test(name: &str) -> String {
    let last = name.rsplit("::").next().unwrap_or(name);
    truncate_str(last, 28, "…")
}

/// `0.4s`, `12.3s`, `1m 04s`, `1h 02m`.
pub fn fmt_duration(ms: u64) -> String {
    if ms < 100 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if ms < 3_600_000 {
        format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1000)
    } else {
        format!("{}h {:02}m", ms / 3_600_000, (ms % 3_600_000) / 60_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorDepth, Glyphs};
    use prometheus_protocol::{CheckpointId, PredicateResult};

    fn chain() -> Chain {
        let src = r#"{"note":"Fix login: refresh expired tokens","atomic":true,"steps":[
          {"id":"s1","do":"edit","path":"src/auth/session.py","find":"a","replace":"b","expect":{"applied":1}},
          {"id":"s2","do":"shell","cmd":"pytest tests/test_login.py -q","expect":{"exit":0,"contains":"passed"}},
          {"id":"s3","do":"shell","cmd":"pytest -q","expect":{"exit":0,"not_contains":"FAILED"}},
          {"id":"s4","do":"finish","summary":"Expired tokens refresh"}]}"#;
        serde_json::from_str(src).unwrap()
    }

    fn texts(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.plain_text().trim_end().to_owned())
            .collect()
    }

    fn theme() -> Theme {
        Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE)
    }

    fn report(id: &str, status: StepStatus, ms: u64) -> StepReport {
        StepReport {
            id: id.into(),
            kind: StepKind::Shell,
            verb: "shell".into(),
            summary: String::new(),
            status,
            predicates: vec![],
            duration_ms: ms,
            checkpoint: None,
            output: None,
        }
    }

    #[test]
    fn predictions_are_compact() {
        let c = chain();
        let p: Vec<String> = c.steps.iter().map(predict).collect();
        assert_eq!(
            p,
            vec![
                "1 match",
                "exit 0, has \"passed\"",
                "exit 0, no \"FAILED\"",
                "final checks"
            ]
        );
    }

    #[test]
    fn plan_renders_all_steps_pending() {
        let now = Instant::now();
        let v = ChainView::new("c2", &chain(), now);
        let out = texts(&v.render(&theme(), 80, now, RailOpts::default()));
        assert!(out[0].starts_with("  ▸ c2  Fix login: refresh expired tokens  "));
        assert!(
            out[0].ends_with("atomic") && out[0].chars().count() <= 80,
            "{}",
            out[0]
        );
        // the tag lines up with the right edge of the step rows' meta column
        let rail_w = v
            .render(&theme(), 80, now, RailOpts::default())
            .iter()
            .skip(1)
            .map(Line::width)
            .max()
            .unwrap();
        assert!(out[0].chars().count() >= rail_w.saturating_sub(8));
        assert_eq!(
            out[1],
            "    ○ s1 edit   src/auth/session.py            1 match"
        );
        assert_eq!(
            out[2],
            "    ○ s2 shell  pytest tests/test_login.py -q  exit 0, has \"passed\""
        );
        assert_eq!(out.len(), 5);
        for l in v.render(&theme(), 80, now, RailOpts::default()) {
            assert!(l.width() <= 80);
        }
    }

    #[test]
    fn running_step_shows_elapsed_and_tail() {
        let t0 = Instant::now();
        let mut v = ChainView::new("c2", &chain(), t0);
        v.checkpointed("s1");
        v.step_finished(
            &StepReport {
                checkpoint: Some(CheckpointId("x".into())),
                ..report("s1", StepStatus::Passed, 120)
            },
            t0,
        );
        v.step_started("s2", t0);
        v.output("s2", "collecting ...\ntests/test_login.py ..");
        let out = texts(&v.render(
            &theme(),
            80,
            t0 + Duration::from_millis(2300),
            RailOpts::default(),
        ));
        assert!(out[1].starts_with("    ✓ s1 edit"), "{}", out[1]);
        assert!(out[1].ends_with("⟲   0.1s"), "{}", out[1]);
        assert!(out[2].ends_with("2.3s"), "{}", out[2]);
        assert_eq!(out[3].trim(), "│ collecting ...");
        assert_eq!(out[4].trim(), "│ tests/test_login.py ..");
    }

    #[test]
    fn surprise_and_rollback_render_expected_vs_got() {
        let t0 = Instant::now();
        let mut v = ChainView::new("c2", &chain(), t0);
        v.step_finished(&report("s1", StepStatus::Passed, 100), t0);
        v.step_finished(&report("s2", StepStatus::Passed, 2400), t0);
        let mut r3 = report("s3", StepStatus::Surprised, 6800);
        r3.predicates = vec![PredicateResult::fail("exit", "exit 0", "exit 1")];
        v.step_finished(&r3, t0);
        v.surprise(
            "s3",
            "exit 0",
            "exit 1\n1 failed: test_api.py::test_refresh_rate_limit",
            t0,
        );
        v.rolled_back("restored to before s1 (atomic chain)");
        let mut final_steps = vec![
            report("s1", StepStatus::RolledBack, 100),
            report("s2", StepStatus::RolledBack, 2400),
            report("s3", StepStatus::Surprised, 6800),
            report("s4", StepStatus::Skipped, 0),
        ];
        final_steps[2].predicates = vec![PredicateResult::fail("exit", "exit 0", "exit 1")];
        v.finish(&ChainReport {
            chain_id: "c2".into(),
            note: String::new(),
            atomic: true,
            steps: final_steps,
            outcome: ChainOutcome::Surprise {
                step_id: "s3".into(),
                workspace: "restored".into(),
            },
            duration_ms: 9400,
            model_text: String::new(),
        });
        let out = texts(&v.render(
            &theme(),
            100,
            t0 + Duration::from_secs(5),
            RailOpts::default(),
        ));
        assert!(out[1].starts_with("    ↩ s1"), "{}", out[1]);
        assert!(out[1].ends_with("undone"), "{}", out[1]);
        assert!(out[3].starts_with("    ✗ s3"));
        assert_eq!(out[4].trim(), "expected exit 0  got exit 1");
        assert_eq!(
            out[5].trim(),
            "1 failed: test_api.py::test_refresh_rate_limit"
        );
        assert!(out[6].starts_with("    – s4"), "{}", out[6]);
        assert_eq!(out[7].trim(), "↩ restored to before s1 (atomic chain)");
        assert_eq!(
            out[8].trim(),
            "2/4 as expected · surprise at s3 · 2 turns saved · back to the model · 9.4s"
        );
        // the failure is listed once even though it arrived twice
        assert_eq!(v.steps[2].failures.len(), 1);
    }

    #[test]
    fn narrow_terminals_move_predictions_below() {
        let now = Instant::now();
        let v = ChainView::new("c2", &chain(), now);
        let lines = v.render(&theme(), 44, now, RailOpts::default());
        let out = texts(&lines);
        assert_eq!(out[1], "    ○ s1 edit   src/auth/session…");
        assert_eq!(out[2].trim(), "1 match");
        assert!(lines.iter().all(|l| l.width() <= 44));
    }

    #[test]
    fn very_narrow_never_overflows() {
        let now = Instant::now();
        let v = ChainView::new("c2", &chain(), now);
        for w in [10, 20, 30, 50, 79, 200] {
            for l in v.render(&theme(), w, now, RailOpts::default()) {
                assert!(l.width() <= w, "width {w}: {:?}", l.plain_text());
            }
        }
    }

    #[test]
    fn durations_format() {
        assert_eq!(fmt_duration(40), "40ms");
        assert_eq!(fmt_duration(120), "0.1s");
        assert_eq!(fmt_duration(12_340), "12.3s");
        assert_eq!(fmt_duration(64_000), "1m 04s");
        assert_eq!(fmt_duration(3_720_000), "1h 02m");
    }
}
