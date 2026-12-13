//! The status rows under the input box. Row 1 says where the session runs
//! (model, folder, branch, permission mode); row 2 holds the session ledger,
//! or the keys before the first task. Under ~70 columns both fold into one.
//!
//! Every builder fits its row to `w` columns by dropping the least
//! important segments first, so a row never needs truncating mid-word
//! unless a single segment is wider than the screen.

use proneia_protocol::SessionStats;
use proneia_protocol::config::PermissionMode;

use crate::SessionInfo;
use crate::app::{fmt_tokens, savings_bar, short_home};
use crate::style::{Line, Style, sanitize, str_width, truncate_str, truncate_str_start};
use crate::theme::{Role, Theme};
use crate::wrap::indent;

/// Below this terminal width the two status rows fold into one.
pub const FOLD_BELOW: usize = 70;

/// Columns before the first segment.
const LEAD: usize = 2;
/// Least space between the left segments and the right-aligned one.
const GAP: usize = 3;

/// One piece of a status row. Higher `prio` gives way first; a segment
/// with a `short` form shrinks to it (taking the short form's priority)
/// before it is dropped.
struct Seg {
    prio: u8,
    /// Separator before this segment when it is not the first.
    sep: &'static str,
    line: Line,
    short: Option<(u8, Line)>,
}

impl Seg {
    fn new(prio: u8, sep: &'static str, line: Line) -> Self {
        Self {
            prio,
            sep,
            line,
            short: None,
        }
    }

    fn or_short(mut self, prio: u8, line: Line) -> Self {
        self.short = Some((prio, line));
        self
    }
}

fn row_width(left: &[Seg], right: Option<&Seg>) -> usize {
    let l: usize = left
        .iter()
        .enumerate()
        .map(|(i, s)| s.line.width() + if i > 0 { str_width(s.sep) } else { 0 })
        .sum();
    LEAD + l + right.map_or(0, |r| GAP + r.line.width())
}

/// Lay out `left` segments from column 2 and `right` flush with column
/// `w`, giving way by priority until the row fits.
fn compose(t: &Theme, w: usize, mut left: Vec<Seg>, mut right: Option<Seg>) -> Line {
    while row_width(&left, right.as_ref()) > w && left.len() + usize::from(right.is_some()) > 1 {
        let worst_left = left
            .iter()
            .enumerate()
            .max_by_key(|(i, s)| (s.prio, *i))
            .map(|(i, s)| (i, s.prio));
        let right_prio = right.as_ref().map(|r| r.prio);
        match (worst_left, right_prio) {
            (Some((_, lp)), Some(rp)) if rp > lp => give_way_right(&mut right),
            (Some((i, _)), _) => {
                let s = &mut left[i];
                if let Some((prio, short)) = s.short.take() {
                    s.prio = prio;
                    s.line = short;
                } else {
                    left.remove(i);
                }
            }
            (None, Some(_)) => give_way_right(&mut right),
            (None, None) => break,
        }
    }
    let mut l = indent(LEAD);
    for (i, s) in left.into_iter().enumerate() {
        if i > 0 {
            l.add(s.sep, Style::PLAIN);
        }
        l.extend(s.line);
    }
    if let Some(r) = right {
        let rw = r.line.width();
        if l.width() > LEAD {
            l.pad_to(w.saturating_sub(rw).max(l.width() + GAP));
        } else {
            l.pad_to(w.saturating_sub(rw));
        }
        l.extend(r.line);
    }
    l.truncate(w, t.glyphs.ellipsis)
}

fn give_way_right(right: &mut Option<Seg>) {
    if let Some(r) = right
        && let Some((prio, short)) = r.short.take()
    {
        r.prio = prio;
        r.line = short;
        return;
    }
    *right = None;
}

fn muted(t: &Theme, s: impl Into<String>) -> Line {
    Line::styled(s, t.style(Role::Muted))
}

/// `mode auto (shift+tab)`, or `! bypass (shift+tab)` in flare.
fn mode_label(t: &Theme, mode: PermissionMode, with_key: bool) -> Line {
    let mut l = if mode == PermissionMode::Autonomous {
        Line::styled("! bypass", t.style(Role::Surprise).bold())
    } else {
        muted(t, "mode ").push(mode.ui_name(), t.style(Role::Text).bold())
    };
    if with_key {
        l.add(" (shift+tab)", t.style(Role::Muted));
    }
    l
}

