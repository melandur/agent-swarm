//! A single-line text input (pure state; rendered by the view).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::CellWidth;
use ratatui::style::Style;
use ratatui::text::Span;

/// Longest value accepted (characters); keeps pasted junk bounded.
const MAX_LEN: usize = 4096;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextInput {
    value: String,
    /// Byte offset of the cursor (always on a char boundary).
    cursor: usize,
}

impl TextInput {
    pub fn new(value: &str) -> TextInput {
        let mut t = TextInput::default();
        t.insert_str(value);
        t
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    /// Cursor position in characters.
    pub fn cursor_chars(&self) -> usize {
        self.value[..self.cursor].chars().count()
    }

    pub fn set(&mut self, value: &str) {
        self.value.clear();
        self.cursor = 0;
        self.insert_str(value);
    }

    /// Insert text at the cursor; control characters (newlines from a
    /// paste, ...) are dropped.
    pub fn insert_str(&mut self, s: &str) {
        for c in s.chars() {
            if !c.is_control() {
                self.insert(c);
            }
        }
    }

    fn insert(&mut self, c: char) {
        if self.value.chars().count() >= MAX_LEN {
            return;
        }
        self.value.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    fn prev_boundary(&self) -> Option<usize> {
        self.value[..self.cursor]
            .chars()
            .next_back()
            .map(|c| self.cursor - c.len_utf8())
    }

    fn next_boundary(&self) -> Option<usize> {
        self.value[self.cursor..]
            .chars()
            .next()
            .map(|c| self.cursor + c.len_utf8())
    }

    fn backspace(&mut self) {
        if let Some(p) = self.prev_boundary() {
            self.value.replace_range(p..self.cursor, "");
            self.cursor = p;
        }
    }

    fn delete(&mut self) {
        if let Some(n) = self.next_boundary() {
            self.value.replace_range(self.cursor..n, "");
        }
    }

    fn delete_word_back(&mut self) {
        let before = &self.value[..self.cursor];
        let trimmed = before.trim_end_matches(char::is_whitespace);
        let start = trimmed
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace() || *c == '/')
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        // Deleting just the separator when the cursor sits right after it.
        let start = if start == self.cursor {
            self.prev_boundary().unwrap_or(0)
        } else {
            start
        };
        self.value.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    /// Apply an editing key. Returns true if the key was an editing key
    /// (whether or not it changed anything).
    pub fn handle(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.value.len(),
            KeyCode::Char('u') if ctrl => {
                self.value.replace_range(..self.cursor, "");
                self.cursor = 0;
            }
            KeyCode::Char('k') if ctrl => self.value.truncate(self.cursor),
            KeyCode::Char('w') if ctrl => self.delete_word_back(),
            KeyCode::Char('h') if ctrl => self.backspace(),
            KeyCode::Char('b') if ctrl => {
                if let Some(p) = self.prev_boundary() {
                    self.cursor = p;
                }
            }
            KeyCode::Char('f') if ctrl => {
                if let Some(n) = self.next_boundary() {
                    self.cursor = n;
                }
            }
            KeyCode::Backspace if alt || ctrl => self.delete_word_back(),
            // A control character typed as a key (C1 bytes from a terminal
            // without bracketed paste, ...) is not text: like insert_str,
            // never let one into the value.
            KeyCode::Char(c) if c.is_control() => return false,
            KeyCode::Char(c) if !ctrl && !alt => self.insert(c),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            KeyCode::Left => {
                if let Some(p) = self.prev_boundary() {
                    self.cursor = p;
                }
            }
            KeyCode::Right => {
                if let Some(n) = self.next_boundary() {
                    self.cursor = n;
                }
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.value.len(),
            _ => return false,
        }
        true
    }

    /// The part of the value visible in a field `width` cells wide, and the
    /// cursor's column within it. Scrolls horizontally to keep the cursor
    /// visible.
    pub fn view(&self, width: usize) -> (String, usize) {
        if width == 0 {
            return (String::new(), 0);
        }
        let span = Span::raw(self.value.as_str());
        let graphemes: Vec<(usize, &str, usize)> = {
            let mut offset = 0;
            span.styled_graphemes(Style::default())
                .map(|g| {
                    // styled_graphemes drops control chars; values never hold any.
                    let start = offset;
                    offset += g.symbol.len();
                    (start, g.symbol, usize::from(g.symbol.cell_width()))
                })
                .collect()
        };
        // Width up to the cursor.
        let cursor_w: usize = graphemes
            .iter()
            .take_while(|(start, _, _)| *start < self.cursor)
            .map(|(_, _, w)| *w)
            .sum();
        // Leave one cell for the cursor itself.
        let mut skip_w = 0;
        let mut first = 0;
        while cursor_w - skip_w > width.saturating_sub(1) && first < graphemes.len() {
            skip_w += graphemes[first].2;
            first += 1;
        }
        let mut out = String::new();
        let mut used = 0;
        for (_, g, w) in &graphemes[first..] {
            if used + w > width {
                break;
            }
            out.push_str(g);
            used += w;
        }
        (out, cursor_w - skip_w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn editing() {
        let mut t = TextInput::new("hello");
        assert_eq!(t.cursor_chars(), 5);
        t.handle(k(KeyCode::Backspace));
        assert_eq!(t.value(), "hell");
        t.handle(k(KeyCode::Home));
        t.handle(k(KeyCode::Char('X')));
        assert_eq!(t.value(), "Xhell");
        t.handle(k(KeyCode::Delete));
        assert_eq!(t.value(), "Xell");
        t.handle(k(KeyCode::End));
        t.handle(k(KeyCode::Left));
        t.handle(k(KeyCode::Char('é')));
        assert_eq!(t.value(), "Xelél");
        t.handle(k(KeyCode::Right));
        t.handle(k(KeyCode::Right)); // past the end: no-op
        assert_eq!(t.cursor_chars(), 5);
        t.handle(ctrl('u'));
        assert_eq!(t.value(), "");
        t.insert_str("a/b c\nd");
        assert_eq!(t.value(), "a/b cd");
        t.handle(ctrl('w'));
        assert_eq!(t.value(), "a/b ");
        t.handle(ctrl('w'));
        assert_eq!(t.value(), "a/");
        t.handle(ctrl('w'));
        assert_eq!(t.value(), "a");
        t.handle(ctrl('a'));
        t.handle(ctrl('k'));
        assert_eq!(t.value(), "");
        // backspace at start is a no-op
        t.handle(k(KeyCode::Backspace));
        assert!(!t.handle(k(KeyCode::F(1))));
        // typed control characters are not inserted
        for c in ['\u{85}', '\u{9b}', '\u{7f}', '\u{1b}', '\t', '\n'] {
            assert!(!t.handle(k(KeyCode::Char(c))));
        }
        assert_eq!(t.value(), "");
    }

    #[test]
    fn view_scrolls_to_cursor() {
        let t = TextInput::new("abcdefghij");
        let (v, c) = t.view(5);
        assert_eq!(v, "ghij");
        assert_eq!(c, 4);
        let mut t = TextInput::new("abcdefghij");
        t.handle(k(KeyCode::Home));
        let (v, c) = t.view(5);
        assert_eq!(v, "abcde");
        assert_eq!(c, 0);
        let t = TextInput::new("日本語です");
        let (v, c) = t.view(5);
        assert!(crate::tui::text::width(&v) <= 5);
        assert!(c <= 4);
        assert_eq!(TextInput::new("x").view(0), (String::new(), 0));
    }
}
