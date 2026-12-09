//! The inline renderer.
//!
//! The screen has two parts: normal scrollback above, and a *live region*
//! at the bottom that is redrawn in place. Finished output is "committed":
//! printed above the live region, after which it belongs to the terminal and
//! is never touched again. There is no alternate screen.
//!
//! Every frame is one write wrapped in a synchronized update (DEC 2026), and
//! only lines that changed are rewritten, so terminals without synchronized
//! output still do not flicker. All movement is relative to the live
//! region's top, so it survives the screen scrolling underneath it.

use std::io::{self, Write};

use crossterm::Command;
use crossterm::cursor::{Hide, MoveToColumn, MoveUp, Show};
use crossterm::terminal::{BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate};

use crate::style::Line;
use crate::wrap::rows_for;

pub struct Screen {
    out: Box<dyn Write + Send>,
    /// Interactive: draw a live region. Otherwise only commits are printed.
    live: bool,
    color: bool,
    width: usize,
    height: usize,
    /// ANSI text and display width of each live line as last drawn.
    prev: Vec<(String, usize)>,
    /// Row of the live region the terminal cursor is on.
    cursor_row: usize,
    cursor_col: usize,
    /// The cursor position the last frame asked for.
    want_cursor: Option<(usize, usize)>,
}

impl Screen {
    pub fn new(
        out: Box<dyn Write + Send>,
        live: bool,
        color: bool,
        width: usize,
        height: usize,
    ) -> Self {
        Self {
            out,
            live,
            color,
            width: width.max(1),
            height: height.max(1),
            prev: Vec::new(),
            cursor_row: 0,
            cursor_col: 0,
            want_cursor: None,
        }
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// Columns layout may use. One column is kept free so a full line never
    /// triggers the terminal's pending-wrap state.
    pub fn usable_width(&self) -> usize {
        self.width.saturating_sub(1).max(1)
    }

    fn line_out(&self, l: &Line) -> String {
        if self.color {
            l.to_ansi()
        } else {
            l.plain_text()
        }
    }

    /// Draw one frame: commit `commits` to scrollback, then show `live`
    /// with the cursor at `cursor` (row, col) inside it, or hidden.
    pub fn frame(
        &mut self,
        commits: &[Line],
        live: &[Line],
        cursor: Option<(usize, usize)>,
    ) -> io::Result<()> {
        if !self.live {
            let mut buf = String::new();
            for l in commits {
                buf.push_str(&self.line_out(l));
                buf.push('\n');
            }
            if !buf.is_empty() {
                self.out.write_all(buf.as_bytes())?;
                self.out.flush()?;
            }
            return Ok(());
        }
        let usable = self.usable_width();
        let live: Vec<(String, usize)> = live
            .iter()
            .take(self.height.saturating_sub(1).max(1))
            .map(|l| {
                let l = if l.width() > usable {
                    l.truncate(usable, "…")
                } else {
                    l.clone()
                };
                (self.line_out(&l), l.width())
            })
            .collect();
        if commits.is_empty() && live == self.prev && cursor == self.want_cursor {
            return Ok(());
        }

        let mut buf = String::new();
        let _ = BeginSynchronizedUpdate.write_ansi(&mut buf);
        let _ = Hide.write_ansi(&mut buf);
        self.move_to_top(&mut buf);

        if !commits.is_empty() {
            let _ = Clear(ClearType::FromCursorDown).write_ansi(&mut buf);
            for l in commits {
                let text = if l.width() > usable {
                    self.line_out(&l.truncate(usable, "…"))
                } else {
                    self.line_out(l)
                };
                buf.push_str(&text);
                buf.push_str("\r\n");
            }
            self.prev.clear();
        }

        self.draw_live(&mut buf, &live);

        if let Some((row, col)) = cursor
            && !live.is_empty()
        {
            let row = row.min(live.len() - 1);
            let up = live.len() - 1 - row;
            if up > 0 {
                let _ = MoveUp(up as u16).write_ansi(&mut buf);
            }
            let col = col.min(usable);
            let _ = MoveToColumn(col as u16).write_ansi(&mut buf);
            let _ = Show.write_ansi(&mut buf);
            self.cursor_row = row;
            self.cursor_col = col;
        } else {
            self.cursor_row = live.len().saturating_sub(1);
            self.cursor_col = live.last().map_or(0, |l| l.1);
        }
        let _ = EndSynchronizedUpdate.write_ansi(&mut buf);
        self.prev = live;
        self.want_cursor = cursor;
        self.out.write_all(buf.as_bytes())?;
        self.out.flush()
    }

    /// Diff-draw the live region. Assumes the cursor is at its top-left.
    fn draw_live(&mut self, buf: &mut String, live: &[(String, usize)]) {
        if live.is_empty() {
            buf.push('\r');
            let _ = Clear(ClearType::FromCursorDown).write_ansi(buf);
            return;
        }
        for (i, (text, _)) in live.iter().enumerate() {
            if i > 0 {
                if i < self.prev.len() {
                    // Row exists: move down without scrolling.
                    buf.push_str("\x1b[1E");
                } else {
                    buf.push_str("\r\n");
                }
            }
            if self.prev.get(i).map(|p| &p.0) != Some(text) {
                buf.push('\r');
                buf.push_str(text);
                let _ = Clear(ClearType::UntilNewLine).write_ansi(buf);
            }
        }
        if live.len() < self.prev.len() {
            // Erase rows the region no longer uses.
            buf.push_str("\x1b[1E");
            let _ = Clear(ClearType::FromCursorDown).write_ansi(buf);
            buf.push_str("\x1b[1F");
        }
        // Leave the cursor at the end of the last line.
        let last = &live[live.len() - 1];
        let _ = MoveToColumn(last.1.min(self.usable_width()) as u16).write_ansi(buf);
    }

    fn move_to_top(&self, buf: &mut String) {
        if self.cursor_row > 0 {
            let _ = MoveUp(self.cursor_row as u16).write_ansi(buf);
        }
        buf.push('\r');
    }

    /// The terminal changed size. Terminals that reflow long lines may have
    /// re-wrapped the live region, so find its top by counting the rows its
    /// lines take at the new width, then clear it; the next frame redraws.
    pub fn resize(&mut self, width: usize, height: usize) -> io::Result<()> {
        let width = width.max(1);
        let rows_above: usize = self
            .prev
            .iter()
            .take(self.cursor_row)
            .map(|(_, w)| rows_for(*w, width))
            .sum::<usize>()
            + self.cursor_col / width;
        self.width = width;
        self.height = height.max(1);
        if !self.live || self.prev.is_empty() {
            return Ok(());
        }
        let mut buf = String::new();
        let _ = BeginSynchronizedUpdate.write_ansi(&mut buf);
        if rows_above > 0 {
            let _ = MoveUp(rows_above.min(u16::MAX as usize) as u16).write_ansi(&mut buf);
        }
        buf.push('\r');
        let _ = Clear(ClearType::FromCursorDown).write_ansi(&mut buf);
        let _ = EndSynchronizedUpdate.write_ansi(&mut buf);
        self.prev.clear();
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.want_cursor = None;
        self.out.write_all(buf.as_bytes())?;
        self.out.flush()
    }

    /// Wipe the live region (before exiting, or before handing the
    /// terminal to another program).
    pub fn clear_live(&mut self) -> io::Result<()> {
        if !self.live {
            return Ok(());
        }
        let mut buf = String::new();
        self.move_to_top(&mut buf);
        let _ = Clear(ClearType::FromCursorDown).write_ansi(&mut buf);
        let _ = Show.write_ansi(&mut buf);
        self.prev.clear();
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.out.write_all(buf.as_bytes())?;
        self.out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Sink {
        fn take(&self) -> String {
            String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
        }
    }

    fn lines(v: &[&str]) -> Vec<Line> {
        v.iter()
            .map(|s| Line::styled(*s, crate::style::Style::PLAIN))
            .collect()
    }

    #[test]
    fn unchanged_frames_write_nothing() {
        let sink = Sink::default();
        let mut s = Screen::new(Box::new(sink.clone()), true, false, 40, 20);
        s.frame(&[], &lines(&["a", "b"]), None).unwrap();
        assert!(!sink.take().is_empty());
        s.frame(&[], &lines(&["a", "b"]), None).unwrap();
        assert!(sink.take().is_empty());
    }

    #[test]
    fn only_changed_lines_are_rewritten() {
        let sink = Sink::default();
        let mut s = Screen::new(Box::new(sink.clone()), true, false, 40, 20);
        s.frame(&[], &lines(&["alpha", "beta", "gamma"]), None)
            .unwrap();
        sink.take();
        s.frame(&[], &lines(&["alpha", "BETA", "gamma"]), None)
            .unwrap();
        let out = sink.take();
        assert!(out.contains("BETA"));
        assert!(!out.contains("alpha"));
        assert!(!out.contains("gamma"));
        // moved up two rows from the bottom to reach the top
        assert!(out.contains("\x1b[2A"));
    }

    #[test]
    fn commits_print_above_and_redraw_live() {
        let sink = Sink::default();
        let mut s = Screen::new(Box::new(sink.clone()), true, false, 40, 20);
        s.frame(&[], &lines(&["live"]), None).unwrap();
        sink.take();
        s.frame(&lines(&["done 1", "done 2"]), &lines(&["live"]), None)
            .unwrap();
        let out = sink.take();
        let a = out.find("done 1").unwrap();
        let b = out.find("done 2").unwrap();
        let c = out.find("live").unwrap();
        assert!(a < b && b < c);
    }

    #[test]
    fn shrinking_clears_leftover_rows() {
        let sink = Sink::default();
        let mut s = Screen::new(Box::new(sink.clone()), true, false, 40, 20);
        s.frame(&[], &lines(&["1", "2", "3"]), None).unwrap();
        sink.take();
        s.frame(&[], &lines(&["1"]), None).unwrap();
        let out = sink.take();
        assert!(out.contains("\x1b[1E\x1b[J"));
    }

    #[test]
    fn plain_mode_prints_commits_only() {
        let sink = Sink::default();
        let mut s = Screen::new(Box::new(sink.clone()), false, false, 40, 20);
        s.frame(&lines(&["hello"]), &lines(&["live"]), None)
            .unwrap();
        assert_eq!(sink.take(), "hello\n");
    }

    #[test]
    fn resize_counts_reflowed_rows() {
        let sink = Sink::default();
        let mut s = Screen::new(Box::new(sink.clone()), true, false, 40, 20);
        let wide = "x".repeat(39);
        s.frame(&[], &lines(&[&wide, &wide, "end"]), None).unwrap();
        sink.take();
        // At width 20 each 39-column line takes two rows: 4 rows above the cursor.
        s.resize(20, 20).unwrap();
        assert!(sink.take().contains("\x1b[4A"));
    }

    #[test]
    fn live_region_is_capped_to_the_screen() {
        let sink = Sink::default();
        let mut s = Screen::new(Box::new(sink.clone()), true, false, 40, 4);
        s.frame(&[], &lines(&["1", "2", "3", "4", "5", "6"]), None)
            .unwrap();
        assert_eq!(s.prev.len(), 3);
    }
}
