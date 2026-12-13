//! The input line: a small multi-line editor with history.

use unicode_width::UnicodeWidthChar;

use crate::style::{Line, Style};
use crate::theme::{Role, Theme};

/// Rows of input shown before the editor scrolls.
pub const MAX_INPUT_ROWS: usize = 8;
const HISTORY_LIMIT: usize = 500;

#[derive(Debug, Default, Clone)]
pub struct Editor {
    text: String,
    /// Byte index into `text`, always on a char boundary.
    cursor: usize,
    history: Vec<String>,
    hist_pos: Option<usize>,
    draft: String,
}

impl Editor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_history(history: Vec<String>) -> Self {
        Self {
            history,
            ..Self::default()
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    pub fn set_text(&mut self, s: &str) {
        self.text = s.to_owned();
        self.cursor = self.text.len();
    }

    /// Replace the text from byte `start` up to the cursor with `s`, leaving
    /// the cursor after it (accepting a completion mid-message).
    pub fn replace_before_cursor(&mut self, start: usize, s: &str) {
        let start = start.min(self.cursor);
        self.text.replace_range(start..self.cursor, s);
        self.cursor = start + s.len();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.hist_pos = None;
    }

    /// Take the text for submission and record it in history.
    pub fn submit(&mut self) -> String {
        let t = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.hist_pos = None;
        if !t.trim().is_empty() && self.history.last() != Some(&t) {
            self.history.push(t.clone());
            if self.history.len() > HISTORY_LIMIT {
                self.history.remove(0);
            }
        }
        t
    }

    pub fn insert_char(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    /// Insert pasted text as-is (newlines kept, never submitted). Carriage
    /// returns are normalized and tabs expanded.
    pub fn insert_str(&mut self, s: &str) {
        let clean: String = s
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ");
        let clean: String = clean
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .collect();
        self.text.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
    }

    pub fn backspace(&mut self) {
        if let Some(prev) = self.prev_boundary(self.cursor) {
            self.text.drain(prev..self.cursor);
            self.cursor = prev;
        }
    }

    pub fn delete(&mut self) {
        if let Some(next) = self.next_boundary(self.cursor) {
            self.text.drain(self.cursor..next);
        }
    }

    pub fn left(&mut self) {
        if let Some(p) = self.prev_boundary(self.cursor) {
            self.cursor = p;
        }
    }

    pub fn right(&mut self) {
        if let Some(n) = self.next_boundary(self.cursor) {
            self.cursor = n;
        }
    }

    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }

    pub fn end(&mut self) {
        self.cursor = self.line_end();
    }

    pub fn word_left(&mut self) {
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end_matches(|c: char| !c.is_alphanumeric());
        let start = trimmed
            .rfind(|c: char| !c.is_alphanumeric())
            .map_or(0, |i| {
                i + trimmed[i..].chars().next().map_or(1, char::len_utf8)
            });
        self.cursor = start;
    }

    pub fn word_right(&mut self) {
        let after = &self.text[self.cursor..];
        let skip_non = after.find(char::is_alphanumeric).unwrap_or(after.len());
        let rest = &after[skip_non..];
        let word = rest
            .find(|c: char| !c.is_alphanumeric())
            .unwrap_or(rest.len());
        self.cursor += skip_non + word;
    }

    /// Ctrl-W: delete the word before the cursor.
    pub fn delete_word_back(&mut self) {
        let end = self.cursor;
        self.word_left();
        self.text.drain(self.cursor..end);
    }

    /// Ctrl-U: delete to the start of the line.
    pub fn kill_to_start(&mut self) {
        let start = self.line_start();
        self.text.drain(start..self.cursor);
        self.cursor = start;
    }

    /// Ctrl-K: delete to the end of the line.
    pub fn kill_to_end(&mut self) {
        let end = self.line_end();
        self.text.drain(self.cursor..end);
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    fn prev_boundary(&self, i: usize) -> Option<usize> {
        self.text[..i].char_indices().next_back().map(|(j, _)| j)
    }

    fn next_boundary(&self, i: usize) -> Option<usize> {
        self.text[i..].chars().next().map(|c| i + c.len_utf8())
    }

    pub fn on_first_line(&self) -> bool {
        !self.text[..self.cursor].contains('\n')
    }

    pub fn on_last_line(&self) -> bool {
        !self.text[self.cursor..].contains('\n')
    }

    /// Up: move a line up inside multi-line text, else recall history.
    pub fn up(&mut self) {
        if !self.on_first_line() {
            let col = self.cursor - self.line_start();
            let prev_end = self.line_start() - 1;
            let prev_start = self.text[..prev_end].rfind('\n').map_or(0, |i| i + 1);
            self.cursor = self.clamp_boundary(prev_start + col.min(prev_end - prev_start));
            return;
        }
        if self.history.is_empty() {
            return;
        }
        let pos = match self.hist_pos {
            None => {
                self.draft = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(p) => p - 1,
        };
        self.hist_pos = Some(pos);
        self.text = self.history[pos].clone();
        self.cursor = self.text.len();
    }

    pub fn down(&mut self) {
        if !self.on_last_line() {
            let col = self.cursor - self.line_start();
            let next_start = self.line_end() + 1;
            let next_end = self.text[next_start..]
                .find('\n')
                .map_or(self.text.len(), |i| next_start + i);
            self.cursor = self.clamp_boundary(next_start + col.min(next_end - next_start));
            return;
        }
        let Some(p) = self.hist_pos else { return };
        if p + 1 < self.history.len() {
            self.hist_pos = Some(p + 1);
            self.text = self.history[p + 1].clone();
        } else {
            self.hist_pos = None;
            self.text = std::mem::take(&mut self.draft);
        }
        self.cursor = self.text.len();
    }

    fn clamp_boundary(&self, mut i: usize) -> usize {
        i = i.min(self.text.len());
        while !self.text.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    /// Lay the editor out at `width` columns. Returns the visible lines and
    /// the cursor's (row, column) within them.
    pub fn render(
        &self,
        theme: &Theme,
        width: usize,
        placeholder: &str,
    ) -> (Vec<Line>, (usize, usize)) {
        let prompt = format!(" {} ", theme.glyphs.prompt);
        self.render_with(
            theme,
            width,
            placeholder,
            &prompt,
            theme.style(Role::Accent).bold(),
            "",
        )
    }

    /// Lay the editor out for the inside of the input box: `› ` and the
    /// text, wrapped rows hanging under it. The placeholder starts one cell
    /// after the cursor so the cursor never covers its first letter.
    pub fn render_box(
        &self,
        theme: &Theme,
        width: usize,
        placeholder: &str,
        prompt_style: Style,
    ) -> (Vec<Line>, (usize, usize)) {
        let prompt = format!("{} ", theme.glyphs.prompt);
        self.render_with(theme, width, placeholder, &prompt, prompt_style, " ")
    }

    fn render_with(
        &self,
        theme: &Theme,
        width: usize,
        placeholder: &str,
        prompt: &str,
        prompt_style: Style,
        placeholder_gap: &str,
    ) -> (Vec<Line>, (usize, usize)) {
        let g = theme.glyphs;
        let pw = crate::style::str_width(prompt);
        let avail = width.saturating_sub(pw).max(4);
        let (rows, (crow, ccol)) = layout(&self.text, self.cursor, avail);
        // Scroll so the cursor row is visible.
        let first = (crow + 1).saturating_sub(MAX_INPUT_ROWS);
        let mut out = Vec::new();
        for (i, row) in rows.iter().enumerate().skip(first).take(MAX_INPUT_ROWS) {
            let lead = if i == 0 {
                Line::styled(prompt, prompt_style)
            } else {
                Line::styled(" ".repeat(pw), Style::PLAIN)
            };
            let mut l = lead;
            l.add(row.clone(), theme.style(Role::Text));
            out.push(l);
        }
        if self.text.is_empty()
            && !placeholder.is_empty()
            && let Some(l) = out.first_mut()
        {
            let gap = crate::style::str_width(placeholder_gap);
            l.add(placeholder_gap, Style::PLAIN);
            l.add(
                crate::style::truncate_str(placeholder, avail.saturating_sub(gap), g.ellipsis),
                theme.style(Role::Muted),
            );
        }
        (out, (crow - first, ccol + pw))
    }
}

/// Wrap `text` into rows of `width` columns at word boundaries and find the
/// cursor. A word that reaches the edge moves whole to the next row (a word
/// longer than a row is broken), and a space at the edge stays at the end of
/// its row instead of opening the next one with a blank. A cursor at the
/// very end of a full row moves to a new row.
pub fn layout(text: &str, cursor: usize, width: usize) -> (Vec<String>, (usize, usize)) {
    struct Cell {
        at: usize,
        ch: char,
        w: usize,
    }
    let width = width.max(1);
    let mut rows: Vec<Vec<Cell>> = vec![Vec::new()];
    let mut col = 0;
    // Byte index, row and column of each newline.
    let mut breaks: Vec<(usize, usize, usize)> = Vec::new();
    for (i, ch) in text.char_indices() {
        if ch == '\n' {
            breaks.push((i, rows.len() - 1, col));
            rows.push(Vec::new());
            col = 0;
            continue;
        }
        let cw = ch.width().unwrap_or(0);
        if col + cw > width && ch != ' ' {
            // Carry the word being typed to a new row when a space comes
            // before it on this row; otherwise break the word here.
            let carry = match rows.last_mut() {
                Some(row) => match row.iter().rposition(|c| c.ch == ' ') {
                    Some(p) => row.split_off(p + 1),
                    None => Vec::new(),
                },
                None => Vec::new(),
            };
            col = carry.iter().map(|c| c.w).sum();
            rows.push(carry);
            if col > 0 && col + cw > width {
                rows.push(Vec::new());
                col = 0;
            }
        }
        if let Some(row) = rows.last_mut() {
            row.push(Cell { at: i, ch, w: cw });
        }
        col += cw;
    }
    let mut pos = None;
    let mut out = Vec::with_capacity(rows.len());
    for (r, row) in rows.iter().enumerate() {
        let mut c = 0;
        let mut s = String::new();
        for cell in row {
            if cell.at == cursor {
                pos = Some((r, c.min(width)));
            }
            // Spaces hanging past the edge are not drawn.
            if c + cell.w <= width {
                s.push(cell.ch);
            }
            c += cell.w;
        }
        out.push(s);
    }
    if pos.is_none() {
        pos = breaks
            .iter()
            .find(|b| b.0 == cursor)
            .map(|b| (b.1, b.2.min(width)));
    }
    let pos = pos.unwrap_or_else(|| {
        if col >= width {
            out.push(String::new());
            (out.len() - 1, 0)
        } else {
            (out.len() - 1, col)
        }
    });
    (out, pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_basics() {
        let mut e = Editor::new();
        for c in "hello wörld".chars() {
            e.insert_char(c);
        }
        e.backspace();
        assert_eq!(e.text(), "hello wörl");
        e.word_left();
        assert_eq!(&e.text()[e.cursor()..], "wörl");
        e.delete_word_back();
        assert_eq!(e.text(), "wörl");
        e.end();
        e.insert_str("d\r\nnext\tline");
        assert_eq!(e.text(), "wörld\nnext    line");
        e.kill_to_start();
        assert_eq!(e.text(), "wörld\n");
    }

    #[test]
    fn history_recall_keeps_the_draft() {
        let mut e = Editor::with_history(vec!["first".into(), "second".into()]);
        e.insert_str("draft");
        e.up();
        assert_eq!(e.text(), "second");
        e.up();
        e.up();
        assert_eq!(e.text(), "first");
        e.down();
        assert_eq!(e.text(), "second");
        e.down();
        assert_eq!(e.text(), "draft");
    }

    #[test]
    fn up_and_down_move_between_lines_first() {
        let mut e = Editor::with_history(vec!["old".into()]);
        e.insert_str("abc\nde");
        e.up();
        assert_eq!(e.cursor(), 2);
        e.up();
        assert_eq!(e.text(), "old");
    }

    #[test]
    fn submit_records_history_once() {
        let mut e = Editor::new();
        e.insert_str("run tests");
        assert_eq!(e.submit(), "run tests");
        e.insert_str("run tests");
        e.submit();
        assert_eq!(e.history().len(), 1);
        assert!(e.is_empty());
    }

    #[test]
    fn layout_wraps_and_places_cursor() {
        let (rows, pos) = layout("abcdef", 6, 4);
        assert_eq!(rows, vec!["abcd", "ef"]);
        assert_eq!(pos, (1, 2));
        let (rows, pos) = layout("abcd", 4, 4);
        assert_eq!(rows, vec!["abcd", ""]);
        assert_eq!(pos, (1, 0));
        let (rows, pos) = layout("ab\ncd", 2, 4);
        assert_eq!(rows, vec!["ab", "cd"]);
        assert_eq!(pos, (0, 2));
        let (_, pos) = layout("日本語", 3, 4);
        assert_eq!(pos, (0, 2));
        let (rows, pos) = layout("日本語", 6, 4);
        assert_eq!(rows, vec!["日本", "語"]);
        assert_eq!(pos, (1, 0));
    }

    #[test]
    fn layout_wraps_at_word_boundaries() {
        let (rows, pos) = layout("hello world", 11, 8);
        assert_eq!(rows, vec!["hello ", "world"]);
        assert_eq!(pos, (1, 5));
        // A space at the edge does not open the next row with a blank.
        let (rows, pos) = layout("abcd efg", 8, 4);
        assert_eq!(rows, vec!["abcd", "efg"]);
        assert_eq!(pos, (1, 3));
        let (_, pos) = layout("abcd efg", 4, 4);
        assert_eq!(pos, (0, 4));
        // Right after that space the cursor waits on a fresh row.
        let (rows, pos) = layout("abcd ", 5, 4);
        assert_eq!(rows, vec!["abcd", ""]);
        assert_eq!(pos, (1, 0));
        // A word longer than a row still breaks.
        let (rows, pos) = layout("abcdefghij", 10, 4);
        assert_eq!(rows, vec!["abcd", "efgh", "ij"]);
        assert_eq!(pos, (2, 2));
        // Every letter stays, in order, and no row starts with a blank.
        let text = "the quick brown fox jumps over the lazy dog";
        let (rows, _) = layout(text, text.len(), 10);
        assert_eq!(rows.concat().replace(' ', ""), text.replace(' ', ""));
        assert!(rows.iter().all(|r| !r.starts_with(' ') && r.chars().count() <= 10), "{rows:?}");
        // Typing one more letter only moves the word being typed.
        let (before, _) = layout("aaa bbb cc", 0, 10);
        let (after, _) = layout("aaa bbb ccc", 11, 10);
        assert_eq!(before, vec!["aaa bbb cc"]);
        assert_eq!(after, vec!["aaa bbb ", "ccc"]);
    }

    #[test]
    fn render_scrolls_to_the_cursor() {
        let theme = Theme::plain(&crate::theme::Glyphs::UNICODE);
        let mut e = Editor::new();
        e.insert_str(&"line\n".repeat(20));
        let (lines, (row, col)) = e.render(&theme, 40, "");
        assert_eq!(lines.len(), MAX_INPUT_ROWS);
        assert_eq!(row, MAX_INPUT_ROWS - 1);
        assert_eq!(col, 3);
    }

    #[test]
    fn placeholder_shows_when_empty() {
        let theme = Theme::plain(&crate::theme::Glyphs::UNICODE);
        let e = Editor::new();
        let (lines, pos) = e.render(&theme, 40, "Describe a task");
        assert_eq!(lines[0].plain_text(), " › Describe a task");
        assert_eq!(pos, (0, 3));
    }

    #[test]
    fn box_layout_puts_the_placeholder_after_the_cursor() {
        let theme = Theme::plain(&crate::theme::Glyphs::UNICODE);
        let mut e = Editor::new();
        let st = theme.style(Role::Accent);
        let (lines, pos) = e.render_box(&theme, 40, "Describe a task", st);
        assert_eq!(lines[0].plain_text(), "›  Describe a task");
        assert_eq!(pos, (0, 2));
        e.insert_str("ab\ncd");
        let (lines, pos) = e.render_box(&theme, 40, "Describe a task", st);
        assert_eq!(texts(&lines), vec!["› ab", "  cd"]);
        assert_eq!(pos, (1, 4));
    }

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.plain_text()).collect()
    }
}
