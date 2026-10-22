//! Unicode-safe composer editor.
//!
//! Line-based model + grapheme cursor, so all operations are
//! Unicode-correct (CJK, combining marks, emoji). Pure logic — no UI —
//! which makes the whole editing surface unit-testable.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Multiline text editor state.
#[derive(Debug, Default, Clone)]
pub struct Editor {
    lines: Vec<String>,
    /// Zero-based active line.
    cursor_line: usize,
    /// Cursor position counted in graphemes within the active line.
    cursor_col: usize,
    /// Command/input history (oldest first).
    history: Vec<String>,
    /// Position when cycling history; `None` = not cycling.
    history_pos: Option<usize>,
    /// Draft preserved while cycling history.
    draft: Option<String>,
    /// Rows remembered per-line for vertical navigation sticky columns.
    sticky_col: Option<usize>,
}

const HISTORY_LIMIT: usize = 200;

impl Editor {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            ..Self::default()
        }
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.cursor_line, self.cursor_col)
    }

    pub fn is_empty(&self) -> bool {
        self.lines.iter().all(|l| l.is_empty())
    }

    pub fn is_multiline(&self) -> bool {
        self.lines.len() > 1
    }

    /// Full text (lines joined with `\n`), trimmed at the ends? No:
    /// preserved verbatim so the model sees what the user wrote.
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    /// Total length in graphemes (test/statistics helper).
    #[allow(dead_code)]
    pub fn grapheme_len(&self) -> usize {
        let total: usize = self.lines.iter().map(|l| l.graphemes(true).count()).sum();
        total + self.lines.len().saturating_sub(1)
    }

    /// Cursor vertical index across logical lines ("1b:3c" style hint).
    /// `line:column` display coordinates (1-based, display cells).
    #[allow(dead_code)]
    pub fn cursor_label(&self) -> String {
        let col: usize = self
            .lines
            .get(self.cursor_line)
            .map(|l| {
                l.graphemes(true)
                    .take(self.cursor_col)
                    .map(|g| g.width().max(1))
                    .sum()
            })
            .unwrap_or(0);
        format!("{}:{}", self.cursor_line + 1, col + 1)
    }

    // --- editing ------------------------------------------------------

    /// Inserts text at the cursor (each `\n` splits a line); cursor lands
    /// at the end of the inserted span.
    pub fn insert(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.history_pos = None;
        let parts: Vec<&str> = text.split('\n').collect();
        let line = self
            .lines
            .get_mut(self.cursor_line)
            .expect("cursor line always present");
        let (head, tail) = split_at_grapheme(line, self.cursor_col);
        *line = format!("{head}{}", parts.first().copied().unwrap_or_default());

        if parts.len() == 1 {
            let head_len = head.graphemes(true).count();
            self.cursor_col = head_len + parts[0].graphemes(true).count();
            self.clamp_col();
            return;
        }
        let inserted_last = *parts.last().expect("non-empty split has last");
        let tail_suffix = format!("{inserted_last}{tail}");
        let replaced = self.cursor_line;
        let mut new_lines: Vec<String> = Vec::with_capacity(parts.len() + self.lines.len());
        for (i, l) in parts.iter().enumerate() {
            if i == 0 {
                new_lines.push(self.lines[replaced].clone()); // already mutated head
            } else if i + 1 == parts.len() {
                new_lines.push(tail_suffix.clone());
            } else {
                new_lines.push((*l).to_owned());
            }
        }
        // Replace the single original line with all new lines.
        self.lines.splice(replaced..=replaced, new_lines);
        self.cursor_line = replaced + parts.len() - 1;
        self.cursor_col = inserted_last.graphemes(true).count();
        self.clamp_col();
    }

    /// Inserts a soft new line (Shift+Enter / Ctrl+J) and moves the cursor.
    pub fn newline(&mut self) {
        self.history_pos = None;
        self.insert("\n");
    }

    /// Deletes one grapheme before the cursor; merges lines at column 0.
    pub fn backspace(&mut self) {
        self.history_pos = None;
        if self.cursor_col > 0 {
            let line = &mut self.lines[self.cursor_line];
            let head = drop_last_grapheme(line, self.cursor_col - 1);
            *line = head;
            self.cursor_col -= 1;
            self.clamp_col();
            return;
        }
        if self.cursor_line > 0 {
            let current = self.lines[self.cursor_line].clone();
            let above_len = self.lines[self.cursor_line - 1].graphemes(true).count();
            self.lines[self.cursor_line - 1].push_str(&current);
            self.lines.remove(self.cursor_line);
            self.cursor_line -= 1;
            self.cursor_col = above_len;
        }
    }

    /// Deletes one grapheme under the cursor; merges with next line at EOL.
    pub fn delete(&mut self) {
        let line = self
            .lines
            .get(self.cursor_line)
            .expect("cursor line always present");
        let line_len = line.graphemes(true).count();
        if self.cursor_col < line_len {
            let mut chars: Vec<&str> = line.graphemes(true).collect();
            chars.remove(self.cursor_col);
            let joined = chars.concat();
            self.lines[self.cursor_line] = joined;
            self.clamp_col();
            return;
        }
        if self.cursor_line + 1 < self.lines.len() {
            let next = self.lines[self.cursor_line + 1].clone();
            self.lines[self.cursor_line].push_str(&next);
            self.lines.remove(self.cursor_line + 1);
        }
    }

    /// Removes the entire current line (Ctrl+U style kill line).
    #[allow(dead_code)]
    pub fn kill_line(&mut self) {
        if self.cursor_line < self.lines.len() {
            self.lines.remove(self.cursor_line);
        }
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_line = self.cursor_line.min(self.lines.len() - 1);
        self.cursor_col = 0;
    }

    // --- navigation ---------------------------------------------------

    pub fn move_left(&mut self) {
        if self.cursor_col > 0 {
            self.cursor_col -= 1;
        } else if self.cursor_line > 0 {
            self.cursor_line -= 1;
            self.cursor_col = self.current_len();
        }
        self.sticky_col = None;
    }

    pub fn move_right(&mut self) {
        if self.cursor_col < self.current_len() {
            self.cursor_col += 1;
        } else if self.cursor_line + 1 < self.lines.len() {
            self.cursor_line += 1;
            self.cursor_col = 0;
        }
        self.sticky_col = None;
    }

    pub fn move_home(&mut self) {
        self.cursor_col = 0;
        self.sticky_col = None;
    }

    pub fn move_end(&mut self) {
        self.cursor_col = self.current_len();
        self.sticky_col = None;
    }

    pub fn move_word_left(&mut self) {
        let line = self.current_text();
        let chars: Vec<&str> = line.graphemes(true).collect();
        let mut pos = self.cursor_col.min(chars.len());
        // Skip whitespace cluster, then the word cluster.
        while pos > 0
            && chars[pos - 1]
                .chars()
                .all(|c| c.is_whitespace() || c == '·')
        {
            pos -= 1;
        }
        while pos > 0
            && !chars[pos - 1]
                .chars()
                .all(|c| c.is_whitespace() || c == '·')
        {
            pos -= 1;
        }
        self.cursor_col = pos;
        self.sticky_col = None;
    }

    pub fn move_word_right(&mut self) {
        let line = self.current_text();
        let chars: Vec<&str> = line.graphemes(true).collect();
        let mut pos = self.cursor_col.min(chars.len());
        while pos < chars.len() && chars[pos].chars().all(|c| c.is_whitespace() || c == '·') {
            pos += 1;
        }
        while pos < chars.len() && !chars[pos].chars().all(|c| c.is_whitespace() || c == '·') {
            pos += 1;
        }
        self.cursor_col = pos;
        self.sticky_col = None;
    }

    pub fn move_up(&mut self) {
        let sticky = *self.sticky_col.get_or_insert(self.cursor_col);
        if self.cursor_line == 0 {
            self.cursor_col = 0;
            return;
        }
        self.cursor_line -= 1;
        self.cursor_col = sticky.min(self.current_len());
    }

    pub fn move_down(&mut self) {
        let sticky = *self.sticky_col.get_or_insert(self.cursor_col);
        if self.cursor_line + 1 >= self.lines.len() {
            self.cursor_col = self.current_len();
            return;
        }
        self.cursor_line += 1;
        self.cursor_col = sticky.min(self.current_len());
    }

    // --- history ------------------------------------------------------

    #[allow(dead_code)]
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Records the current draft into history and clears the editor.
    /// Consecutive duplicates are skipped.
    pub fn commit_history(&mut self) -> String {
        let text = self.text();
        let text = text.trim().to_owned();
        if !text.is_empty()
            && self
                .history
                .last()
                .map(|last| last != &text)
                .unwrap_or(true)
        {
            self.history.push(text.clone());
            if self.history.len() > HISTORY_LIMIT {
                self.history.remove(0);
            }
        }
        self.reset();
        text
    }

    /// Steps backward through history (Up at a single-line top).
    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_pos = match self.history_pos {
            None => {
                self.draft = Some(self.text());
                0
            }
            Some(pos) => (pos + 1).min(self.history.len() - 1),
        };
        self.history_pos = Some(next_pos);
        self.set_text(self.history[self.history.len() - 1 - next_pos].clone());
    }

    /// Steps forward; reaching the end restores the draft.
    pub fn history_next(&mut self) {
        let Some(pos) = self.history_pos else {
            return;
        };
        if pos == 0 {
            self.history_pos = None;
            let draft = self.draft.take().unwrap_or_default();
            self.set_text(draft);
            return;
        }
        self.history_pos = Some(pos - 1);
        let text = self.history[self.history.len() - 1 - (pos - 1)].clone();
        self.set_text(text);
    }

    /// Replaces the trailing word (the run of non-space graphemes ending
    /// at the cursor) with `replacement`. Used by completion.
    pub fn complete_last_word(&mut self, replacement: &str) {
        let line = self.current_text();
        let chars: Vec<&str> = line.graphemes(true).collect();
        let cursor = self.cursor_col.min(chars.len());
        let mut start = cursor;
        while start > 0 && !chars[start - 1].chars().all(|c| c.is_whitespace()) {
            start -= 1;
        }
        let head: String = chars[..start].concat();
        let tail: String = chars[cursor..].concat();
        self.lines[self.cursor_line] = format!("{head}{replacement}{tail}");
        self.cursor_col = head.graphemes(true).count() + replacement.graphemes(true).count();
        self.clamp_col();
    }

    /// The word currently under/ending at the cursor (candidates for
    /// completion).
    pub fn last_word(&self) -> String {
        let line = self.current_text();
        let chars: Vec<&str> = line.graphemes(true).collect();
        let mut start = self.cursor_col.min(chars.len());
        while start > 0 && !chars[start - 1].chars().all(|c| c.is_whitespace()) {
            start -= 1;
        }
        chars[start..self.cursor_col.min(chars.len())].concat()
    }

    // --- maintenance --------------------------------------------------

    pub fn set_text(&mut self, text: String) {
        self.lines = text.split('\n').map(String::from).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_line = (self.lines.len() - 1).min(self.cursor_line);
        self.cursor_line = self.cursor_line.min(self.lines.len() - 1);
        self.cursor_col = self.current_len();
    }

    pub fn reset(&mut self) {
        self.lines = vec![String::new()];
        self.cursor_line = 0;
        self.cursor_col = 0;
        self.history_pos = None;
        self.draft = None;
        self.sticky_col = None;
    }

    fn current_len(&self) -> usize {
        self.lines
            .get(self.cursor_line)
            .map(|l| l.graphemes(true).count())
            .unwrap_or(0)
    }

    fn current_text(&self) -> String {
        self.lines
            .get(self.cursor_line)
            .cloned()
            .unwrap_or_default()
    }

    fn clamp_col(&mut self) {
        self.cursor_col = self.cursor_col.min(self.current_len());
    }
}

