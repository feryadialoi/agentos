//! The message input: multi-line text with a cursor and a selection,
//! word moves, kill commands, undo and redo, and prompt history. Rows wrap
//! by character so the cursor position on screen always matches the text.
//!
//! The editing model follows CodeOS's editor: every move takes `select`
//! (Shift extends the selection from an anchor), typing replaces the
//! selection, words are runs of one character class (letters and digits,
//! or punctuation), and a run of typing or deleting undoes as one step.

use unicode_segmentation::UnicodeSegmentation;

use super::wrap::width;

/// What the last change was, so a run of typing undoes as one step.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Change {
    #[default]
    None,
    Typing,
    Deleting,
    Other,
}

#[derive(Clone)]
struct Snapshot {
    text: String,
    cursor: usize,
}

#[derive(Default)]
pub struct Composer {
    text: String,
    /// Byte offset, always on a grapheme boundary.
    cursor: usize,
    /// The other end of the selection, when there is one.
    anchor: Option<usize>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    last_change: Change,
    history: Vec<String>,
    /// Index into `history` while browsing it.
    browsing: Option<usize>,
    /// What was typed before history browsing started.
    draft: String,
}

/// The composer laid out for a width: rows of text, the byte offset each
/// row starts at, and where the cursor is.
pub struct Layout {
    pub rows: Vec<String>,
    pub starts: Vec<usize>,
    pub cursor_row: usize,
    pub cursor_col: usize,
}

#[derive(PartialEq)]
enum Class {
    Space,
    Word,
    Punct,
}

fn class(c: char) -> Class {
    if c.is_whitespace() {
        Class::Space
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Punct
    }
}

impl Composer {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The `@file` that is typed at the cursor: where it begins, and what
    /// stands after the `@`.
    pub fn mention(&self) -> Option<(usize, &str)> {
        let before = &self.text[..self.cursor];
        let line = before.rfind('\n').map_or(0, |at| at + 1);
        let begins = |at: &usize| {
            before[..*at]
                .chars()
                .next_back()
                .is_none_or(char::is_whitespace)
        };
        let found = before[line..].rmatch_indices('@').map(|(at, _)| line + at);
        let at = found.into_iter().find(begins)?;
        let typed = &before[at + 1..];
        match typed.strip_prefix('"') {
            Some(quoted) => (!quoted.contains('"')).then_some((at, quoted)),
            None => (!typed.contains(char::is_whitespace)).then_some((at, typed)),
        }
    }

    /// Puts `with` in the place of the text from `from` to the cursor.
    pub fn complete(&mut self, from: usize, with: &str) {
        self.begin(Change::Other);
        self.text.replace_range(from..self.cursor, with);
        self.cursor = from + with.len();
        self.anchor = None;
        self.browsing = None;
    }

    /// Replaces the text (history browsing, restoring queued messages).
    pub fn set(&mut self, text: &str) {
        self.begin(Change::Other);
        self.text = text.to_owned();
        self.cursor = self.text.len();
        self.anchor = None;
        self.browsing = None;
    }

    pub fn clear(&mut self) {
        self.set("");
    }

    /// Takes the text out and records it in history.
    pub fn submit(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.anchor = None;
        self.browsing = None;
        self.undo.clear();
        self.redo.clear();
        self.last_change = Change::None;
        if !text.trim().is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        text
    }

    // ----- undo -----

    /// Records a checkpoint unless this continues a run of the same kind
    /// of change.
    fn begin(&mut self, change: Change) {
        if change != self.last_change || change == Change::Other {
            self.undo.push(Snapshot {
                text: self.text.clone(),
                cursor: self.cursor,
            });
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
        self.last_change = change;
    }

    pub fn undo(&mut self) -> bool {
        let Some(s) = self.undo.pop() else {
            return false;
        };
        self.redo.push(Snapshot {
            text: std::mem::replace(&mut self.text, s.text),
            cursor: self.cursor,
        });
        self.cursor = s.cursor.min(self.text.len());
        self.anchor = None;
        self.last_change = Change::None;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(s) = self.redo.pop() else {
            return false;
        };
        self.undo.push(Snapshot {
            text: std::mem::replace(&mut self.text, s.text),
            cursor: self.cursor,
        });
        self.cursor = s.cursor.min(self.text.len());
        self.anchor = None;
        self.last_change = Change::None;
        true
    }

    // ----- selection -----

    /// The selected byte range, when the selection is not empty.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        (a != self.cursor).then(|| (a.min(self.cursor), a.max(self.cursor)))
    }

