//! Light markdown for assistant prose: headings, lists, quotes, fenced
//! code, `code`, **bold**, *italic* and links. Rendered line by line so
//! streamed text can be committed as soon as a line is complete.

use crate::style::{Line, Style, sanitize, str_width};
use crate::theme::{Role, Theme};
use crate::wrap::{indent, wrap};

/// Left margin of rendered prose. The caller adds the speaker mark or hang.
pub const PROSE_INDENT: usize = 0;

#[derive(Debug, Default, Clone)]
pub struct MdState {
    in_fence: bool,
}

/// Render a whole document.
pub fn render(text: &str, theme: &Theme, width: usize) -> Vec<Line> {
    let mut st = MdState::default();
    let mut out = Vec::new();
    for line in text.trim_end_matches('\n').lines() {
        out.extend(render_line(line, &mut st, theme, width));
    }
    out
}

/// Render one source line, updating fence state.
pub fn render_line(src: &str, st: &mut MdState, theme: &Theme, width: usize) -> Vec<Line> {
    let src = sanitize(src);
    let g = theme.glyphs;
    let trimmed = src.trim_start();
    let base = indent(PROSE_INDENT);

    if trimmed.starts_with("```") {
        st.in_fence = !st.in_fence;
        // The fence itself becomes a short faint rule so code blocks have edges.
        let lang = trimmed.trim_start_matches('`').trim();
        let mut l = base.clone().push(g.quote, theme.style(Role::Faint));
        if st.in_fence && !lang.is_empty() {
            l.add(format!(" {lang}"), theme.style(Role::Muted));
        }
        return vec![l];
    }
    if st.in_fence {
        // Code is never re-wrapped; it is cut at the edge instead.
        let l = base
            .push(g.quote, theme.style(Role::Faint))
            .push(" ", Style::PLAIN)
            .push(src.clone(), theme.style(Role::Code));
        return vec![l.truncate(width, g.ellipsis)];
    }
    if trimmed.is_empty() {
        return vec![Line::new()];
    }

    // Headings.
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
        let body = inline(trimmed[hashes..].trim(), theme, theme.style(Role::Heading));
        return wrap(&body, width, &base, &base);
    }
    // Horizontal rule.
    if trimmed.len() >= 3
        && (trimmed.chars().all(|c| c == '-') || trimmed.chars().all(|c| c == '*'))
    {
        let n = width.saturating_sub(PROSE_INDENT).min(24);
        return vec![base.push(g.rule.repeat(n), theme.style(Role::Faint))];
    }
    let lead = str_width(&src) - str_width(trimmed);
    let nest = PROSE_INDENT + lead.min(8);
    let text_style = theme.style(Role::Text);
    // Bullets.
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            let first = indent(nest)
                .push(g.bullet, theme.style(Role::Accent))
                .push(" ", Style::PLAIN);
            let hang = indent(nest + str_width(g.bullet) + 1);
            return wrap(&inline(rest, theme, text_style), width, &first, &hang);
        }
    }
    // Numbered lists.
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && digits < 4 && trimmed[digits..].starts_with(". ") {
        let num = &trimmed[..digits + 1];
        let first = indent(nest)
            .push(num, theme.style(Role::Accent))
            .push(" ", Style::PLAIN);
        let hang = indent(nest + str_width(num) + 1);
        return wrap(
            &inline(&trimmed[digits + 2..], theme, text_style),
            width,
            &first,
            &hang,
        );
    }
    // Quotes.
    if let Some(rest) = trimmed.strip_prefix('>') {
        let first = base
            .clone()
            .push(g.quote, theme.style(Role::Faint))
            .push(" ", Style::PLAIN);
        return wrap(
            &inline(rest.trim_start(), theme, theme.style(Role::Muted)),
            width,
            &first,
            &first,
        );
    }
    wrap(
        &inline(trimmed, theme, text_style),
        width,
        &indent(nest),
        &indent(nest),
    )
}

