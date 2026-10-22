//! Generic searchable, groupable picker state (no rendering). Shared by
//! the model picker, command palette, session picker and theme picker.

use crate::commands::fuzzy_score;

/// One selectable row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Stable identity (what gets acted upon, e.g. `provider/model`).
    pub id: String,
    /// Display text.
    pub label: String,
    /// Secondary line under the label.
    pub detail: Option<String>,
    /// Group name (renders as its own non-selectable header).
    pub group: Option<String>,
    /// Capability badges rendered inline after the label.
    pub badges: Vec<String>,
}

impl Row {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            detail: None,
            group: None,
            badges: Vec::new(),
        }
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }

    pub fn badges(mut self, badges: Vec<String>) -> Self {
        self.badges = badges;
        self
    }
}

/// A filterable, navigable list.
#[derive(Debug, Clone, Default)]
pub struct Picker {
    rows: Vec<Row>,
    query: String,
    /// Visible rows (after filtering).
    visible: Vec<Row>,
    /// Cursor into `visible`.
    cursor: usize,
}

impl Picker {
    pub fn new(rows: Vec<Row>) -> Self {
        let mut picker = Self {
            rows,
            ..Default::default()
        };
        picker.refilter_keep_cursor();
        picker
    }

    pub fn set_rows(&mut self, rows: Vec<Row>) {
        let query = self.query.clone();
        let cursor_id = self.selected().map(|r| r.id.clone());
        self.rows = rows;
        self.query = query;
        self.refilter_keep_cursor();
        if let Some(id) = cursor_id {
            // Prefer to land back on the same row when it survived.
            if let Some(pos) = self.visible.iter().position(|r| r.id == id) {
                self.cursor = pos;
            }
        }
        self.clamp_cursor();
    }

    #[allow(dead_code)]
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn visible(&self) -> &[Row] {
        &self.visible
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    #[allow(dead_code)]
    pub fn set_query(&mut self, query: &str) {
        self.query = query.to_owned();
        self.refilter_keep_cursor();
    }

    /// Backspaces one character from the query.
    pub fn query_backspace(&mut self) {
        let mut chars = self.query.chars().collect::<Vec<_>>();
        chars.pop();
        self.query = chars.into_iter().collect();
        self.refilter_keep_cursor();
    }

    pub fn query_char(&mut self, c: char) {
        self.query.push(c);
        self.refilter_keep_cursor();
    }

    /// The currently selected row, if any.
    pub fn selected(&self) -> Option<&Row> {
        self.visible.get(self.cursor)
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn move_up(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
        } else if !self.visible.is_empty() {
            self.cursor = self.visible.len() - 1;
        }
    }

    pub fn move_down(&mut self) {
        if self.cursor + 1 < self.visible.len() {
            self.cursor += 1;
        } else {
            self.cursor = 0;
        }
    }

    pub fn move_first(&mut self) {
        self.cursor = 0;
    }

    pub fn move_last(&mut self) {
        self.cursor = self.visible.len().saturating_sub(1);
    }

    /// Move the cursor by a full viewport while staying in bounds.
    pub fn page_down(&mut self, page: usize) {
        if self.visible.is_empty() {
            return;
        }
        self.cursor = (self.cursor + page).min(self.visible.len() - 1);
    }

    pub fn page_up(&mut self, page: usize) {
        self.cursor = self.cursor.saturating_sub(page);
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.visible.is_empty()
    }

    fn refilter_keep_cursor(&mut self) {
        let keep = self.selected().map(|row| row.id.clone());
        self.refilter();
        self.clamp_cursor();
        if let Some(id) = keep {
            if let Some(pos) = self.visible.iter().position(|row| row.id == id) {
                self.cursor = pos;
            }
        }
    }

    fn refilter(&mut self) {
        if self.query.trim().is_empty() {
            self.visible = self.rows.clone();
            return;
        }
        let mut scored: Vec<(Row, i64)> = self
            .rows
            .iter()
            .filter_map(|row| {
                // Search across both label and identity.
                let label = fuzzy_score(&self.query, &row.label);
                let id = fuzzy_score(&self.query, &row.id).map(|s| s / 2);
                let best = match (label, id) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                best.map(|score| (row.clone(), score))
            })
            .collect();
        // Preserve grouping: stable sort keeps group order intact.
        scored.sort_by_key(|(_, score)| -*score);
        self.visible = scored.into_iter().map(|(row, _)| row).collect();
    }

    fn clamp_cursor(&mut self) {
        if self.visible.is_empty() {
            self.cursor = 0;
        } else if self.cursor >= self.visible.len() {
            self.cursor = self.visible.len() - 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo() -> Vec<Row> {
        vec![
            Row::new("openai/gpt-5", "GPT 5").group("openai"),
            Row::new("openai/gpt-4.1-mini", "GPT 4.1 mini").group("openai"),
            Row::new("mock/dev", "Mock Dev").group("mock"),
        ]
    }

    #[test]
    fn filters_by_subsequence() {
        let mut picker = Picker::new(demo());
        picker.set_query("gpt");
        assert_eq!(picker.visible().len(), 2);
        picker.set_query("mock");
        assert_eq!(picker.visible().len(), 1);
        picker.set_query("zzz");
        assert!(picker.is_empty());
    }

    #[test]
    fn navigation_wraps() {
        let mut picker = Picker::new(demo());
        assert_eq!(picker.cursor(), 0);
        picker.move_up();
        assert_eq!(picker.cursor(), 2);
        picker.move_down();
        assert_eq!(picker.cursor(), 0);
        picker.move_down();
        picker.move_down();
        assert_eq!(picker.cursor(), 2);
    }

    #[test]
    fn selection_tracks_row_identity_through_filtering() {
        let mut picker = Picker::new(demo());
        picker.set_rows(demo());
        picker.set_query("mock");
        picker.set_query("");
        assert_eq!(picker.selected().expect("row").id, "mock/dev");
    }

    #[test]
    fn backspace_edits_query() {
        let mut picker = Picker::new(demo());
        picker.set_query("mock");
        picker.query_backspace();
        assert_eq!(picker.query(), "moc");
    }

    #[test]
    fn set_rows_keeps_cursor_in_bounds() {
        let mut picker = Picker::new(demo());
        picker.move_last();
        picker.set_rows(vec![Row::new("only/one", "One")]);
        assert_eq!(picker.cursor(), 0);
    }
}