/// The last component of a path, for narrow rows.
fn basename(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(path)
}

/// A `SessionInfo` string made safe for one status row: escapes and
/// control characters go (as on the welcome card), newlines become spaces.
fn clean(s: &str) -> String {
    sanitize(s).replace('\n', " ").trim().to_owned()
}

fn branch_label(t: &Theme, branch: &str) -> Line {
    muted(t, "(")
        .push(branch, t.style(Role::Rewind))
        .push(")", t.style(Role::Muted))
}

/// Status row 1: `Opus 5.5 claude-code   ~/code/tokenly (main)` and the
/// mode flush right. The route gives way first, then the folder shrinks
/// to its last component, then the branch and folder go; the mode stays.
pub fn status_row_1(t: &Theme, w: usize, info: &SessionInfo, mode: PermissionMode) -> Line {
    let mut left = Vec::new();
    if !info.model_display.is_empty() {
        left.push(Seg::new(
            1,
            "",
            Line::styled(clean(&info.model_display), t.style(Role::Text)),
        ));
        if !info.route.is_empty() {
            left.push(Seg::new(6, " ", muted(t, clean(&info.route))));
        }
    }
    if !info.cwd.is_empty() {
        let full = clean(&short_home(&info.cwd));
        let base = basename(&full).to_owned();
        // A long path is cut from the start, keeping the folder name.
        let room = (w / 3).max(str_width(&base)).max(12);
        let shown = truncate_str_start(&full, room, t.glyphs.ellipsis);
        let cwd = Seg::new(5, "   ", Line::styled(shown, t.style(Role::Text)))
            .or_short(3, Line::styled(base, t.style(Role::Text)));
        left.push(cwd);
        if let Some(b) = info.branch.as_deref().filter(|b| !b.is_empty()) {
            left.push(Seg::new(4, " ", branch_label(t, &clean(b))));
        }
    }
    let right = Seg::new(2, "", mode_label(t, mode, true)).or_short(0, mode_label(t, mode, false));
    compose(t, w, left, Some(right))
}

/// Status row 2. Before the first task it lists keys; after, the ledger:
/// `calls 2   ▰▰▱▱▱ saved 3 (60%)   clean 100%   cap 6   ctx 14%   24.9k tokens`
/// with `? shortcuts` flush right.
pub fn status_row_2(
    t: &Theme,
    w: usize,
    stats: &SessionStats,
    cap: u32,
    ctx_pct: Option<u32>,
    started: bool,
) -> Line {
    status_row_2_with(t, w, stats, cap, ctx_pct, &[], started)
}

/// `5h 12%`, or `5h 80% (2h left)` once three quarters are used.
fn limit_label(t: &Theme, l: &proneia_protocol::UsageLimit, now: i64) -> Line {
    let used = l.used_pct.round().max(0.0) as u32;
    let role = if used >= 90 { Role::Surprise } else { Role::Text };
    let mut line = muted(t, format!("{} ", l.label)).push(format!("{used}%"), t.style(role));
    if used >= 75
        && let Some(at) = l.resets_at.filter(|at| *at > now)
    {
        let s = at - now;
        let left = if s >= 86_400 {
            format!("{}d", s / 86_400)
        } else if s >= 3_600 {
            format!("{}h", s / 3_600)
        } else {
            format!("{}m", (s / 60).max(1))
        };
        line.add(format!(" ({left} left)"), t.style(Role::Muted));
    }
    line
}

