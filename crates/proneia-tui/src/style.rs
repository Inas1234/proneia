//! A tiny styled-text model: spans of text with a resolved style, grouped
//! into lines. Everything the renderer draws is a `Line`; layout code builds
//! them and tests read them back as plain text.

use std::fmt::Write as _;

use crossterm::Command;
use crossterm::style::{Attribute, Color, SetAttribute, SetForegroundColor};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// A resolved style. Colors are already mapped to the terminal's depth.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
}

impl Style {
    pub const PLAIN: Style = Style {
        fg: None,
        bold: false,
        dim: false,
        italic: false,
        underline: false,
        reverse: false,
    };

    pub fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    pub fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    fn is_plain(&self) -> bool {
        *self == Style::PLAIN
    }

    /// Append the SGR sequence that switches from plain to this style.
    fn write_ansi(&self, out: &mut String) {
        if let Some(c) = self.fg {
            let _ = SetForegroundColor(c).write_ansi(out);
        }
        let attrs = [
            (self.bold, Attribute::Bold),
            (self.dim, Attribute::Dim),
            (self.italic, Attribute::Italic),
            (self.underline, Attribute::Underlined),
            (self.reverse, Attribute::Reverse),
        ];
        for (on, a) in attrs {
            if on {
                let _ = SetAttribute(a).write_ansi(out);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

impl Span {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }

    pub fn plain(text: impl Into<String>) -> Self {
        Self::new(text, Style::PLAIN)
    }

    pub fn width(&self) -> usize {
        str_width(&self.text)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line {
    pub spans: Vec<Span>,
}

impl Line {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_spans(spans: Vec<Span>) -> Self {
        Self { spans }
    }

    pub fn styled(text: impl Into<String>, style: Style) -> Self {
        Self {
            spans: vec![Span::new(text, style)],
        }
    }

    /// Builder: append a span.
    pub fn push(mut self, text: impl Into<String>, style: Style) -> Self {
        self.add(text, style);
        self
    }

    pub fn add(&mut self, text: impl Into<String>, style: Style) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.spans.last_mut()
            && last.style == style
        {
            last.text.push_str(&text);
            return;
        }
        self.spans.push(Span::new(text, style));
    }

    pub fn extend(&mut self, other: Line) {
        for s in other.spans {
            self.add(s.text, s.style);
        }
    }

    pub fn width(&self) -> usize {
        self.spans.iter().map(Span::width).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.spans.iter().all(|s| s.text.is_empty())
    }

    /// The text without styling (tests, plain mode).
    pub fn plain_text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    /// Pad with spaces up to `width` columns.
    pub fn pad_to(&mut self, width: usize) {
        let w = self.width();
        if w < width {
            self.add(" ".repeat(width - w), Style::PLAIN);
        }
    }

    /// Cut to at most `width` columns, ending with `ellipsis` if anything
    /// was removed. Wide characters are never split.
    pub fn truncate(&self, width: usize, ellipsis: &str) -> Line {
        if self.width() <= width {
            return self.clone();
        }
        let ell_w = str_width(ellipsis);
        let budget = width.saturating_sub(ell_w);
        let mut out = Line::new();
        let mut used = 0;
        let mut last_style = Style::PLAIN;
        'outer: for span in &self.spans {
            let mut buf = String::new();
            for ch in span.text.chars() {
                let cw = ch.width().unwrap_or(0);
                if used + cw > budget {
                    out.add(buf, span.style);
                    last_style = span.style;
                    break 'outer;
                }
                used += cw;
                buf.push(ch);
            }
            last_style = span.style;
            out.add(buf, span.style);
        }
        if width >= ell_w {
            out.add(ellipsis, last_style);
        }
        out
    }

    /// Serialize with ANSI styling. Every styled span resets afterwards so a
    /// line never leaks style into the next.
    pub fn to_ansi(&self) -> String {
        let mut out = String::new();
        for span in &self.spans {
            if span.text.is_empty() {
                continue;
            }
            if span.style.is_plain() {
                out.push_str(&span.text);
            } else {
                span.style.write_ansi(&mut out);
                out.push_str(&span.text);
                let _ = write!(out, "\x1b[0m");
            }
        }
        out
    }
}

/// Display width of a string in terminal columns.
pub fn str_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Cut a plain string to `width` columns with an ellipsis.
pub fn truncate_str(s: &str, width: usize, ellipsis: &str) -> String {
    if str_width(s) <= width {
        return s.to_owned();
    }
    let budget = width.saturating_sub(str_width(ellipsis));
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > budget {
            break;
        }
        used += cw;
        out.push(ch);
    }
    out.push_str(ellipsis);
    out
}

/// Keep the end of a string within `width` columns (`…tail`).
pub fn truncate_str_start(s: &str, width: usize, ellipsis: &str) -> String {
    if str_width(s) <= width {
        return s.to_owned();
    }
    let budget = width.saturating_sub(str_width(ellipsis));
    let mut rev: Vec<char> = Vec::new();
    let mut used = 0;
    for ch in s.chars().rev() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > budget {
            break;
        }
        used += cw;
        rev.push(ch);
    }
    let mut out = String::from(ellipsis);
    out.extend(rev.into_iter().rev());
    out
}

/// Remove ANSI escape sequences and control characters from tool output so
/// it cannot move the cursor or restyle the UI.
pub fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // CSI: ESC [ ... final byte in @..~ ; OSC: ESC ] ... BEL or ESC \
                match chars.peek() {
                    Some('[') => {
                        chars.next();
                        for n in chars.by_ref() {
                            if ('@'..='~').contains(&n) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        chars.next();
                        while let Some(n) = chars.next() {
                            if n == '\x07' {
                                break;
                            }
                            if n == '\x1b' {
                                chars.next();
                                break;
                            }
                        }
                    }
                    _ => {
                        chars.next();
                    }
                }
            }
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_keeps_width_and_adds_ellipsis() {
        let l = Line::new()
            .push("hello ", Style::PLAIN)
            .push("world", Style::PLAIN.bold());
        let t = l.truncate(8, "…");
        assert_eq!(t.plain_text(), "hello w…");
        assert_eq!(t.width(), 8);
        assert_eq!(l.truncate(20, "…"), l);
    }

    #[test]
    fn truncate_never_splits_wide_chars() {
        let l = Line::styled("日本語テキスト", Style::PLAIN);
        let t = l.truncate(6, "…");
        assert!(t.width() <= 6);
        assert_eq!(t.plain_text(), "日本…");
    }

    #[test]
    fn truncate_start_keeps_tail() {
        assert_eq!(
            truncate_str_start("/very/long/path/file.rs", 10, "…"),
            "…h/file.rs"
        );
    }

    #[test]
    fn sanitize_strips_escapes_and_controls() {
        assert_eq!(sanitize("\x1b[31mred\x1b[0m ok\r"), "red ok");
        assert_eq!(sanitize("a\x1b]0;title\x07b"), "ab");
        assert_eq!(sanitize("x\ty"), "x    y");
    }

    #[test]
    fn adjacent_same_style_spans_merge() {
        let mut l = Line::new();
        l.add("a", Style::PLAIN);
        l.add("b", Style::PLAIN);
        assert_eq!(l.spans.len(), 1);
    }
}