fn split_at_grapheme(line: &str, at: usize) -> (String, String) {
    let chars: Vec<&str> = line.graphemes(true).collect();
    let at = at.min(chars.len());
    (chars[..at].concat(), chars[at..].concat())
}

fn drop_last_grapheme(line: &str, at: usize) -> String {
    let chars: Vec<&str> = line.graphemes(true).collect();
    let at = at.min(chars.len());
    let mut chars = chars;
    chars.remove(at);
    chars.concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_text() {
        let mut e = Editor::new();
        e.insert("hello");
        e.insert(" world");
        assert_eq!(e.text(), "hello world");
    }

    #[test]
    fn newline_moves_cursor_to_line_end() {
        let mut e = Editor::new();
        e.insert("ab");
        e.newline();
        e.insert("cd");
        assert_eq!(e.lines(), &["ab".to_owned(), "cd".to_owned()]);
        assert_eq!(e.cursor(), (1, 2));
    }

    #[test]
    fn backspace_merges_lines_with_unicode() {
        let mut e = Editor::new();
        e.insert("日本");
        e.newline();
        e.insert("🙋 test");
        assert_eq!(e.cursor(), (1, 6));
        // Six backspaces clear the second line entirely.
        for _ in 0..6 {
            e.backspace();
        }
        assert_eq!(e.cursor(), (1, 0));
        e.backspace();
        assert_eq!(e.lines(), &["日本".to_owned()]);
        assert_eq!(e.cursor(), (0, 2));
    }

    #[test]
    fn grapheme_clusters_are_atomic() {
        // 👨‍👩‍👧 family emoji is one grapheme cluster.
        let mut e = Editor::new();
        e.insert("a🧑‍🤝‍🧑b");
        assert_eq!(e.grapheme_len(), 3);
        e.move_left();
        e.backspace();
        assert_eq!(e.text(), "ab");
    }

    #[test]
    fn delete_merges_forward() {
        let mut e = Editor::new();
        e.insert("abc");
        e.newline();
        e.insert("def");
        assert_eq!(e.cursor(), (1, 3));
        e.move_left();
        e.move_left();
        e.move_left();
        assert_eq!(e.cursor(), (1, 0));
        e.move_left(); // wraps to end of previous line
        assert_eq!(e.cursor(), (0, 3));
        e.delete();
        assert_eq!(e.lines(), &["abcdef".to_owned()]);
        assert_eq!(e.cursor(), (0, 3));
    }

    #[test]
    fn word_navigation_respects_boundaries() {
        let mut e = Editor::new();
        e.insert("foo bar  baz");
        e.move_end();
        e.move_word_left();
        assert_eq!(e.cursor_col, 9);
        e.move_word_left();
        assert_eq!(e.cursor_col, 4);
        e.move_word_left();
        assert_eq!(e.cursor_col, 0);
        e.move_word_right();
        e.move_word_right();
        assert_eq!(e.cursor_col, 7);
    }

    #[test]
    fn vertical_navigation_keeps_sticky_column() {
        let mut e = Editor::new();
        e.insert("short\na much longer line here\nmid");
        e.move_up();
        e.move_up();
        e.move_end();
        assert_eq!(e.cursor(), (0, 5));
        e.move_down();
        assert_eq!(e.cursor(), (1, 5));
    }

    #[test]
    fn history_cycles_with_draft() {
        let mut e = Editor::new();
        e.insert("first prompt");
        let committed = e.commit_history();
        assert_eq!(committed, "first prompt");
        e.insert("draft");
        e.history_prev();
        assert_eq!(e.text(), "first prompt");
        e.history_prev(); // stays at oldest
        assert_eq!(e.text(), "first prompt");
        e.history_next();
        assert_eq!(e.text(), "draft");
        e.history_next(); // already at draft; no change
        assert_eq!(e.text(), "draft");
        e.history_prev();
        assert_eq!(e.text(), "first prompt");
        e.history_next();
        assert_eq!(e.text(), "draft");
    }

    #[test]
    fn commit_history_skips_duplicates_and_resets() {
        let mut e = Editor::new();
        e.insert("same");
        e.commit_history();
        assert!(e.is_empty());
        e.insert("same");
        e.commit_history();
        assert_eq!(e.history().len(), 1);
    }

    #[test]
    fn kill_line_clears() {
        let mut e = Editor::new();
        e.insert("alpha\nbeta");
        e.move_up();
        e.move_home();
        e.kill_line();
        assert_eq!(e.text(), "beta");
        e.move_end();
        e.kill_line();
        assert!(e.is_empty());
    }

    #[test]
    fn completion_replaces_last_word() {
        let mut e = Editor::new();
        e.insert("look at src/run");
        let word = e.last_word();
        assert_eq!(word, "src/run");
        e.complete_last_word("src/runtime.rs");
        assert_eq!(e.text(), "look at src/runtime.rs");
    }

    #[test]
    fn insert_multiline_block() {
        let mut e = Editor::new();
        e.insert("a");
        e.move_home();
        e.insert("x\ny\n");
        assert_eq!(e.text(), "x\ny\na");
        assert_eq!(e.cursor(), (2, 0));
    }
}
