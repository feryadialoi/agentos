//! The conversation as entries (your messages, answers, tool calls,
//! notices) and their rendering to rows. Rendered rows are cached per entry
//! and width, so a long session costs nothing to redraw; only a running
//! tool (its timer) is rendered fresh each frame.

use std::cell::RefCell;
use std::time::Instant;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::graphics::{id_color, placeholder};
use super::images::{Thumb, human_size};
use super::markdown;
use super::theme;
use super::wrap::{truncate, width, wrap};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ToolStatus {
    Requested,
    Approval,
    Running,
    Done,
    Failed,
    Denied,
}

#[derive(Clone, Debug)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub input: Value,
    pub status: ToolStatus,
    pub started: Option<Instant>,
    pub duration_ms: Option<u64>,
    pub error: Option<String>,
    pub output: Option<String>,
    pub expanded: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug)]
pub enum Entry {
    User(String),
    /// Answer text; `label` names the model on the first part of an answer.
    Assistant {
        text: String,
        label: Option<String>,
    },
    Tool(Tool),
    Notice {
        level: Level,
        text: String,
    },
    /// The one-line summary under a finished run.
    Footer {
        text: String,
        ok: bool,
    },
    /// Images sent with the message above.
    Images(Vec<ImageRef>),
}

/// An image in the conversation. `thumb` is set once its thumbnail is
/// uploaded to the terminal; until then (or without kitty graphics) only
/// the caption shows.
#[derive(Clone, Debug)]
pub struct ImageRef {
    pub key: u64,
    pub label: String,
    pub dims: (u32, u32),
    pub bytes: usize,
    pub thumb: Option<Thumb>,
}

struct Item {
    entry: Entry,
    rev: u64,
    cache: RefCell<Option<(usize, u64, Vec<Line<'static>>)>>,
}

#[derive(Default)]
pub struct Transcript {
    items: Vec<Item>,
    rev: u64,
}

/// All rows of the transcript for one width, and which entry owns each row.
pub struct Rendered {
    pub lines: Vec<Line<'static>>,
    pub owner: Vec<usize>,
}

impl Transcript {
    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn push(&mut self, entry: Entry) {
        self.rev += 1;
        self.items.push(Item {
            entry,
            rev: self.rev,
            cache: RefCell::new(None),
        });
    }

    #[cfg(test)]
    pub fn last(&self) -> Option<&Entry> {
        self.items.last().map(|i| &i.entry)
    }

    #[cfg(test)]
    pub fn entry(&self, index: usize) -> Option<&Entry> {
        self.items.get(index).map(|i| &i.entry)
    }

    /// Changes an entry in place and invalidates its rendering.
    pub fn update<R>(&mut self, index: usize, f: impl FnOnce(&mut Entry) -> R) -> Option<R> {
        self.rev += 1;
        let rev = self.rev;
        self.items.get_mut(index).map(|item| {
            item.rev = rev;
            f(&mut item.entry)
        })
    }

    pub fn update_last<R>(&mut self, f: impl FnOnce(&mut Entry) -> R) -> Option<R> {
        let i = self.items.len().checked_sub(1)?;
        self.update(i, f)
    }

    /// Finds a tool entry by call id.
    pub fn tool_index(&self, id: &str) -> Option<usize> {
        self.items
            .iter()
            .rposition(|i| matches!(&i.entry, Entry::Tool(t) if t.id == id))
    }