/// Inline spans: `code`, **bold**, *italic* / _italic_, [text](url).
pub fn inline(s: &str, theme: &Theme, base: Style) -> Line {
    let mut out = Line::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut buf = String::new();
    let mut bold = false;
    let mut italic = false;
    let cur = |bold: bool, italic: bool| {
        let mut st = base;
        if bold {
            st.bold = true;
        }
        if italic {
            st.italic = true;
        }
        st
    };
    let find = |from: usize, pat: &[char]| -> Option<usize> {
        (from..chars.len().saturating_sub(pat.len() - 1)).find(|&j| chars[j..j + pat.len()] == *pat)
    };
    while i < chars.len() {
        let c = chars[i];
        if c == '`'
            && let Some(end) = find(i + 1, &['`'])
        {
            out.add(std::mem::take(&mut buf), cur(bold, italic));
            let code: String = chars[i + 1..end].iter().collect();
            out.add(code, theme.style(Role::Code));
            i = end + 1;
            continue;
        }
        if c == '*'
            && chars.get(i + 1) == Some(&'*')
            && (bold || find(i + 2, &['*', '*']).is_some())
        {
            out.add(std::mem::take(&mut buf), cur(bold, italic));
            bold = !bold;
            i += 2;
            continue;
        }
        let word_edge = |j: usize| j == 0 || !chars[j - 1].is_alphanumeric();
        if (c == '*' || c == '_')
            && (italic
                || (word_edge(i)
                    && chars.get(i + 1).is_some_and(|n| !n.is_whitespace())
                    && find(i + 1, &[c]).is_some()))
        {
            out.add(std::mem::take(&mut buf), cur(bold, italic));
            italic = !italic;
            i += 1;
            continue;
        }
        if c == '['
            && let Some(close) = find(i + 1, &[']'])
            && chars.get(close + 1) == Some(&'(')
            && let Some(paren) = find(close + 2, &[')'])
        {
            out.add(std::mem::take(&mut buf), cur(bold, italic));
            let text: String = chars[i + 1..close].iter().collect();
            let url: String = chars[close + 2..paren].iter().collect();
            let mut link = cur(bold, italic);
            link.underline = true;
            out.add(text, link);
            out.add(format!(" ({url})"), theme.style(Role::Muted));
            i = paren + 1;
            continue;
        }
        buf.push(c);
        i += 1;
    }
    out.add(buf, cur(bold, italic));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorDepth, Glyphs};

    fn theme() -> Theme {
        Theme::builtin("ember", ColorDepth::TrueColor, &Glyphs::UNICODE)
    }

    fn plain(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::plain_text).collect()
    }

    #[test]
    fn inline_styles_are_parsed() {
        let t = theme();
        let l = inline(
            "use `cargo test` and **not** *that*",
            &t,
            t.style(Role::Text),
        );
        assert_eq!(l.plain_text(), "use cargo test and not that");
        assert!(
            l.spans
                .iter()
                .any(|s| s.text == "cargo test" && s.style == t.style(Role::Code))
        );
        assert!(l.spans.iter().any(|s| s.text == "not" && s.style.bold));
        assert!(l.spans.iter().any(|s| s.text == "that" && s.style.italic));
    }

    #[test]
    fn snake_case_is_not_italic() {
        let t = theme();
        let l = inline("call refresh_token_if_expired now", &t, t.style(Role::Text));
        assert!(l.spans.iter().all(|s| !s.style.italic));
        assert_eq!(l.plain_text(), "call refresh_token_if_expired now");
    }

    #[test]
    fn unclosed_markers_stay_literal() {
        let t = theme();
        assert_eq!(
            inline("2 * 3 = 6", &t, Style::PLAIN).plain_text(),
            "2 * 3 = 6"
        );
        assert_eq!(inline("a `tick", &t, Style::PLAIN).plain_text(), "a `tick");
    }

    #[test]
    fn blocks_render_with_glyphs_and_hanging_indent() {
        let t = theme();
        let out = render(
            "# Plan\n- first item that is long enough to wrap\n1. one\n\n```rust\nlet x = 1;\n```",
            &t,
            24,
        );
        assert_eq!(
            plain(&out),
            vec![
                "Plan",
                "• first item that is",
                "  long enough to wrap",
                "1. one",
                "",
                "│ rust",
                "│ let x = 1;",
                "│",
            ]
        );
    }

    #[test]
    fn links_show_their_target() {
        let t = theme();
        let l = inline("see [docs](https://x.dev)", &t, Style::PLAIN);
        assert_eq!(l.plain_text(), "see docs (https://x.dev)");
    }
}
