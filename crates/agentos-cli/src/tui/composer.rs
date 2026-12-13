//! The message input: multi-line text with a cursor, word moves, kill
//! commands and prompt history. Rows wrap by character so the cursor
//! position on screen always matches the text.

use unicode_segmentation::UnicodeSegmentation;

use super::wrap::width;

#[derive(Default)]
pub struct Composer {
    text: String,
    /// Byte offset, always on a grapheme boundary.
    cursor: usize,
    history: Vec<String>,
    /// Index into `history` while browsing it.
    browsing: Option<usize>,
    /// What was typed before history browsing started.
    draft: String,
}

/// The composer laid out for a width: rows of text and where the cursor is.
pub struct Layout {
    pub rows: Vec<String>,
    pub cursor_row: usize,
    pub cursor_col: usize,
}

impl Composer {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set(&mut self, text: &str) {
        self.text = text.to_owned();
        self.cursor = self.text.len();
        self.browsing = None;
    }

    pub fn clear(&mut self) {
        self.set("");
    }

    /// Takes the text out and records it in history.
    pub fn submit(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.browsing = None;
        if !text.trim().is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        text
    }

    pub fn insert(&mut self, s: &str) {
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
        self.browsing = None;
    }

    fn prev_boundary(&self, at: usize) -> usize {
        self.text[..at]
            .grapheme_indices(true)
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0)
    }

    fn next_boundary(&self, at: usize) -> usize {
        self.text[at..]
            .grapheme_indices(true)
            .nth(1)
            .map(|(i, _)| at + i)
            .unwrap_or(self.text.len())
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            let p = self.prev_boundary(self.cursor);
            self.text.replace_range(p..self.cursor, "");
            self.cursor = p;
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            let n = self.next_boundary(self.cursor);
            self.text.replace_range(self.cursor..n, "");
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.prev_boundary(self.cursor);
    }

    pub fn right(&mut self) {
        self.cursor = self.next_boundary(self.cursor);
    }

    fn word_start_before(&self, at: usize) -> usize {
        let before = &self.text[..at];
        let trimmed = before.trim_end();
        match trimmed.rfind(|c: char| c.is_whitespace()) {
            Some(i) => {
                i + trimmed[i..]
                    .chars()
                    .next()
                    .map(|c| c.len_utf8())
                    .unwrap_or(1)
            }
            None => 0,
        }
    }

    pub fn word_left(&mut self) {
        self.cursor = self.word_start_before(self.cursor);
    }

    pub fn word_right(&mut self) {
        let after = &self.text[self.cursor..];
        let skip_ws = after.len() - after.trim_start().len();
        let rest = &after[skip_ws..];
        let word = rest.find(char::is_whitespace).unwrap_or(rest.len());
        self.cursor += skip_ws + word;
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map(|i| self.cursor + i)
            .unwrap_or(self.text.len())
    }

    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }

    pub fn end(&mut self) {
        self.cursor = self.line_end();
    }

    pub fn kill_to_start(&mut self) {
        let s = self.line_start();
        if s == self.cursor && s > 0 {
            // At a line start: join with the previous line.
            self.backspace();
            return;
        }
        self.text.replace_range(s..self.cursor, "");
        self.cursor = s;
    }

    pub fn kill_to_end(&mut self) {
        let e = self.line_end();
        if e == self.cursor {
            self.delete();
            return;
        }
        self.text.replace_range(self.cursor..e, "");
    }

    pub fn delete_word_back(&mut self) {
        let s = self.word_start_before(self.cursor);
        self.text.replace_range(s..self.cursor, "");
        self.cursor = s;
    }

    /// Lays the text out in rows of at most `cols` columns.
    pub fn layout(&self, cols: usize) -> Layout {
        let cols = cols.max(1);
        let mut rows = vec![String::new()];
        let mut row_w = 0usize;
        let mut cursor_row = 0;
        let mut cursor_col = 0;
        let mut placed = false;
        for (i, g) in self.text.grapheme_indices(true) {
            if i == self.cursor {
                cursor_row = rows.len() - 1;
                cursor_col = row_w;
                placed = true;
            }
            if g == "\n" || g == "\r\n" {
                rows.push(String::new());
                row_w = 0;
                continue;
            }
            let w = width(g);
            if row_w + w > cols {
                rows.push(String::new());
                row_w = 0;
                if i == self.cursor {
                    cursor_row = rows.len() - 1;
                    cursor_col = 0;
                }
            }
            rows.last_mut().expect("row").push_str(g);
            row_w += w;
        }
        if !placed {
            cursor_row = rows.len() - 1;
            cursor_col = row_w;
            if cursor_col >= cols {
                rows.push(String::new());
                cursor_row += 1;
                cursor_col = 0;
            }
        }
        Layout {
            rows,
            cursor_row,
            cursor_col,
        }
    }

    /// Moves the cursor one visual row up or down, keeping its column.
    /// Returns false when it is already on the first or last row.
    pub fn vertical(&mut self, cols: usize, down: bool) -> bool {
        let layout = self.layout(cols);
        let target = if down {
            if layout.cursor_row + 1 >= layout.rows.len() {
                return false;
            }
            layout.cursor_row + 1
        } else {
            if layout.cursor_row == 0 {
                return false;
            }
            layout.cursor_row - 1
        };
        // Walk the text again to find the byte offset at (target, col).
        let cols = cols.max(1);
        let mut row = 0usize;
        let mut row_w = 0usize;
        let mut best = None;
        for (i, g) in self.text.grapheme_indices(true) {
            if g == "\n" || g == "\r\n" {
                if row == target {
                    best = Some(i);
                    break;
                }
                row += 1;
                row_w = 0;
                continue;
            }
            let w = width(g);
            if row_w + w > cols {
                if row == target {
                    best = Some(i);
                    break;
                }
                row += 1;
                row_w = 0;
            }
            if row == target && row_w + w > layout.cursor_col {
                best = Some(i);
                break;
            }
            row_w += w;
        }
        self.cursor = best.unwrap_or(self.text.len());
        true
    }

    /// Steps through history. Returns false when there is nothing to show.
    pub fn history(&mut self, older: bool) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let next = match (self.browsing, older) {
            (None, true) => {
                self.draft = self.text.clone();
                Some(self.history.len() - 1)
            }
            (None, false) => return false,
            (Some(0), true) => Some(0),
            (Some(i), true) => Some(i - 1),
            (Some(i), false) if i + 1 < self.history.len() => Some(i + 1),
            (Some(_), false) => None,
        };
        let text = match next {
            Some(i) => self.history[i].clone(),
            None => std::mem::take(&mut self.draft),
        };
        self.text = text;
        self.cursor = self.text.len();
        self.browsing = next;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_move() {
        let mut c = Composer::default();
        c.insert("hello world");
        c.word_left();
        c.insert("big ");
        assert_eq!(c.text(), "hello big world");
        c.home();
        c.delete();
        assert_eq!(c.text(), "ello big world");
    }

    #[test]
    fn delete_word_back_and_kill() {
        let mut c = Composer::default();
        c.insert("one two three");
        c.delete_word_back();
        assert_eq!(c.text(), "one two ");
        c.kill_to_start();
        assert_eq!(c.text(), "");
    }

    #[test]
    fn layout_wraps_and_places_cursor() {
        let mut c = Composer::default();
        c.insert("abcdef\ngh");
        let l = c.layout(4);
        assert_eq!(l.rows, vec!["abcd", "ef", "gh"]);
        assert_eq!((l.cursor_row, l.cursor_col), (2, 2));
    }

    #[test]
    fn vertical_moves_keep_column() {
        let mut c = Composer::default();
        c.insert("abc\ndef");
        assert!(c.vertical(10, false));
        let l = c.layout(10);
        assert_eq!((l.cursor_row, l.cursor_col), (0, 3));
        assert!(!c.vertical(10, false));
        assert!(c.vertical(10, true));
        assert_eq!(c.layout(10).cursor_row, 1);
    }

    #[test]
    fn history_restores_draft() {
        let mut c = Composer::default();
        c.insert("first");
        c.submit();
        c.insert("draft");
        assert!(c.history(true));
        assert_eq!(c.text(), "first");
        assert!(c.history(false));
        assert_eq!(c.text(), "draft");
    }

    #[test]
    fn paste_normalizes_newlines() {
        let mut c = Composer::default();
        c.insert("a\r\nb");
        assert_eq!(c.text(), "a\nb");
    }
}