    pub fn update_tool(&mut self, id: &str, f: impl FnOnce(&mut Tool)) {
        if let Some(i) = self.tool_index(id) {
            self.update(i, |e| {
                if let Entry::Tool(t) = e {
                    f(t)
                }
            });
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.items.iter().map(|i| &i.entry)
    }

    /// Sets every tool's expanded flag.
    pub fn expand_all(&mut self, expanded: bool) {
        for i in 0..self.items.len() {
            if matches!(self.items[i].entry, Entry::Tool(_)) {
                self.update(i, |e| {
                    if let Entry::Tool(t) = e {
                        t.expanded = expanded
                    }
                });
            }
        }
    }

    /// Sets the thumbnail of every image with `key`.
    pub fn set_thumb(&mut self, key: u64, thumb: Thumb) {
        for i in 0..self.items.len() {
            let has =
                matches!(&self.items[i].entry, Entry::Images(v) if v.iter().any(|r| r.key == key));
            if has {
                self.update(i, |e| {
                    if let Entry::Images(v) = e {
                        for r in v.iter_mut().filter(|r| r.key == key) {
                            r.thumb = Some(thumb);
                        }
                    }
                });
            }
        }
    }

    pub fn any_expanded(&self) -> bool {
        self.entries()
            .any(|e| matches!(e, Entry::Tool(t) if t.expanded))
    }

    /// The text of the latest answer (all parts after the last message
    /// you sent).
    pub fn last_answer(&self) -> Option<String> {
        let start = self
            .items
            .iter()
            .rposition(|i| matches!(i.entry, Entry::User(_)))
            .map(|i| i + 1)
            .unwrap_or(0);
        let parts: Vec<&str> = self.items[start..]
            .iter()
            .filter_map(|i| match &i.entry {
                Entry::Assistant { text, .. } if !text.trim().is_empty() => Some(text.trim()),
                _ => None,
            })
            .collect();
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    pub fn render(&self, cols: usize) -> Rendered {
        let mut lines = Vec::new();
        let mut owner = Vec::new();
        let mut prev: Option<&Entry> = None;
        for (index, item) in self.items.iter().enumerate() {
            if let Some(p) = prev {
                let label_only = matches!(p, Entry::Assistant { text, .. } if text.is_empty());
                let tight = label_only
                    || matches!(
                        (p, &item.entry),
                        (Entry::Tool(_), Entry::Tool(_))
                            | (Entry::User(_), Entry::Images(_))
                            | (Entry::Tool(_), Entry::Footer { .. })
                            | (Entry::Notice { .. }, Entry::Footer { .. })
                    );
                if !tight {
                    lines.push(Line::default());
                    owner.push(index);
                }
            }
            prev = Some(&item.entry);
            let live = matches!(&item.entry, Entry::Tool(t) if t.status == ToolStatus::Running);
            let rows = if live {
                render_entry(&item.entry, cols)
            } else {
                let mut cache = item.cache.borrow_mut();
                match cache.as_ref() {
                    Some((w, rev, rows)) if *w == cols && *rev == item.rev => rows.clone(),
                    _ => {
                        let rows = render_entry(&item.entry, cols);
                        *cache = Some((cols, item.rev, rows.clone()));
                        rows
                    }
                }
            };
            owner.extend(std::iter::repeat_n(index, rows.len()));
            lines.extend(rows);
        }
        Rendered { lines, owner }
    }
}

const INDENT: usize = 2;

fn render_entry(entry: &Entry, cols: usize) -> Vec<Line<'static>> {
    match entry {
        Entry::User(text) => {
            // Labelled like an answer, so who said what reads at a glance.
            let mut out = vec![Line::from(vec![
                Span::styled("● ", theme::accent()),
                Span::styled("you", theme::key()),
            ])];
            for para in text.split('\n') {
                out.extend(wrap(
                    &[Span::raw(para.to_owned())],
                    cols,
                    &[Span::raw("  ")],
                    &[Span::raw("  ")],
                ));
            }
            out
        }
        Entry::Assistant { text, label } => {
            let mut out = Vec::new();
            if let Some(model) = label {
                let mut spans = vec![
                    Span::styled("◆ ", Style::default().fg(theme::AGENT)),
                    Span::styled(
                        "agentos",
                        Style::default()
                            .fg(theme::AGENT)
                            .add_modifier(Modifier::BOLD),
                    ),
                ];
                if !model.is_empty() {
                    spans.push(Span::styled(format!(" · {model}"), theme::dim()));
                }
                out.push(Line::from(spans));
            }
            if !text.is_empty() {
                out.extend(markdown::render(text, cols, INDENT));
            }
            out
        }
        Entry::Tool(tool) => render_tool(tool, cols),
        Entry::Images(images) => render_images(images, cols),
        Entry::Notice { level, text } => {
            let (mark, style) = match level {
                Level::Info => ("· ", theme::dim()),
                Level::Warn => ("⚠ ", Style::default().fg(theme::WARN)),
                Level::Error => ("✕ ", Style::default().fg(theme::ERR)),
            };
            wrap(
                &[Span::styled(text.clone(), style)],
                cols,
                &[Span::raw("  "), Span::styled(mark, style)],
                &[Span::raw("    ")],
            )
        }
        Entry::Footer { text, ok } => {
            let style = if *ok {
                theme::dim()
            } else {
                Style::default().fg(theme::WARN)
            };
            vec![Line::from(vec![
                Span::raw("  "),
                Span::styled(text.clone(), style),
            ])]
        }
    }
}

fn render_images(images: &[ImageRef], cols: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for img in images {
        if let Some(t) = img.thumb.filter(|t| INDENT + t.cols as usize <= cols) {
            let style = Style::default().fg(id_color(t.id));
            for row in 0..t.rows {
                let mut spans = vec![Span::raw(" ".repeat(INDENT))];
                spans.extend((0..t.cols).map(|c| Span::styled(placeholder(row, c), style)));
                out.push(Line::from(spans));
            }
        }
        let caption = format!(
            "▣ {} · {}×{} · {}",
            img.label,
            img.dims.0,
            img.dims.1,
            human_size(img.bytes)
        );
        out.push(Line::from(vec![
            Span::raw(" ".repeat(INDENT)),
            Span::styled(
                truncate(&caption, cols.saturating_sub(INDENT)),
                theme::dim(),
            ),
        ]));
    }
    out
}

/// The argument worth showing on a tool row.
pub fn tool_summary(name: &str, input: &Value) -> String {
    let get = |k: &str| input.get(k).and_then(Value::as_str);
    let s = match name {
        "shell" => get("command").map(str::to_owned),
        "grep" => get("pattern").map(|p| match get("path") {
            Some(path) => format!("{p}  in {path}"),
            None => p.to_owned(),
        }),
        "git_commit" => get("message").map(str::to_owned),
        "git_status" => Some(String::new()),
        _ => None,
    };
    let s = s.or_else(|| {
        [
            "path",
            "file_path",
            "pattern",
            "command",
            "query",
            "url",
            "name",
            "message",
        ]
        .iter()
        .find_map(|k| get(k).map(str::to_owned))
    });
    let s = s.unwrap_or_else(|| match input {
        Value::Object(m) if m.is_empty() => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    });
    s.replace('\n', " ⏎ ")
}

fn format_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", ms / 60_000, (ms / 1000) % 60)
    }
}

