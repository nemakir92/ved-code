//! The multi-line input box: a small text editor with cursor movement, word deletion,
//! paste, and character wrapping that keeps the cursor position exact.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

#[derive(Default, Clone)]
pub struct TextInput {
    buf: Vec<char>,
    cursor: usize,
}

impl TextInput {
    pub fn text(&self) -> String {
        self.buf.iter().collect()
    }
    pub fn set(&mut self, s: &str) {
        self.buf = s.chars().collect();
        self.cursor = self.buf.len();
    }
    pub fn clear(&mut self) {
        self.buf.clear();
        self.cursor = 0;
    }
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
    pub fn insert(&mut self, c: char) {
        self.buf.insert(self.cursor, c);
        self.cursor += 1;
    }
    pub fn insert_str(&mut self, s: &str) {
        for c in s.chars() {
            match c {
                '\r' => {}
                '\t' => {
                    for _ in 0..4 {
                        self.insert(' ');
                    }
                }
                c => self.insert(c),
            }
        }
    }
    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.buf.remove(self.cursor);
        }
    }
    pub fn delete(&mut self) {
        if self.cursor < self.buf.len() {
            self.buf.remove(self.cursor);
        }
    }
    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }
    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.buf.len());
    }
    fn line_start(&self) -> usize {
        self.buf[..self.cursor]
            .iter()
            .rposition(|c| *c == '\n')
            .map(|i| i + 1)
            .unwrap_or(0)
    }
    fn line_end(&self) -> usize {
        self.buf[self.cursor..]
            .iter()
            .position(|c| *c == '\n')
            .map(|i| self.cursor + i)
            .unwrap_or(self.buf.len())
    }
    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }
    pub fn end(&mut self) {
        self.cursor = self.line_end();
    }
    pub fn word_left(&mut self) {
        while self.cursor > 0 && self.buf[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
        while self.cursor > 0 && !self.buf[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
    }
    pub fn word_right(&mut self) {
        let n = self.buf.len();
        while self.cursor < n && self.buf[self.cursor].is_whitespace() {
            self.cursor += 1;
        }
        while self.cursor < n && !self.buf[self.cursor].is_whitespace() {
            self.cursor += 1;
        }
    }
    pub fn delete_word_back(&mut self) {
        let end = self.cursor;
        self.word_left();
        self.buf.drain(self.cursor..end);
    }
    pub fn kill_to_end(&mut self) {
        let e = self.line_end();
        if e == self.cursor && e < self.buf.len() {
            self.buf.remove(e); // join with the next line
        } else {
            self.buf.drain(self.cursor..e);
        }
    }
    pub fn kill_to_start(&mut self) {
        let s = self.line_start();
        self.buf.drain(s..self.cursor);
        self.cursor = s;
    }
    /// Move up one logical line; false when already on the first line (→ history).
    pub fn up(&mut self) -> bool {
        let s = self.line_start();
        if s == 0 {
            return false;
        }
        let col = self.cursor - s;
        let prev_end = s - 1;
        let prev_start = self.buf[..prev_end]
            .iter()
            .rposition(|c| *c == '\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        self.cursor = (prev_start + col).min(prev_end);
        true
    }
    /// Move down one logical line; false when already on the last line (→ history).
    pub fn down(&mut self) -> bool {
        let e = self.line_end();
        if e >= self.buf.len() {
            return false;
        }
        let col = self.cursor - self.line_start();
        let next_start = e + 1;
        let next_end = self.buf[next_start..]
            .iter()
            .position(|c| *c == '\n')
            .map(|i| next_start + i)
            .unwrap_or(self.buf.len());
        self.cursor = (next_start + col).min(next_end);
        true
    }

    /// Lay the text out in `width` columns. Returns the lines and the cursor's (row, col).
    pub fn layout(&self, width: usize, style: Style) -> (Vec<Line<'static>>, (u16, u16)) {
        let width = width.max(2);
        let mut lines: Vec<Line<'static>> = vec![];
        let mut cur = String::new();
        let mut col = 0usize;
        let mut row = 0usize;
        let mut cursor = (0u16, 0u16);
        for (i, ch) in self.buf.iter().enumerate() {
            if i == self.cursor {
                cursor = (row as u16, col as u16);
            }
            if *ch == '\n' {
                lines.push(Line::from(Span::styled(std::mem::take(&mut cur), style)));
                row += 1;
                col = 0;
                continue;
            }
            let w = ch.width().unwrap_or(0);
            if col + w > width {
                lines.push(Line::from(Span::styled(std::mem::take(&mut cur), style)));
                row += 1;
                col = 0;
                if i == self.cursor {
                    cursor = (row as u16, 0);
                }
            }
            cur.push(*ch);
            col += w;
        }
        if self.cursor >= self.buf.len() {
            if col >= width {
                lines.push(Line::from(Span::styled(std::mem::take(&mut cur), style)));
                row += 1;
                col = 0;
            }
            cursor = (row as u16, col as u16);
        }
        lines.push(Line::from(Span::styled(cur, style)));
        (lines, cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_and_navigation() {
        let mut t = TextInput::default();
        t.insert_str("hello world");
        t.delete_word_back();
        assert_eq!(t.text(), "hello ");
        t.insert_str("there\nsecond line");
        assert!(t.up());
        assert!(!t.up());
        t.end();
        t.kill_to_start();
        assert_eq!(t.text(), "\nsecond line");
        assert!(t.down());
        assert!(!t.down());
    }

    #[test]
    fn layout_wraps_and_tracks_cursor() {
        let mut t = TextInput::default();
        t.insert_str("abcdefgh");
        let (lines, cur) = t.layout(5, Style::default());
        assert_eq!(lines.len(), 2);
        assert_eq!(cur, (1, 3));
        t.set("abcde");
        let (lines, cur) = t.layout(5, Style::default());
        assert_eq!(
            lines.len(),
            2,
            "cursor after a full line moves to the next row"
        );
        assert_eq!(cur, (1, 0));
    }
}
