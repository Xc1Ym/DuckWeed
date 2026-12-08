//! Single-line Unicode input buffer and small text helpers for the TUI.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Editable single-line input buffer (Unicode code points, cursor by char).
#[derive(Clone, Debug, Default)]
pub struct InputState {
    chars: Vec<char>,
    cursor: usize,
}

#[allow(dead_code)]
impl InputState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn len(&self) -> usize {
        self.chars.len()
    }

    pub fn clear(&mut self) {
        self.chars.clear();
        self.cursor = 0;
    }

    pub fn set_text(&mut self, text: &str) {
        self.chars = text.chars().collect();
        self.cursor = self.chars.len();
    }

    pub fn set_cursor(&mut self, cursor: usize) {
        self.cursor = cursor.min(self.chars.len());
    }

    pub fn insert_char(&mut self, ch: char) {
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
    }

    pub fn insert_str(&mut self, text: &str) {
        for ch in text.chars() {
            self.insert_char(ch);
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
        }
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        if self.cursor < self.chars.len() {
            self.cursor += 1;
        }
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.chars.len();
    }

    pub fn take(&mut self) -> String {
        let text = self.text();
        self.clear();
        text
    }

    pub fn text_after_cursor(&self) -> String {
        self.chars[self.cursor..]
            .iter()
            .map(|ch| display_glyph(*ch).0)
            .collect()
    }

    /// Returns the text before the cursor, with a horizontal offset so the
    /// cursor stays visible in the given number of display columns.
    pub fn visible_before(&self, width: usize) -> (String, usize) {
        let mapped: Vec<(char, usize)> = self.chars[..self.cursor]
            .iter()
            .map(|ch| display_glyph(*ch))
            .collect();
        let total: usize = mapped.iter().map(|(_, width)| width).sum();
        if total < width {
            return (mapped.iter().map(|(ch, _)| *ch).collect(), total);
        }
        let mut out: Vec<char> = Vec::new();
        let mut used = 0usize;
        for (ch, ch_width) in mapped.iter().rev() {
            if used + ch_width > width {
                break;
            }
            out.push(*ch);
            used += ch_width;
        }
        out.reverse();
        (out.into_iter().collect(), used)
    }

    /// Insert pasted text: newlines are kept (the message keeps its shape) but
    /// rendered as a single visible line.
    pub fn insert_paste(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let trimmed = normalized.trim_end_matches('\n');
        for ch in trimmed.chars() {
            if ch != '\u{0}' {
                self.insert_char(ch);
            }
        }
    }
}

/// One character as it appears in the input line: newlines become `⏎` so a
/// multi-line paste stays editable in the single-line buffer.
fn display_glyph(ch: char) -> (char, usize) {
    if ch == '\n' {
        ('\u{23ce}', 1)
    } else {
        (ch, ch.width().unwrap_or(0))
    }
}

/// Display width in terminal cells.
pub fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Greedy character wrapping by display width.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        if raw.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut used = 0usize;
        for ch in raw.chars() {
            let ch_width = ch.width().unwrap_or(0);
            if used + ch_width > width && !current.is_empty() {
                lines.push(current);
                current = String::new();
                used = 0;
            }
            current.push(ch);
            used += ch_width;
        }
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_width_counts_cells() {
        assert_eq!(display_width("ab"), 2);
        assert_eq!(display_width("你好"), 4);
    }

    #[test]
    fn paste_keeps_newlines_and_shows_a_glyph() {
        let mut input = InputState::new();
        input.insert_paste("第一行\r\n第二行\n第三行\n");
        assert_eq!(input.text(), "第一行\n第二行\n第三行");
        // Rendering maps each newline to one visible cell.
        let (before, width) = input.visible_before(100);
        assert!(before.contains('⏎'), "{before}");
        assert_eq!(width, display_width(&before));
        assert_eq!(input.text_after_cursor(), "");
    }

    #[test]
    fn visible_before_keeps_the_cursor_visible_on_a_long_paste() {
        let mut input = InputState::new();
        input.insert_paste(&"x".repeat(200));
        let (before, width) = input.visible_before(20);
        assert!(width <= 20, "{width}");
        assert!(before.ends_with('x'));
    }

    #[test]
    fn edits_by_char() {
        let mut input = InputState::new();
        input.insert_str("你好abc");
        assert_eq!(input.text(), "你好abc");
        input.move_left();
        input.backspace();
        assert_eq!(input.text(), "你好ac");
        input.delete();
        assert_eq!(input.text(), "你好a");
        input.home();
        input.insert_char('!');
        assert_eq!(input.text(), "!你好a");
        input.end();
        input.backspace();
        assert_eq!(input.text(), "!你好");
    }

    #[test]
    fn take_clears() {
        let mut input = InputState::new();
        input.insert_str("hello");
        assert_eq!(input.take(), "hello");
        assert!(input.is_empty());
    }

    #[test]
    fn visible_before_keeps_cursor_in_view() {
        let mut input = InputState::new();
        input.insert_str("abcdef");
        let (before, width) = input.visible_before(4);
        assert_eq!(before, "cdef");
        assert_eq!(width, 4);
    }

    #[test]
    fn wraps_cjk_by_width() {
        let lines = wrap_text("你好世界", 4);
        assert_eq!(lines, vec!["你好".to_string(), "世界".to_string()]);
    }

    #[test]
    fn wraps_newlines() {
        let lines = wrap_text("ab\ncd", 10);
        assert_eq!(lines, vec!["ab".to_string(), "cd".to_string()]);
    }
}