/// [`status_row_2`] with the provider's usage limits after `ctx`.
pub fn status_row_2_with(
    t: &Theme,
    w: usize,
    stats: &SessionStats,
    cap: u32,
    ctx_pct: Option<u32>,
    limits: &[proneia_protocol::UsageLimit],
    started: bool,
) -> Line {
    let text = |s: String| Line::styled(s, t.style(Role::Text));
    let shortcuts = Seg::new(3, "", muted(t, "? ").push("shortcuts", t.style(Role::Text)));
    if !started {
        let key = |prio: u8, k: &str, what: &str| {
            Seg::new(
                prio,
                "   ",
                muted(t, k).push(format!(" {what}"), t.style(Role::Text)),
            )
        };
        let left = vec![
            key(1, "enter", "send"),
            key(4, "shift+enter", "new line"),
            key(2, "/", "commands"),
        ];
        return compose(t, w, left, Some(shortcuts));
    }
    let s = stats;
    let mut left = vec![Seg::new(
        1,
        "   ",
        muted(t, "calls ").push(s.turns.to_string(), t.style(Role::Text)),
    )];
    let bar = savings_bar(t, s.turns, s.turns_saved, 16);
    if s.turns_saved > 0 {
        // The bar gives way before the numbers it draws.
        let saved = muted(t, "saved ").push(
            format!(
                "{} ({}%)",
                s.turns_saved,
                (s.savings_ratio() * 100.0).round() as u32
            ),
            t.style(Role::Pass),
        );
        let mut both = bar;
        both.add(" ", Style::PLAIN);
        both.extend(saved.clone());
        left.push(Seg::new(6, "   ", both).or_short(1, saved));
    } else if !bar.is_empty() {
        left.push(Seg::new(6, "   ", bar));
    }
    if s.chains > 0 {
        left.push(Seg::new(
            5,
            "   ",
            muted(t, "clean ").push(
                format!("{}%", (s.clean_rate() * 100.0).round() as u32),
                t.style(Role::Text),
            ),
        ));
    }
    if cap > 0 {
        left.push(Seg::new(
            2,
            "   ",
            muted(t, "cap ").push(cap.to_string(), t.style(Role::Text)),
        ));
    }
    if let Some(p) = ctx_pct {
        left.push(Seg::new(
            4,
            "   ",
            muted(t, "ctx ").push(format!("{p}%"), t.style(Role::Text)),
        ));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    for l in limits {
        left.push(Seg::new(4, "   ", limit_label(t, l, now)));
    }
    let tokens = s.input_tokens + s.cached_input_tokens + s.output_tokens;
    if tokens > 0 {
        left.push(Seg::new(
            7,
            "   ",
            text(fmt_tokens(tokens)).push(" tokens", t.style(Role::Muted)),
        ));
    }
    let shortcuts = Seg {
        prio: 8,
        ..shortcuts
    };
    compose(t, w, left, Some(shortcuts))
}

/// Both status rows folded into one for narrow terminals:
/// `Opus 5.5   tokenly (main) ▰▰▱▱▱ 3 saved   mode ask`.
pub fn status_folded(
    t: &Theme,
    w: usize,
    info: &SessionInfo,
    stats: &SessionStats,
    mode: PermissionMode,
    started: bool,
) -> Line {
    let mut left = Vec::new();
    if !info.model_display.is_empty() {
        left.push(Seg::new(
            2,
            "",
            Line::styled(clean(&info.model_display), t.style(Role::Text)),
        ));
    }
    if !info.cwd.is_empty() {
        let full = clean(&short_home(&info.cwd));
        left.push(Seg::new(
            4,
            "   ",
            Line::styled(basename(&full).to_owned(), t.style(Role::Text)),
        ));
        if let Some(b) = info.branch.as_deref().filter(|b| !b.is_empty()) {
            left.push(Seg::new(5, " ", branch_label(t, &clean(b))));
        }
    }
    let s = stats;
    if started && s.turns_saved > 0 {
        let saved = Line::styled(format!("{} saved", s.turns_saved), t.style(Role::Pass));
        let mut both = savings_bar(t, s.turns, s.turns_saved, 10);
        both.add(" ", Style::PLAIN);
        both.extend(saved.clone());
        left.push(Seg::new(7, " ", both).or_short(6, saved));
    }
    let right = Seg::new(0, "", mode_label(t, mode, false));
    compose(t, w, left, Some(right))
}

/// Background processes the agent started, above the status rows:
/// `background  web :5173 · api (exited 1)`, cut at the right edge.
pub fn background_row(t: &Theme, w: usize, labels: &[String]) -> Line {
    let head = "background  ";
    let text = labels.iter().map(|l| clean(l)).collect::<Vec<_>>().join(" · ");
    let room = w.saturating_sub(str_width(head)).max(1);
    muted(t, head).push(truncate_str(&text, room, t.glyphs.ellipsis), t.style(Role::Text))
}

/// The keys of a framed choice, in place of status row 2:
/// `press y / a / n, or ↑ ↓ and enter` with `esc declines` flush right.
/// The right side gives way first.
pub fn choice_hint(t: &Theme, w: usize, keys: &[char], esc: &str) -> Line {
    let g = t.glyphs;
    let mut left = muted(t, "press ");
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            left.add(" / ", t.style(Role::Muted));
        }
        left.add(k.to_string(), t.style(Role::Text));
    }
    left.add(
        format!(", or {} {} and enter", g.up, g.down),
        t.style(Role::Muted),
    );
    let right = Seg::new(2, "", muted(t, esc));
    compose(t, w, vec![Seg::new(1, "", left)], Some(right))
}

