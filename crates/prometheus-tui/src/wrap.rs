//! Word wrapping for styled lines, with hanging indents.

use unicode_width::UnicodeWidthChar;

use crate::style::{Line, Span, Style, str_width};

/// Wrap `content` to `width` columns. The first output line starts with
/// `first`, every following line with `rest` (a hanging indent). Words longer
/// than a line are broken. Never returns an empty vector.
pub fn wrap(content: &Line, width: usize, first: &Line, rest: &Line) -> Vec<Line> {
    let mut out = Vec::new();
    let mut cur = first.clone();
    let mut cur_w = cur.width();
    let mut prefix_w = cur_w;
    let mut pending_space: Option<Span> = None;

    for tok in tokenize(content) {
        if tok.is_space {
            pending_space = tok.spans.into_iter().next();
            continue;
        }
        let tok_w: usize = tok.spans.iter().map(Span::width).sum();
        let space = pending_space.take();
        let space_w = space.as_ref().map_or(0, Span::width);
        let at_start = cur_w == prefix_w;
        if !at_start && cur_w + space_w + tok_w > width {
            out.push(std::mem::replace(&mut cur, rest.clone()));
            cur_w = rest.width();
            prefix_w = cur_w;
        } else if let Some(sp) = space
            && !at_start
        {
            cur_w += sp.width();
            cur.add(sp.text, sp.style);
        }
        if cur_w + tok_w <= width || width <= prefix_w {
            cur_w += tok_w;
            for sp in tok.spans {
                cur.add(sp.text, sp.style);
            }
            continue;
        }
        // Break a word that does not fit on an empty line.
        for sp in tok.spans {
            let mut buf = String::new();
            for ch in sp.text.chars() {
                let cw = ch.width().unwrap_or(0);
                if cur_w + cw > width && cur_w > prefix_w {
                    cur.add(std::mem::take(&mut buf), sp.style);
                    out.push(std::mem::replace(&mut cur, rest.clone()));
                    cur_w = rest.width();
                    prefix_w = cur_w;
                }
                buf.push(ch);
                cur_w += cw;
            }
            cur.add(buf, sp.style);
        }
    }
    out.push(cur);
    out
}

/// Wrap plain text in one style.
pub fn wrap_text(text: &str, style: Style, width: usize, first: &Line, rest: &Line) -> Vec<Line> {
    wrap(&Line::styled(text, style), width, first, rest)
}

/// A run of spaces, or a word. A word may cross style changes (`**bold**.`)
/// and then holds one span per piece, so it wraps as a unit.
struct Token {
    spans: Vec<Span>,
    is_space: bool,
}

fn tokenize(line: &Line) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::new();
    for span in &line.spans {
        let mut buf = String::new();
        let mut buf_space = false;
        let flush = |buf: &mut String, is_space: bool, out: &mut Vec<Token>| {
            if buf.is_empty() {
                return;
            }
            let piece = Span::new(std::mem::take(buf), span.style);
            match out.last_mut() {
                Some(last) if !is_space && !last.is_space => last.spans.push(piece),
                _ => out.push(Token {
                    spans: vec![piece],
                    is_space,
                }),
            }
        };
        for ch in span.text.chars() {
            let sp = ch == ' ';
            if !buf.is_empty() && sp != buf_space {
                flush(&mut buf, buf_space, &mut out);
            }
            buf_space = sp;
            buf.push(ch);
        }
        flush(&mut buf, buf_space, &mut out);
    }
    out
}

/// Number of terminal rows `line_width` columns take at `term_width` when
/// the terminal reflows long lines.
pub fn rows_for(line_width: usize, term_width: usize) -> usize {
    if term_width == 0 || line_width == 0 {
        1
    } else {
        line_width.div_ceil(term_width)
    }
}

/// Split a string into display rows of at most `width` columns, breaking
/// anywhere (used for the input editor, where every column matters).
pub fn hard_wrap(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = vec![String::new()];
    let mut w = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw > width {
            out.push(String::new());
            w = 0;
        }
        if let Some(last) = out.last_mut() {
            last.push(ch);
        }
        w += cw;
    }
    out
}

pub fn indent(n: usize) -> Line {
    Line::styled(" ".repeat(n), Style::PLAIN)
}

pub fn line_width(s: &str) -> usize {
    str_width(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::plain_text).collect()
    }

    #[test]
    fn wraps_on_word_boundaries_with_hanging_indent() {
        let l = Line::styled("the quick brown fox jumps over the lazy dog", Style::PLAIN);
        let out = wrap(&l, 16, &indent(2), &indent(4));
        assert_eq!(
            texts(&out),
            vec![
                "  the quick",
                "    brown fox",
                "    jumps over",
                "    the lazy dog"
            ]
        );
        assert!(out.iter().all(|l| l.width() <= 16));
    }

    #[test]
    fn breaks_words_longer_than_the_line() {
        let l = Line::styled("aaaaaaaaaaaaaaaaaaaa b", Style::PLAIN);
        let out = wrap(&l, 8, &Line::new(), &Line::new());
        assert_eq!(texts(&out), vec!["aaaaaaaa", "aaaaaaaa", "aaaa b"]);
    }

    #[test]
    fn keeps_styles_across_wraps() {
        let bold = Style::PLAIN.bold();
        let l = Line::new()
            .push("plain words then ", Style::PLAIN)
            .push("bold words", bold);
        let out = wrap(&l, 12, &Line::new(), &Line::new());
        assert_eq!(texts(&out), vec!["plain words", "then bold", "words"]);
        assert_eq!(out[2].spans[0].style, bold);
    }

    #[test]
    fn glued_punctuation_wraps_with_its_word_and_keeps_styles() {
        let l = Line::new()
            .push("see ", Style::PLAIN)
            .push("code", Style::PLAIN.italic())
            .push(".", Style::PLAIN);
        let out = wrap(&l, 7, &Line::new(), &Line::new());
        assert_eq!(texts(&out), vec!["see", "code."]);
        assert_eq!(out[1].spans.len(), 2);
    }

    #[test]
    fn wide_characters_count_double() {
        let l = Line::styled("日本語 日本語", Style::PLAIN);
        let out = wrap(&l, 7, &Line::new(), &Line::new());
        assert_eq!(texts(&out), vec!["日本語", "日本語"]);
    }

    #[test]
    fn empty_input_gives_one_line() {
        let out = wrap(&Line::new(), 10, &indent(2), &indent(2));
        assert_eq!(texts(&out), vec!["  "]);
    }

    #[test]
    fn rows_for_reflow() {
        assert_eq!(rows_for(0, 80), 1);
        assert_eq!(rows_for(80, 80), 1);
        assert_eq!(rows_for(81, 80), 2);
        assert_eq!(rows_for(79, 40), 2);
    }

    #[test]
    fn hard_wrap_splits_exactly() {
        assert_eq!(hard_wrap("abcdefg", 3), vec!["abc", "def", "g"]);
        assert_eq!(hard_wrap("", 3), vec![""]);
    }
}
