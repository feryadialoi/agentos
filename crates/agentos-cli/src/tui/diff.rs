//! A change of a file as rows: the code in its syntax colors on a tint that
//! says what was removed and what was added, with the changed words stronger.
//! Wide enough, old and new stand side by side.

use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use serde_json::Value;
use similar::{ChangeTag, DiffOp, TextDiff};
use unicode_segmentation::UnicodeSegmentation;

use super::code::{self, Language};
use super::theme::{self, Side};
use super::wrap::width;

/// From this width on, old and new stand side by side.
const SIDE_BY_SIDE: usize = 100;
/// Unchanged lines shown around a change.
const CONTEXT: usize = 3;

type Spans = Vec<Span<'static>>;

/// What a file tool changes.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub path: String,
    pub old: String,
    pub new: String,
    /// The texts are the whole file, so their lines can be numbered.
    pub whole: bool,
}

impl Change {
    /// The change that a call of one of our own file tools makes.
    pub fn of_call(tool: &str, input: &Value) -> Option<Self> {
        let get = |key: &str| input.get(key).and_then(Value::as_str);
        let (old, new) = match tool {
            "edit_file" => (get("old_string")?, get("new_string")?),
            "write_file" => ("", get("content")?),
            _ => return None,
        };
        Some(Self {
            path: get("path").unwrap_or_default().to_owned(),
            old: old.to_owned(),
            new: new.to_owned(),
            whole: tool == "write_file",
        })
    }

    /// Lines added and removed.
    pub fn counts(&self) -> (usize, usize) {
        let diff = TextDiff::from_lines(&self.old, &self.new);
        let count = |tag| diff.iter_all_changes().filter(|c| c.tag() == tag).count();
        (count(ChangeTag::Insert), count(ChangeTag::Delete))
    }

    /// The rows of the change, at most `max` of them, and how many were left
    /// out.
    pub fn render(&self, cols: usize, max: usize) -> (Vec<Line<'static>>, usize) {
        let split = cols >= SIDE_BY_SIDE && !self.old.is_empty() && !self.new.is_empty();
        let last = self.old.lines().count().max(self.new.lines().count());
        let digits = match self.whole {
            true => last.to_string().len(),
            false => 0,
        };
        let mut out: Vec<Line<'static>> = Vec::new();
        // Below each other, a block's removed lines come before its added ones.
        let mut added: Vec<Half> = Vec::new();
        let below = |out: &mut Vec<Line<'static>>, half: &Half| {
            out.extend(half.rows(cols, digits).into_iter().map(Line::from));
        };
        for row in rows(self) {
            match row {
                Row::Pair(left, right) if split => {
                    let side = (cols - 1) / 2;
                    let rows = |half: Option<Half>| {
                        half.map(|half| half.rows(side, digits)).unwrap_or_default()
                    };
                    let (left, right) = (rows(left), rows(right));
                    for i in 0..left.len().max(right.len()) {
                        let blank = || vec![Span::raw(" ".repeat(side))];
                        let mut spans = left.get(i).cloned().unwrap_or_else(blank);
                        spans.push(Span::raw(" "));
                        spans.extend(right.get(i).cloned().unwrap_or_else(blank));
                        out.push(Line::from(spans));
                    }
                }
                Row::Pair(left, right) => {
                    let same = left.as_ref().is_some_and(|half| half.side.is_none());
                    if same {
                        added.drain(..).for_each(|half| below(&mut out, &half));
                    } else if let Some(left) = left {
                        below(&mut out, &left);
                    }
                    match right {
                        // An unchanged line has the number it has now.
                        Some(right) if same => below(&mut out, &right),
                        right => added.extend(right),
                    }
                }
                Row::Skipped(n) => {
                    added.drain(..).for_each(|half| below(&mut out, &half));
                    let s = if n == 1 { "" } else { "s" };
                    let text = format!("  ⋯ {n} unchanged line{s}");
                    out.push(Line::from(Span::styled(text, theme::faint())));
                }
            }
        }
        added.drain(..).for_each(|half| below(&mut out, &half));
        let more = out.len().saturating_sub(max);
        out.truncate(max);
        (out, more)
    }
}

/// One line of the old or the new text.
#[derive(Clone)]
struct Half {
    /// `None` for a line that did not change.
    side: Option<Side>,
    number: usize,
    code: Spans,
}