const SPINNER: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];

fn render_tool(tool: &Tool, cols: usize) -> Vec<Line<'static>> {
    let (icon, icon_style) = match tool.status {
        ToolStatus::Requested => ("○", theme::dim()),
        ToolStatus::Approval => (
            "?",
            Style::default()
                .fg(theme::WARN)
                .add_modifier(Modifier::BOLD),
        ),
        ToolStatus::Running => {
            let frame = tool
                .started
                .map(|s| (s.elapsed().as_millis() / 120) as usize % SPINNER.len())
                .unwrap_or(0);
            (SPINNER[frame], Style::default().fg(theme::WARN))
        }
        ToolStatus::Done => ("✓", Style::default().fg(theme::OK)),
        ToolStatus::Failed => ("✗", Style::default().fg(theme::ERR)),
        ToolStatus::Denied => ("⊘", Style::default().fg(theme::ERR)),
    };
    let right = match tool.status {
        ToolStatus::Running => tool
            .started
            .map(|s| format_ms(s.elapsed().as_millis() as u64))
            .unwrap_or_default(),
        ToolStatus::Approval => "waiting for you".to_owned(),
        ToolStatus::Denied => "denied".to_owned(),
        _ => tool.duration_ms.map(format_ms).unwrap_or_default(),
    };
    let caret = if tool.expanded { "▾ " } else { "▸ " };
    let head_w = INDENT + width(caret) + 2 + width(&tool.name) + 2;
    let right_w = width(&right);
    let room = cols.saturating_sub(head_w + right_w + 2);
    let summary = truncate(&tool_summary(&tool.name, &tool.input), room);
    let pad = cols.saturating_sub(head_w + width(&summary) + right_w);
    let mut out = vec![Line::from(vec![
        Span::raw(" ".repeat(INDENT)),
        Span::styled(caret, theme::faint()),
        Span::styled(format!("{icon} "), icon_style),
        Span::styled(tool.name.clone(), theme::bold()),
        Span::raw("  "),
        Span::styled(summary, theme::dim()),
        Span::raw(" ".repeat(pad)),
        Span::styled(right, theme::faint()),
    ])];

    let gutter = vec![
        Span::raw(" ".repeat(INDENT + 2)),
        Span::styled("│ ", theme::faint()),
    ];
    if let Some(err) = &tool.error {
        if !tool.expanded {
            let first = err.lines().next().unwrap_or("");
            let msg = truncate(first, cols.saturating_sub(INDENT + 4));
            out.push(Line::from(
                gutter
                    .iter()
                    .cloned()
                    .chain([Span::styled(msg, Style::default().fg(theme::ERR))])
                    .collect::<Vec<_>>(),
            ));
        }
    }
    if !tool.expanded {
        return out;
    }
    let block = |text: &str, style: Style, max: usize, out: &mut Vec<Line<'static>>| {
        let lines: Vec<&str> = text.trim_end().lines().collect();
        for l in lines.iter().take(max) {
            out.extend(wrap(
                &[Span::styled((*l).to_owned(), style)],
                cols,
                &gutter,
                &gutter,
            ));
        }
        if lines.len() > max {
            out.push(Line::from(
                gutter
                    .iter()
                    .cloned()
                    .chain([Span::styled(
                        format!("… {} more lines", lines.len() - max),
                        theme::faint(),
                    )])
                    .collect::<Vec<_>>(),
            ));
        }
    };
    let get = |k: &str| tool.input.get(k).and_then(Value::as_str);
    match tool.name.as_str() {
        "shell" => block(
            &format!("$ {}", get("command").unwrap_or("")),
            theme::bold(),
            40,
            &mut out,
        ),
        "edit_file" => {
            block(get("path").unwrap_or(""), theme::bold(), 1, &mut out);
            let del: String = get("old_string")
                .unwrap_or("")
                .lines()
                .map(|l| format!("- {l}\n"))
                .collect();
            let add: String = get("new_string")
                .unwrap_or("")
                .lines()
                .map(|l| format!("+ {l}\n"))
                .collect();
            block(&del, Style::default().fg(theme::DEL), 40, &mut out);
            block(&add, Style::default().fg(theme::ADD), 40, &mut out);
        }
        "write_file" => {
            block(get("path").unwrap_or(""), theme::bold(), 1, &mut out);
            block(
                get("content").unwrap_or(""),
                Style::default().fg(theme::ADD),
                30,
                &mut out,
            );
        }
        _ => {
            let pretty = serde_json::to_string_pretty(&tool.input).unwrap_or_default();
            if pretty != "{}" {
                block(&pretty, theme::dim(), 30, &mut out);
            }
        }
    }
    if let Some(err) = &tool.error {
        block(err, Style::default().fg(theme::ERR), 40, &mut out);
    }
    match &tool.output {
        Some(output) if !output.trim().is_empty() => {
            out.push(Line::from(
                gutter
                    .iter()
                    .cloned()
                    .chain([Span::styled("output", theme::faint())])
                    .collect::<Vec<_>>(),
            ));
            block(output, Style::default(), 200, &mut out);
        }
        Some(_) => {}
        None if matches!(tool.status, ToolStatus::Done) => out.push(Line::from(
            gutter
                .iter()
                .cloned()
                .chain([Span::styled(
                    "output shows when the run ends",
                    theme::faint(),
                )])
                .collect::<Vec<_>>(),
        )),
        None => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::wrap::line_text;
    use serde_json::json;

    fn tool(name: &str, input: Value) -> Tool {
        Tool {
            id: "t1".into(),
            name: name.into(),
            input,
            status: ToolStatus::Done,
            started: None,
            duration_ms: Some(12),
            error: None,
            output: Some("line one\nline two".into()),
            expanded: false,
        }
    }

    #[test]
    fn tool_row_shows_summary_and_duration_on_one_row() {
        let t = tool("read_file", json!({"path": "src/main.rs"}));
        let rows = render_tool(&t, 50);
        assert_eq!(rows.len(), 1);
        let text = line_text(&rows[0]);
        assert!(text.contains("read_file  src/main.rs"), "{text}");
        assert!(text.ends_with("12ms"), "{text}");
        assert_eq!(width(&text), 50);
    }

    #[test]
    fn expanded_edit_shows_diff_and_output() {
        let mut t = tool(
            "edit_file",
            json!({"path": "a.rs", "old_string": "x", "new_string": "y"}),
        );
        t.expanded = true;
        let text: Vec<String> = render_tool(&t, 60).iter().map(line_text).collect();
        assert!(text.iter().any(|l| l.ends_with("- x")));
        assert!(text.iter().any(|l| l.ends_with("+ y")));
        assert!(text.iter().any(|l| l.ends_with("line two")));
    }

    #[test]
    fn failed_tool_shows_error_line_when_collapsed() {
        let mut t = tool("shell", json!({"command": "cargo test"}));
        t.status = ToolStatus::Failed;
        t.error = Some("exit status 101".into());
        let text: Vec<String> = render_tool(&t, 60).iter().map(line_text).collect();
        assert_eq!(text.len(), 2);
        assert!(text[1].contains("exit status 101"));
    }

    #[test]
    fn consecutive_tools_have_no_blank_row_between() {
        let mut tr = Transcript::default();
        tr.push(Entry::User("hi".into()));
        tr.push(Entry::Tool(tool("read_file", json!({"path": "a"}))));
        tr.push(Entry::Tool(tool("read_file", json!({"path": "b"}))));
        let r = tr.render(40);
        let text: Vec<String> = r.lines.iter().map(line_text).collect();
        assert_eq!(text.len(), 5);
        assert_eq!(text[2], "");
        assert_eq!(r.owner, vec![0, 0, 1, 1, 2]);
    }

    #[test]
    fn image_thumbnail_rows_are_placeholder_cells() {
        let mut tr = Transcript::default();
        tr.push(Entry::User("look".into()));
        tr.push(Entry::Images(vec![ImageRef {
            key: 9,
            label: "a.png".into(),
            dims: (40, 20),
            bytes: 2048,
            thumb: None,
        }]));
        let text: Vec<String> = tr.render(40).lines.iter().map(line_text).collect();
        assert_eq!(text, vec!["● you", "  look", "  ▣ a.png · 40×20 · 2 KB"]);
        tr.set_thumb(
            9,
            Thumb {
                id: 5,
                cols: 3,
                rows: 2,
            },
        );
        let r = tr.render(40);
        assert_eq!(r.lines.len(), 5);
        assert_eq!(width(&line_text(&r.lines[2])), 5);
        assert_eq!(r.lines[2].spans[1].content, placeholder(0, 0));
        assert_eq!(r.lines[2].spans[1].style.fg, Some(id_color(5)));
    }

    #[test]
    fn last_answer_joins_parts_after_last_message() {
        let mut tr = Transcript::default();
        tr.push(Entry::User("a".into()));
        tr.push(Entry::Assistant {
            text: "old".into(),
            label: None,
        });
        tr.push(Entry::User("b".into()));
        tr.push(Entry::Assistant {
            text: "one".into(),
            label: None,
        });
        tr.push(Entry::Tool(tool("x", json!({}))));
        tr.push(Entry::Assistant {
            text: "two".into(),
            label: None,
        });
        assert_eq!(tr.last_answer().as_deref(), Some("one\n\ntwo"));
    }
}