/// Keys for an open palette or picker, in place of both status rows:
/// `↑ ↓ choose   tab complete   enter run` with `esc close` flush right.
/// The later keys give way first, then `esc close`.
pub fn key_hint(t: &Theme, w: usize, keys: &[(&str, &str)], right: (&str, &str)) -> Line {
    let seg = |prio: u8, (k, what): (&str, &str)| {
        Seg::new(
            prio,
            "   ",
            muted(t, k).push(format!(" {what}"), t.style(Role::Text)),
        )
    };
    let left = keys
        .iter()
        .enumerate()
        .map(|(i, k)| seg(if i == 0 { 1 } else { i as u8 + 2 }, *k))
        .collect();
    compose(t, w, left, Some(seg(2, right)))
}

/// After a mode switch, in place of status row 2:
/// `auto  Runs what it can undo. …` with `shift+tab next` flush right.
pub fn mode_hint(t: &Theme, w: usize, mode: PermissionMode) -> Line {
    let mut left = if mode == PermissionMode::Autonomous {
        Line::styled("! bypass", t.style(Role::Surprise).bold())
    } else {
        Line::styled(mode.ui_name(), t.style(Role::Text).bold())
    };
    left.add(format!("  {}", mode.description()), t.style(Role::Text));
    let right = Seg::new(2, "", muted(t, "shift+tab").push(" next", t.style(Role::Text)));
    compose(t, w, vec![Seg::new(1, "", left)], Some(right))
}