enum Row {
    Pair(Option<Half>, Option<Half>),
    Skipped(usize),
}

fn rows(change: &Change) -> Vec<Row> {
    let language = Language::of_path(&change.path);
    let diff = TextDiff::from_lines(&change.old, &change.new);
    let old_code = code::lines(language, &change.old);
    let new_code = code::lines(language, &change.new);
    let half = |code: &[Spans], i: usize, side| Half {
        side,
        number: i + 1,
        code: code.get(i).cloned().unwrap_or_default(),
    };
    let mut out = Vec::new();
    let ops = diff.ops();
    for (n, op) in ops.iter().enumerate() {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = *op
        {
            // Before the first change only the end matters, after the last
            // one only the start.
            let head = if n == 0 { 0 } else { CONTEXT };
            let tail = if n + 1 == ops.len() { 0 } else { CONTEXT };
            let skipped = len.saturating_sub(head + tail);
            for i in 0..len {
                if skipped > 1 && i >= head && i < head + skipped {
                    // What comes after the last change is no news.
                    if i == head && n + 1 < ops.len() {
                        out.push(Row::Skipped(skipped));
                    }
                    continue;
                }
                out.push(Row::Pair(
                    Some(half(&old_code, old_index + i, None)),
                    Some(half(&new_code, new_index + i, None)),
                ));
            }
            continue;
        }
        let (mut left, mut right) = (Vec::new(), Vec::new());
        for line in diff.iter_inline_changes(op) {
            let words: Vec<(bool, usize)> = line
                .iter_strings_lossy()
                .map(|(strong, text)| (strong, text.trim_end_matches(['\n', '\r']).len()))
                .collect();
            let (lines, code, index, side) = match line.tag() {
                ChangeTag::Delete => (&mut left, &old_code, line.old_index(), Side::Removed),
                ChangeTag::Insert => (&mut right, &new_code, line.new_index(), Side::Added),
                ChangeTag::Equal => continue,
            };
            let mut line = half(code, index.unwrap_or_default(), Some(side));
            line.code = strengthen(line.code, &words, side);
            lines.push(line);
        }
        for i in 0..left.len().max(right.len()) {
            out.push(Row::Pair(left.get(i).cloned(), right.get(i).cloned()));
        }
    }
    out
}

/// Marks the changed words, given as runs of bytes, in the colored code.
fn strengthen(code: Spans, words: &[(bool, usize)], side: Side) -> Spans {
    // A line that changed completely needs no marks inside.
    if words.iter().all(|(strong, len)| *strong || *len == 0) {
        return code;
    }
    let mut out = Vec::new();
    let mut words = words.iter().copied().filter(|(_, len)| *len > 0);
    let mut word = words.next();
    for span in code {
        let mut rest = span.content.as_ref();
        while !rest.is_empty() {
            let (strong, left) = word.unwrap_or((false, rest.len()));
            let take = left.min(rest.len());
            // Runs and spans both end at characters; if not, stop marking.
            let Some((part, after)) = rest.split_at_checked(take) else {
                out.push(Span::styled(rest.to_owned(), span.style));
                break;
            };
            let style = match strong {
                true => span.style.patch(theme::changed_word(side)),
                false => span.style,
            };
            out.push(Span::styled(part.to_owned(), style));
            rest = after;
            word = match left - take {
                0 => words.next(),
                left => Some((strong, left)),
            };
        }
    }
    out
}

