//! Box frames drawn in a foreground role; never a background fill.

use crate::style::{Line, Style};
use crate::theme::Theme;

/// Display cells available for content inside a `boxed` frame.
pub fn boxed_rows_inner_width(width: usize) -> usize {
    width.saturating_sub(4)
}

/// Wrap `body` in a rounded frame exactly `width` cells wide. Returns
/// `body.len() + 2` rows. Short rows are padded, long ones truncated with the
/// theme's ellipsis.
pub fn boxed(
    t: &Theme,
    width: usize,
    border: Style,
    title: Option<Line>,
    body: &[Line],
) -> Vec<Line> {
    let g = t.glyphs;
    let inner = boxed_rows_inner_width(width);
    let mut rows = Vec::with_capacity(body.len() + 2);

    let mut top = Line::new().push(format!("{}{}", g.box_tl, g.box_h), border);
    if let Some(title) = title {
        // Cells left for the title: width minus corners, "─ " and " ─", at least one rule.
        let avail = width.saturating_sub(7);
        top.add(" ", border);
        top.extend(title.truncate(avail, g.ellipsis));
        top.add(" ", border);
        top.add(g.box_h, border);
    }
    let fill = width.saturating_sub(top.width() + 1);
    top.add(g.box_h.repeat(fill), border);
    top.add(g.box_tr, border);
    rows.push(fit(top, width, g.ellipsis));

    for line in body {
        let mut l = line.truncate(inner, g.ellipsis);
        l.pad_to(inner);
        let mut row = Line::new().push(format!("{} ", g.box_v), border);
        row.extend(l);
        row.add(format!(" {}", g.box_v), border);
        rows.push(row);
    }

    let bottom = Line::new().push(
        format!(
            "{}{}{}",
            g.box_bl,
            g.box_h.repeat(width.saturating_sub(2)),
            g.box_br
        ),
        border,
    );
    rows.push(bottom);
    rows
}

fn fit(mut l: Line, width: usize, ellipsis: &str) -> Line {
    if l.width() > width {
        l = l.truncate(width, ellipsis);
    }
    l.pad_to(width);
    l
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorDepth, Glyphs, Role};

    fn theme(g: &'static Glyphs) -> Theme {
        Theme::builtin("ember", ColorDepth::TrueColor, g)
    }

    #[test]
    fn boxed_rows_are_exact_width() {
        let t = theme(&Glyphs::UNICODE);
        for w in [20, 68, 100] {
            let body = vec![
                Line::styled("short", Style::PLAIN),
                Line::styled("x".repeat(200), Style::PLAIN),
                Line::new(),
            ];
            for title in [None, Some(Line::styled("Run chain c2?", Style::PLAIN))] {
                let rows = boxed(&t, w, t.style(Role::Faint), title, &body);
                assert_eq!(rows.len(), 5);
                for r in &rows {
                    assert_eq!(r.width(), w, "{:?}", r.plain_text());
                }
            }
        }
    }

    #[test]
    fn title_sits_in_top_border() {
        let t = theme(&Glyphs::UNICODE);
        let rows = boxed(
            &t,
            40,
            Style::PLAIN,
            Some(Line::styled("Run chain c2?", Style::PLAIN)),
            &[],
        );
        assert!(rows[0].plain_text().starts_with("╭─ Run chain c2? ─"));
        assert!(rows[0].plain_text().ends_with('╮'));
        assert!(rows[1].plain_text().starts_with('╰'));
    }

    #[test]
    fn long_body_is_truncated_with_ellipsis() {
        let t = theme(&Glyphs::UNICODE);
        let rows = boxed(
            &t,
            20,
            Style::PLAIN,
            None,
            &[Line::styled("y".repeat(50), Style::PLAIN)],
        );
        assert_eq!(rows[1].plain_text(), format!("│ {}… │", "y".repeat(15)));
    }

    #[test]
    fn ascii_frame_uses_plus_and_dash() {
        let t = theme(&Glyphs::ASCII);
        let rows = boxed(
            &t,
            20,
            Style::PLAIN,
            Some(Line::styled("hi", Style::PLAIN)),
            &[Line::styled("a", Style::PLAIN)],
        );
        assert!(rows[0].plain_text().starts_with("+- "));
        assert_eq!(rows[1].plain_text(), "| a                |");
        assert!(rows[2].plain_text().starts_with("+--"));
        assert_eq!(boxed_rows_inner_width(20), 16);
    }
}