    pub fn selected_text(&self) -> Option<String> {
        self.selection().map(|(a, b)| self.text[a..b].to_owned())
    }

    #[cfg(test)]
    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.cursor = self.text.len();
    }

    /// Moves the cursor to `pos`, extending the selection when `select`.
    fn move_to(&mut self, pos: usize, select: bool) {
        if select {
            self.anchor.get_or_insert(self.cursor);
        } else {
            self.anchor = None;
        }
        self.cursor = pos;
        self.last_change = Change::None;
    }

    /// Deletes the selection. Returns false when there was none.
    fn delete_selection(&mut self) -> bool {
        match self.selection() {
            Some((a, b)) => {
                self.text.replace_range(a..b, "");
                self.cursor = a;
                self.anchor = None;
                true
            }
            None => {
                self.anchor = None;
                false
            }
        }
    }

    /// Removes and returns the selected text.
    pub fn cut(&mut self) -> Option<String> {
        let text = self.selected_text()?;
        self.begin(Change::Other);
        self.delete_selection();
        Some(text)
    }

    // ----- editing -----

    pub fn insert(&mut self, s: &str) {
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        // One character is typing, also when it replaces a selection: the
        // selecting move ended the last run, so this still checkpoints, and
        // the rest of the word joins it.
        let typing = s.chars().count() == 1 && s != "\n";
        self.begin(if typing {
            Change::Typing
        } else {
            Change::Other
        });
        self.delete_selection();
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

    fn remove(&mut self, from: usize, to: usize) {
        if from < to {
            self.begin(Change::Deleting);
            self.text.replace_range(from..to, "");
            self.cursor = from;
        }
    }

    pub fn backspace(&mut self) {
        if self.selection().is_some() {
            self.begin(Change::Other);
            self.delete_selection();
            return;
        }
        self.anchor = None;
        let p = self.prev_boundary(self.cursor);
        self.remove(p, self.cursor);
    }

    pub fn delete(&mut self) {
        if self.selection().is_some() {
            self.begin(Change::Other);
            self.delete_selection();
            return;
        }
        self.anchor = None;
        let n = self.next_boundary(self.cursor);
        self.remove(self.cursor, n);
    }

    pub fn left(&mut self, select: bool) {
        let pos = match (select, self.selection()) {
            (false, Some((a, _))) => a,
            _ => self.prev_boundary(self.cursor),
        };
        self.move_to(pos, select);
    }

    pub fn right(&mut self, select: bool) {
        let pos = match (select, self.selection()) {
            (false, Some((_, b))) => b,
            _ => self.next_boundary(self.cursor),
        };
        self.move_to(pos, select);
    }

    /// Start of the word before `at`: skip spaces, then one class run.
    fn word_start_before(&self, at: usize) -> usize {
        let chars: Vec<(usize, char)> = self.text[..at].char_indices().collect();
        let mut i = chars.len();
        while i > 0 && class(chars[i - 1].1) == Class::Space {
            i -= 1;
        }
        if i == 0 {
            return 0;
        }
        let k = class(chars[i - 1].1);
        while i > 0 && class(chars[i - 1].1) == k {
            i -= 1;
        }
        chars.get(i).map(|(b, _)| *b).unwrap_or(0)
    }

    /// End of the word after `at`: skip spaces, then one class run.
    fn word_end_after(&self, at: usize) -> usize {
        let mut it = self.text[at..].char_indices().peekable();
        while it.peek().is_some_and(|(_, c)| class(*c) == Class::Space) {
            it.next();
        }
        let Some(&(_, first)) = it.peek() else {
            return self.text.len();
        };
        let k = class(first);
        while it.peek().is_some_and(|(_, c)| class(*c) == k) {
            it.next();
        }
        it.peek().map(|(b, _)| at + b).unwrap_or(self.text.len())
    }

    pub fn word_left(&mut self, select: bool) {
        let p = self.word_start_before(self.cursor);
        self.move_to(p, select);
    }

    pub fn word_right(&mut self, select: bool) {
        let p = self.word_end_after(self.cursor);
        self.move_to(p, select);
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

    pub fn home(&mut self, select: bool) {
        let p = self.line_start();
        self.move_to(p, select);
    }

    pub fn end(&mut self, select: bool) {
        let p = self.line_end();
        self.move_to(p, select);
    }

    pub fn kill_to_start(&mut self) {
        let s = self.line_start();
        self.anchor = None;
        if s == self.cursor && s > 0 {
            // At a line start: join with the previous line.
            self.backspace();
            return;
        }
        self.remove(s, self.cursor);
    }

    pub fn kill_to_end(&mut self) {
        let e = self.line_end();
        self.anchor = None;
        if e == self.cursor {
            self.delete();
            return;
        }
        let c = self.cursor;
        self.remove(c, e);
        self.cursor = c;
    }

    pub fn delete_word_back(&mut self) {
        if self.selection().is_some() {
            self.backspace();
            return;
        }
        let s = self.word_start_before(self.cursor);
        self.remove(s, self.cursor);
    }

    // ----- layout -----

    /// Lays the text out in rows of at most `cols` columns.
    pub fn layout(&self, cols: usize) -> Layout {
        let cols = cols.max(1);
        let mut rows = vec![String::new()];
        let mut starts = vec![0usize];
        let mut row_w = 0usize;
        let mut cursor_row = 0;
        let mut cursor_col = 0;
        let mut placed = false;
        for (i, g) in self.text.grapheme_indices(true) {
            if g == "\n" || g == "\r\n" {
                if i == self.cursor {
                    cursor_row = rows.len() - 1;
                    cursor_col = row_w;
                    placed = true;
                }
                rows.push(String::new());
                starts.push(i + g.len());
                row_w = 0;
                continue;
            }
            let w = width(g);
            if row_w + w > cols {
                rows.push(String::new());
                starts.push(i);
                row_w = 0;
            }
            if i == self.cursor {
                cursor_row = rows.len() - 1;
                cursor_col = row_w;
                placed = true;
            }
            rows.last_mut().expect("row").push_str(g);
            row_w += w;
        }
        if !placed {
            cursor_row = rows.len() - 1;
            cursor_col = row_w;
            if cursor_col >= cols {
                rows.push(String::new());
                starts.push(self.text.len());
                cursor_row += 1;
                cursor_col = 0;
            }
        }
        Layout {
            rows,
            starts,
            cursor_row,
            cursor_col,
        }
    }

    /// The byte offset at a visual row and column (a click), clamped to
    /// the row's end.
    pub fn offset_at(&self, cols: usize, row: usize, col: usize) -> usize {
        let layout = self.layout(cols);
        let row = row.min(layout.rows.len() - 1);
        let mut pos = layout.starts[row];
        let mut w = 0;
        for g in layout.rows[row].graphemes(true) {
            let gw = width(g);
            // Round to the nearer half of a wide character.
            if w + gw.div_ceil(2) > col {
                return pos;
            }
            w += gw;
            pos += g.len();
        }
        pos
    }

    /// Places the cursor at a clicked position, extending the selection
    /// when dragging.
    pub fn click(&mut self, cols: usize, row: usize, col: usize, select: bool) {
        let p = self.offset_at(cols, row, col);
        self.move_to(p, select);
    }

    /// Moves the cursor one visual row up or down, keeping its column.
    /// Returns false when it is already on the first or last row.
    pub fn vertical(&mut self, cols: usize, down: bool, select: bool) -> bool {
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
        let p = self.offset_at(cols, target, layout.cursor_col);
        self.move_to(p, select);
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
        self.anchor = None;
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
        c.word_left(false);
        c.insert("big ");
        assert_eq!(c.text(), "hello big world");
        c.home(false);
        c.delete();
        assert_eq!(c.text(), "ello big world");
    }

    #[test]
    fn words_stop_at_punctuation() {
        let mut c = Composer::default();
        c.insert("foo.bar baz");
        c.word_left(false);
        assert_eq!(c.cursor, 8);
        c.word_left(false);
        assert_eq!(c.cursor, 4);
        c.word_left(false);
        assert_eq!(c.cursor, 3);
        c.word_right(false);
        assert_eq!(c.cursor, 4);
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
    fn shift_selection_is_replaced_by_typing() {
        let mut c = Composer::default();
        c.insert("hello world");
        c.word_left(true);
        assert_eq!(c.selected_text().as_deref(), Some("world"));
        for ch in "there".chars() {
            c.insert(&ch.to_string());
        }
        assert_eq!(c.text(), "hello there");
        assert!(c.undo());
        assert_eq!(
            c.text(),
            "hello world",
            "replacing a word undoes in one step"
        );
        assert!(c.redo());
        c.select_all();
        assert_eq!(c.cut().as_deref(), Some("hello there"));
        assert!(c.is_empty());
    }

    #[test]
    fn left_without_shift_collapses_selection_to_its_start() {
        let mut c = Composer::default();
        c.insert("abc");
        c.left(true);
        c.left(true);
        c.left(false);
        assert_eq!(c.cursor, 1);
        assert!(c.selection().is_none());
    }

    #[test]
    fn typing_undoes_as_one_step_and_redoes() {
        let mut c = Composer::default();
        for ch in "hello".chars() {
            c.insert(&ch.to_string());
        }
        c.insert(" ");
        c.insert("\n");
        for ch in "world".chars() {
            c.insert(&ch.to_string());
        }
        assert!(c.undo());
        assert_eq!(c.text(), "hello \n");
        assert!(c.undo());
        assert_eq!(c.text(), "hello ");
        assert!(c.undo());
        assert_eq!(c.text(), "");
        assert!(c.redo());
        assert_eq!(c.text(), "hello ");
    }

    #[test]
    fn backspace_run_undoes_as_one_step() {
        let mut c = Composer::default();
        c.insert("abc ");
        c.insert("x");
        c.backspace();
        c.backspace();
        assert_eq!(c.text(), "abc");
        assert!(c.undo());
        assert_eq!(c.text(), "abc x");
    }

    #[test]
    fn emoji_is_one_step() {
        let mut c = Composer::default();
        c.insert("a👍🏽b");
        c.left(false);
        c.left(false);
        assert_eq!(c.cursor, 1);
        c.delete();
        assert_eq!(c.text(), "ab");
    }

    #[test]
    fn layout_wraps_and_places_cursor() {
        let mut c = Composer::default();
        c.insert("abcdef\ngh");
        let l = c.layout(4);
        assert_eq!(l.rows, vec!["abcd", "ef", "gh"]);
        assert_eq!(l.starts, vec![0, 4, 7]);
        assert_eq!((l.cursor_row, l.cursor_col), (2, 2));
    }

    #[test]
    fn click_maps_row_and_column() {
        let mut c = Composer::default();
        c.insert("abcdef\ngh");
        c.click(4, 1, 1, false);
        assert_eq!(c.cursor, 5);
        c.click(4, 2, 9, true);
        assert_eq!(c.selected_text().as_deref(), Some("f\ngh"));
    }

    #[test]
    fn vertical_moves_keep_column() {
        let mut c = Composer::default();
        c.insert("abc\ndef");
        assert!(c.vertical(10, false, false));
        let l = c.layout(10);
        assert_eq!((l.cursor_row, l.cursor_col), (0, 3));
        assert!(!c.vertical(10, false, false));
        assert!(c.vertical(10, true, false));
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