impl Half {
    /// The line as rows of exactly `cols` columns.
    fn rows(&self, cols: usize, digits: usize) -> Vec<Spans> {
        let base = self.side.map(theme::changed_line).unwrap_or_default();
        let (sign, mark) = match self.side {
            Some(Side::Removed) => ("- ", base.fg(theme::DEL).add_modifier(Modifier::BOLD)),
            Some(Side::Added) => ("+ ", base.fg(theme::ADD).add_modifier(Modifier::BOLD)),
            None => ("  ", base),
        };
        let (number, no_number) = match digits {
            0 => (String::new(), String::new()),
            n => (format!("{:>n$} ", self.number), " ".repeat(n + 1)),
        };
        let start = |number: String, sign: &'static str| {
            vec![
                Span::styled(number, base.fg(theme::DIM)),
                Span::styled(sign, mark),
            ]
        };
        let room = cols.saturating_sub(no_number.len() + 2).max(1);
        let mut rows = Vec::new();
        let mut row = start(number, sign);
        let mut used = 0;
        for span in &self.code {
            let style = base.patch(span.style);
            let mut text = String::new();
            for g in span.content.graphemes(true) {
                let g = if g == "\t" { "    " } else { g };
                if g.chars().any(char::is_control) {
                    continue;
                }
                let w = width(g);
                if used + w > room {
                    row.push(Span::styled(std::mem::take(&mut text), style));
                    row.push(Span::styled(" ".repeat(room.saturating_sub(used)), base));
                    let next = start(no_number.clone(), "  ");
                    rows.push(std::mem::replace(&mut row, next));
                    used = 0;
                }
                text.push_str(g);
                used += w;
            }
            row.push(Span::styled(text, style));
        }
        row.push(Span::styled(" ".repeat(room.saturating_sub(used)), base));
        rows.push(row);
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::wrap::line_text;

    const OLD: &str = "def total(prices, discount):\n    return sum(prices) - discount\n";
    const NEW: &str =
        "def total(prices, discount):\n    return sum(prices) * (1 - discount / 100)\n";

    fn change(old: &str, new: &str, whole: bool) -> Change {
        Change {
            path: "prices.py".into(),
            old: old.into(),
            new: new.into(),
            whole,
        }
    }

    fn texts(old: &str, new: &str, cols: usize) -> Vec<String> {
        let (rows, more) = change(old, new, false).render(cols, 100);
        assert_eq!(more, 0);
        assert!(rows.iter().all(|r| width(&line_text(r)) <= cols));
        rows.iter()
            .map(|r| line_text(r).trim_end().to_owned())
            .collect()
    }

    #[test]
    fn narrow_shows_removed_above_added() {
        let rows = texts(OLD, NEW, 60);
        assert_eq!(rows[0], "  def total(prices, discount):");
        assert_eq!(rows[1], "-     return sum(prices) - discount");
        assert_eq!(rows[2], "+     return sum(prices) * (1 - discount / 100)");
        let rows = texts("a\nb\nsame\n", "c\nd\nsame\n", 60);
        assert_eq!(rows, ["- a", "- b", "+ c", "+ d", "  same"]);
    }

    #[test]
    fn wide_shows_old_beside_new() {
        let rows = texts(OLD, NEW, 110);
        assert_eq!(rows.len(), 2);
        assert!(rows[1].starts_with("-     return sum(prices) - discount "));
        assert!(rows[1].ends_with("+     return sum(prices) * (1 - discount / 100)"));
    }

    #[test]
    fn a_whole_file_has_line_numbers() {
        let old: String = (1..=12).map(|i| format!("line {i}\n")).collect();
        let new = old.replace("line 11\n", "");
        let (rows, _) = change(&old, &new, true).render(60, 100);
        let rows: Vec<String> = rows.iter().map(line_text).collect();
        assert_eq!(rows[0].trim_end(), "  ⋯ 7 unchanged lines");
        assert_eq!(rows[1].trim_end(), " 8   line 8");
        assert_eq!(rows[4].trim_end(), "11 - line 11");
        assert_eq!(rows[5].trim_end(), "11   line 12");
    }

    #[test]
    fn long_lines_wrap() {
        let old = format!("{}\nz\n", "x".repeat(50));
        let new = format!("{}\nw\n", "y".repeat(50));
        let rows = texts(&old, &new, 42);
        let long = |c: &str, n| c.repeat(n);
        assert_eq!(
            rows,
            [
                format!("- {}", long("x", 40)),
                format!("  {}", long("x", 10)),
                "- z".into(),
                format!("+ {}", long("y", 40)),
                format!("  {}", long("y", 10)),
                "+ w".into(),
            ]
        );
    }

    #[test]
    fn what_is_cut_off_is_counted() {
        let new: String = (0..20).map(|i| format!("line {i}\n")).collect();
        let change = change("", &new, true);
        let (rows, more) = change.render(60, 8);
        assert_eq!((rows.len(), more), (8, 12));
        assert_eq!(change.counts(), (20, 0));
    }
}