/// A message (a hint or an error) in place of status row 2.
pub fn message_row(t: &Theme, w: usize, msg: &str, role: Role) -> Line {
    indent(LEAD).push(
        truncate_str(msg, w.saturating_sub(LEAD), t.glyphs.ellipsis),
        t.style(role),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorDepth, Glyphs};

    fn theme() -> Theme {
        Theme::builtin("ember", ColorDepth::None, &Glyphs::UNICODE)
    }

    fn info() -> SessionInfo {
        SessionInfo {
            model_display: "Opus 5.5".into(),
            route: "claude-code".into(),
            cwd: "/srv/code/tokenly".into(),
            branch: Some("fix/expired-refresh".into()),
            ..Default::default()
        }
    }

    #[test]
    fn background_row_lists_processes_and_fits() {
        let t = theme();
        let labels = vec!["web :5173".to_string(), "api\x1b[2J (exited 1)".to_string()];
        let text = background_row(&t, 80, &labels).plain_text();
        assert_eq!(text, "background  web :5173 · api (exited 1)");
        let narrow = background_row(&t, 20, &labels);
        assert!(narrow.width() <= 20, "{:?}", narrow.plain_text());
    }

    #[test]
    fn row_1_sanitizes_session_info() {
        let t = theme();
        let info = SessionInfo {
            model_display: "Opus\x1b[31m 5.5\n".into(),
            route: "claude\x07-code".into(),
            cwd: "/srv/\x1b]0;pwned\x07code/tok\renly".into(),
            branch: Some("main\x1b[2J".into()),
            ..Default::default()
        };
        let text = status_row_1(&t, 99, &info, PermissionMode::AskIrreversible).plain_text();
        assert!(!text.chars().any(|c| c.is_control()), "{text:?}");
        assert!(text.contains("Opus 5.5"), "{text:?}");
        assert!(text.contains("(main)"), "{text:?}");
        assert!(!text.contains("pwned"), "{text:?}");
        let stats = SessionStats::default();
        let folded = status_folded(&t, 60, &info, &stats, PermissionMode::AskIrreversible, false);
        let text = folded.plain_text();
        assert!(!text.chars().any(|c| c.is_control()), "{text:?}");
        assert!(text.contains("Opus 5.5"), "{text:?}");
    }

    #[test]
    fn row_1_matches_the_mockup() {
        let t = theme();
        let row = status_row_1(&t, 99, &info(), PermissionMode::AskIrreversible);
        let text = row.plain_text();
        assert!(
            text.starts_with("  Opus 5.5 claude-code   /srv/code/tokenly (fix/expired-refresh)   "),
            "{text}"
        );
        assert!(text.ends_with("mode auto (shift+tab)"), "{text}");
        assert_eq!(row.width(), 99);
    }

    #[test]
    fn row_1_gives_way_route_then_folder_then_branch() {
        let t = theme();
        let m = PermissionMode::AskMutating;
        let at = |w| status_row_1(&t, w, &info(), m).plain_text();
        assert!(
            at(87).contains("Opus 5.5 claude-code   /srv/code/tokenly"),
            "{}",
            at(87)
        );
        assert!(!at(80).contains("claude-code"), "{}", at(80));
        assert!(
            at(80).contains("/srv/code/tokenly (fix/expired-refresh)"),
            "{}",
            at(80)
        );
        assert!(
            at(66).contains("  Opus 5.5   tokenly (fix/expired-refresh)"),
            "{}",
            at(66)
        );
        assert!(
            at(45).contains("Opus 5.5   tokenly") && !at(45).contains("fix/"),
            "{}",
            at(45)
        );
        assert!(at(45).ends_with("mode ask (shift+tab)"), "{}", at(45));
        // Then the shift+tab hint goes; the mode stays flush right.
        assert!(at(30).starts_with("  Opus 5.5   "), "{}", at(30));
        assert!(at(30).ends_with(" mode ask"), "{}", at(30));
        assert_eq!(status_row_1(&t, 30, &info(), m).width(), 30);
        for w in [10, 20, 30, 45, 60, 70, 99] {
            let row = status_row_1(&t, w, &info(), m);
            assert!(row.width() <= w, "{w}: {}", row.plain_text());
            assert!(
                row.plain_text().contains("mode ask"),
                "{w}: {}",
                row.plain_text()
            );
        }
    }

    #[test]
    fn keys_before_the_first_task() {
        let t = theme();
        let s = SessionStats::default();
        let row = status_row_2(&t, 99, &s, 6, None, false).plain_text();
        assert!(
            row.starts_with("  enter send   shift+enter new line   / commands   "),
            "{row}"
        );
        assert!(row.ends_with("? shortcuts"), "{row}");
        let narrow = status_row_2(&t, 30, &s, 6, None, false);
        assert!(narrow.width() <= 30);
        assert!(narrow.plain_text().contains("enter send"));
    }

    #[test]
    fn folded_row_matches_the_mockup() {
        let t = theme();
        let s = SessionStats {
            turns: 2,
            turns_saved: 3,
            ..Default::default()
        };
        let row = status_folded(&t, 67, &info(), &s, PermissionMode::AskMutating, true);
        let text = row.plain_text();
        assert!(
            text.starts_with("  Opus 5.5   tokenly (fix/expired-refresh) ▰▰▱▱▱ 3 saved   "),
            "{text}"
        );
        assert!(text.ends_with("mode ask"), "{text}");
        for w in [10, 30, 40, 50] {
            let row = status_folded(&t, w, &info(), &s, PermissionMode::Autonomous, true);
            assert!(row.width() <= w, "{w}: {}", row.plain_text());
            assert!(
                row.plain_text().contains("! bypass"),
                "{w}: {}",
                row.plain_text()
            );
        }
    }

    #[test]
    fn ascii_rows_have_no_unicode() {
        let t = Theme::builtin("ember", ColorDepth::None, &Glyphs::ASCII);
        let s = SessionStats {
            turns: 2,
            turns_saved: 3,
            chains: 1,
            clean_chains: 1,
            ..Default::default()
        };
        for row in [
            status_row_1(&t, 99, &info(), PermissionMode::Autonomous),
            status_row_2(&t, 99, &s, 6, Some(14), true),
            status_folded(&t, 67, &info(), &s, PermissionMode::AskIrreversible, true),
        ] {
            assert!(row.plain_text().is_ascii(), "{}", row.plain_text());
        }
    }
}
