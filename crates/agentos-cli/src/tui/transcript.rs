//! The conversation as entries (your messages, answers, tool calls,
//! notices) and their rendering to rows. Rendered rows are cached per entry
//! and width, so a long session costs nothing to redraw; only a running
//! tool (its timer) is rendered fresh each frame.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use agentos::config::ToolCallView;
use agentos_core::tool::ABOUT;
use agentos_tools::task_list::{self, TASK_LIST};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::code::{self, Language};
use super::diff::Change;
use super::fleet::Mail;
use super::images::{Thumb, human_size};
use super::markdown::{self, on_surface, picture_rows};
use super::pictures::{Kind, Pictures, Shown};
use super::wrap::{truncate, width, wrap};
use super::{links, memory, theme};
use crate::acp::plan::{FINISH, HAND_IN, PLAN};
use crate::chat_text::whole_lines;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ToolStatus {
    Requested,
    Approval,
    Running,
    Done,
    Failed,
    Denied,
}

/// How much of a tool call shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fold {
    /// Its row and the first lines of what it did.
    #[default]
    Preview,
    Full,
    /// Only its row.
    Closed,
}

impl Fold {
    pub fn words(self) -> &'static str {
        match self {
            Self::Full => "everything shows",
            Self::Closed => "one row each",
            Self::Preview => "the first lines show",
        }
    }
}

impl From<ToolCallView> for Fold {
    fn from(view: ToolCallView) -> Self {
        match view {
            ToolCallView::Collapsed => Self::Closed,
            ToolCallView::Preview => Self::Preview,
            ToolCallView::Expanded => Self::Full,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Tool {
    pub id: String,
    pub name: String,
    /// What another agent calls this call, when it has no tool names.
    pub title: Option<String>,
    pub input: Value,
    /// What the call changes in a file.
    pub change: Option<Change>,
    pub status: ToolStatus,
    /// When the model asked for it. Until it starts, its turn or a check of
    /// auto mode is waited for.
    pub asked: Instant,
    pub started: Option<Instant>,
    pub duration_ms: Option<u64>,
    pub error: Option<String>,
    pub output: Option<String>,
    /// It worked, and what it found needs a look.
    pub problem: bool,
    /// The end of what a running command printed so far.
    pub live: Vec<u8>,
    /// A task list that a newer one replaces: only the newest is open.
    pub replaced: bool,
    pub fold: Fold,
}

impl Tool {
    pub fn new(id: String, name: String, input: Value, status: ToolStatus) -> Self {
        Self {
            id,
            change: Change::of_call(&name, &input),
            name,
            title: None,
            input,
            status,
            asked: Instant::now(),
            started: None,
            duration_ms: None,
            error: None,
            output: None,
            problem: false,
            live: Vec::new(),
            replaced: false,
            fold: Fold::default(),
        }
    }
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
    /// Answer text. An empty one opens the answer before its first call.
    Assistant {
        text: String,
    },
    Tool(Box<Tool>),
    /// What the model thinks. `took` is set once it goes on with something
    /// else; then only a click shows the text.
    Thinking {
        text: String,
        since: Instant,
        took: Option<Duration>,
        open: bool,
    },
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
    /// A message of another agent, or of the person to one.
    Mail(Mail),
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

/// The rows of an entry, with the width and the revisions they are for.
type Cached = ((usize, u64, (u64, u64)), Vec<Line<'static>>);

struct Item {
    entry: Entry,
    rev: u64,
    cache: RefCell<Option<Cached>>,
    /// The group that begins here is opened.
    opened: bool,
}

#[derive(Default)]
pub struct Transcript {
    items: Vec<Item>,
    rev: u64,
    /// Who answers, when it is not agentos itself.
    pub agent: Option<String>,
    /// How much of a tool call shows until a click on it says otherwise.
    pub fold: Fold,
    /// Diagrams and drawings in the answers.
    pub pictures: Pictures,
    /// When something last came in.
    changed: Option<Instant>,
}

/// The owner of a row between the entries.
pub const NOBODY: usize = usize::MAX;

/// Set in the owner of the row that stands for a group of steps; the rest is
/// the first entry of the group.
const GROUP: usize = 1 << (usize::BITS - 1);

/// All rows of the transcript for one width, and which entry owns each row.
pub struct Rendered {
    pub lines: Vec<Line<'static>>,
    pub owner: Vec<usize>,
}

impl Rendered {
    /// The first row of `owner`. A step that has folded away since is at the
    /// row of its group, the last one before the entries after it.
    pub fn row_of(&self, owner: usize) -> Option<usize> {
        let first = self.owner.iter().position(|o| *o == owner);
        first.or_else(|| {
            let is_before = |o: &usize| *o != NOBODY && *o & !GROUP <= owner & !GROUP;
            self.owner.iter().rposition(is_before)
        })
    }
}

impl Transcript {
    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn push(&mut self, mut entry: Entry) {
        if let Entry::Tool(tool) = &mut entry {
            tool.fold = self.fold;
        }
        let is_list = |e: &Entry| matches!(e, Entry::Tool(t) if t.name == TASK_LIST);
        if is_list(&entry) {
            if let Some(before) = self.items.iter().rposition(|i| is_list(&i.entry)) {
                self.update(before, |e| {
                    if let Entry::Tool(t) = e {
                        t.replaced = true;
                    }
                });
            }
        }
        self.end_thinking();
        // The model has thought since the last thing that happened: some
        // send all of it at once, when it is over.
        if let (Entry::Thinking { since, .. }, Some(changed)) = (&mut entry, self.changed) {
            *since = changed;
        }
        self.changed = Some(Instant::now());
        self.rev += 1;
        self.items.push(Item {
            entry,
            rev: self.rev,
            cache: RefCell::new(None),
            opened: false,
        });
    }

    /// The model goes on with something else, or was stopped.
    pub fn end_thinking(&mut self) {
        if matches!(self.last(), Some(Entry::Thinking { took: None, .. })) {
            self.update_last(|e| {
                if let Entry::Thinking { since, took, .. } = e {
                    *took = Some(since.elapsed());
                }
            });
        }
    }

    pub fn last(&self) -> Option<&Entry> {
        self.items.last().map(|i| &i.entry)
    }

    pub fn is_message(&self, index: usize) -> bool {
        let entry = self.items.get(index).map(|i| &i.entry);
        matches!(entry, Some(Entry::User(_)))
    }

    pub fn entry(&self, index: usize) -> Option<&Entry> {
        self.items.get(index).map(|i| &i.entry)
    }

    /// Changes an entry in place and invalidates its rendering.
    pub fn update<R>(&mut self, index: usize, f: impl FnOnce(&mut Entry) -> R) -> Option<R> {
        self.changed = Some(Instant::now());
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

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &Entry> {
        self.items.iter().map(|i| &i.entry)
    }

    /// Shows more of every tool call, now and later: all of it, then only
    /// the rows, then the first lines again.
    pub fn fold_next(&mut self) -> Fold {
        self.fold_all(match self.fold {
            Fold::Preview => Fold::Full,
            Fold::Full => Fold::Closed,
            Fold::Closed => Fold::Preview,
        });
        self.fold
    }

    /// Shows this much of every tool call, now and later.
    pub fn fold_all(&mut self, fold: Fold) {
        self.fold = fold;
        for i in 0..self.items.len() {
            self.items[i].opened = false;
            if matches!(self.items[i].entry, Entry::Tool(_) | Entry::Thinking { .. }) {
                self.update(i, |e| match e {
                    Entry::Tool(t) => t.fold = fold,
                    Entry::Thinking { open, .. } => *open = fold == Fold::Full,
                    _ => {}
                });
            }
        }
    }

    /// A click on row `row` of the tool call `index`, which has `rows` rows
    /// at `cols` columns. Its first row closes and opens it, the others
    /// show more or less of it. `false`: it is not a tool call.
    pub fn click(&mut self, index: usize, row: usize, rows: usize, cols: usize) -> bool {
        if index != NOBODY && index & GROUP != 0 {
            return self.click_group(index & !GROUP);
        }
        if let Some(Entry::Thinking { .. }) = self.entry(index) {
            self.update(index, |e| {
                if let Entry::Thinking { open, .. } = e {
                    *open = !*open;
                }
            });
            return true;
        }
        let Some(Entry::Tool(tool)) = self.entry(index) else {
            return false;
        };
        let fold = match tool.fold {
            Fold::Preview if row > 0 => Fold::Full,
            Fold::Full if row > 0 => Fold::Preview,
            _ if rows > 1 => Fold::Closed,
            _ => {
                // Some calls have nothing to say in short.
                let mut short = tool.clone();
                short.fold = Fold::Preview;
                match render_tool(&short, cols, &self.pictures).len() {
                    1 => Fold::Full,
                    _ => Fold::Preview,
                }
            }
        };
        self.update(index, |e| {
            if let Entry::Tool(t) = e {
                t.fold = fold;
            }
        });
        true
    }

    /// Opens the group that begins at `from`, or closes it with all in it.
    fn click_group(&mut self, from: usize) -> bool {
        let Some(group) = self.groups().into_iter().find(|g| g.from == from) else {
            return false;
        };
        self.items[from].opened = !group.open;
        if group.open {
            let fold = self.fold;
            for i in group.from..group.to {
                self.update(i, |e| match e {
                    Entry::Tool(t) => t.fold = fold,
                    Entry::Thinking { open, .. } => *open = false,
                    _ => {}
                });
            }
        }
        true
    }

    /// The steps that fold into one row each: all of them once the agent
    /// went on to something else, and all but the newest while it works. A
    /// step that failed, changed a file or needs a look keeps its row, and so
    /// does one that the person opened.
    fn groups(&self) -> Vec<Group> {
        let mut groups = Vec::new();
        if self.fold == Fold::Full {
            return groups;
        }
        let is_label = |e: &Entry| matches!(e, Entry::Assistant { text } if text.trim().is_empty());
        // Whether only what still goes on comes after an entry.
        let is_open = |e: &Entry| match e {
            Entry::Tool(t) => matches!(
                t.status,
                ToolStatus::Requested | ToolStatus::Approval | ToolStatus::Running
            ),
            Entry::Thinking { took, .. } => took.is_none(),
            e => is_label(e),
        };
        let after = self.items.iter().rposition(|i| !is_open(&i.entry));
        let mut at = 0;
        while at < self.items.len() {
            if !is_quiet(&self.items[at].entry) {
                at += 1;
                continue;
            }
            let from = at;
            while at < self.items.len()
                && (is_quiet(&self.items[at].entry) || is_label(&self.items[at].entry))
            {
                at += 1;
            }
            let steps: Vec<usize> = (from..at)
                .filter(|i| matches!(self.items[*i].entry, Entry::Tool(_)))
                .collect();
            let works = after.is_none_or(|after| after < at);
            let folds = match steps.len() {
                0 => continue,
                n if works => n.saturating_sub(NEWEST_STEPS),
                1 => 0,
                n => n,
            };
            let hidden: Vec<usize> = (from..at)
                .filter(|i| match &self.items[*i].entry {
                    Entry::Tool(t) => t.fold == self.fold && steps[..folds].contains(i),
                    Entry::Thinking { open, .. } => !open,
                    _ => false,
                })
                .collect();
            let open = self.items[from].opened;
            if open || !hidden.is_empty() {
                groups.push(Group {
                    from,
                    to: at,
                    hidden,
                    open,
                });
            }
        }
        groups
    }

    /// The row that stands for the steps of a group.
    fn render_group(&self, group: &Group, cols: usize) -> Line<'static> {
        let all: Vec<usize> = match group.open {
            true => (group.from..group.to).collect(),
            false => group.hidden.clone(),
        };
        let (mut steps, mut words, mut spans) = (0, Vec::new(), Vec::new());
        for entry in all.into_iter().map(|i| &self.items[i].entry) {
            match entry {
                Entry::Tool(tool) => {
                    steps += 1;
                    let says = in_short(tool);
                    if !words.contains(&says) {
                        words.push(says);
                    }
                    if let (Some(from), Some(ms)) = (tool.started, tool.duration_ms) {
                        spans.push((from, from + Duration::from_millis(ms)));
                    }
                }
                Entry::Thinking {
                    since,
                    took: Some(took),
                    ..
                } => spans.push((*since, *since + *took)),
                _ => {}
            }
        }
        let took = match spans.is_empty() {
            true => String::new(),
            false => format_ms(time_of(spans).as_millis() as u64),
        };
        let mark = if group.open { OPEN } else { CLOSED };
        if steps == 0 {
            let text = format!("∴ thought for {took}{mark}");
            return Line::from(Span::styled(text, theme::dim()));
        }
        let count = format!("{steps} step{}  ", if steps == 1 { "" } else { "s" });
        let taken = 2 + width(&count) + width(&took) + width(mark);
        let room = cols.saturating_sub(taken + 2);
        let words = truncate(&words.join(" · "), room);
        let pad = cols.saturating_sub(taken + width(&words));
        Line::from(vec![
            Span::styled("✓ ", Style::default().fg(theme::OK)),
            Span::styled(count, theme::bold()),
            Span::styled(words, theme::dim()),
            Span::raw(" ".repeat(pad)),
            Span::styled(took, theme::faint()),
            Span::styled(mark, theme::faint()),
        ])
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
        let mut groups = self.groups().into_iter().peekable();
        let mut group: Option<Group> = None;
        for (index, item) in self.items.iter().enumerate() {
            let begins = groups.next_if(|group| group.from == index);
            let is_first = begins.is_some();
            group = begins.or(group.filter(|group| index < group.to));
            let hides = |group: &Group| !group.open && group.hidden.contains(&index);
            let is_hidden = group.as_ref().is_some_and(hides);
            // The row of its group stands in its place.
            if is_hidden && !is_first {
                continue;
            }
            if let Some(p) = prev {
                let label_only = matches!(p, Entry::Assistant { text, .. } if text.is_empty());
                let tight = label_only
                    || matches!(
                        (p, &item.entry),
                        (Entry::Tool(_), Entry::Tool(_))
                            | (Entry::Tool(_), Entry::Thinking { .. })
                            | (Entry::Thinking { .. }, Entry::Tool(_))
                            | (Entry::User(_), Entry::Images(_))
                            | (
                                Entry::Tool(_) | Entry::Thinking { .. },
                                Entry::Footer { .. },
                            )
                            | (Entry::Notice { .. }, Entry::Footer { .. })
                    );
                if !tight {
                    lines.push(Line::default());
                    owner.push(NOBODY);
                }
            }
            prev = Some(&item.entry);
            if let Some(group) = group.as_ref().filter(|_| is_first) {
                lines.push(self.render_group(group, cols));
                owner.push(GROUP | index);
                if is_hidden {
                    continue;
                }
            }
            let live = matches!(
                &item.entry,
                Entry::Tool(t) if matches!(t.status, ToolStatus::Running | ToolStatus::Requested)
            );
            let rows = if live {
                self.render_entry(&item.entry, cols)
            } else {
                let mut cache = item.cache.borrow_mut();
                let pictures = match item.entry {
                    Entry::Assistant { .. } | Entry::Tool(_) => self.pictures.rev(),
                    _ => 0,
                };
                // Another theme has other tints.
                let now = (cols, item.rev, (pictures, theme::rev()));
                match cache.as_ref() {
                    Some((then, rows)) if *then == now => rows.clone(),
                    _ => {
                        let rows = self.render_entry(&item.entry, cols);
                        *cache = Some((now, rows.clone()));
                        rows
                    }
                }
            };
            owner.extend(std::iter::repeat_n(index, rows.len()));
            lines.extend(rows);
        }
        Rendered { lines, owner }
    }

    fn render_entry(&self, entry: &Entry, cols: usize) -> Vec<Line<'static>> {
        match entry {
            // Who answered stands in the summary under the run.
            Entry::Assistant { text, .. } if text.is_empty() => Vec::new(),
            Entry::Assistant { text, .. } => markdown::render(text, cols, INDENT, &self.pictures),
            Entry::Tool(tool) => render_tool(tool, cols, &self.pictures),
            Entry::Thinking {
                text, took, open, ..
            } => self.render_thinking(text, *took, *open, cols),
            entry => render_plain(entry, cols),
        }
    }

    /// One row, and under it the text: its end while the model thinks, all
    /// of it once it is opened.
    fn render_thinking(
        &self,
        text: &str,
        took: Option<Duration>,
        open: bool,
        cols: usize,
    ) -> Vec<Line<'static>> {
        let head = match took {
            None => "∴ thinking…".to_owned(),
            Some(took) => {
                let took = format_ms(took.as_millis() as u64);
                format!("∴ thought for {took}{}", if open { OPEN } else { CLOSED })
            }
        };
        let mut out = vec![Line::from(Span::styled(head, theme::dim()))];
        if took.is_none() || open {
            let room = cols.saturating_sub(2);
            let mut rows = markdown::render(text.trim(), room, INDENT, &self.pictures);
            if !open {
                rows.drain(..rows.len().saturating_sub(THINKING_ROWS));
            }
            for row in rows {
                let words = row.spans.into_iter().map(|mut span| {
                    span.style = links::keep(theme::dim(), span.style);
                    span
                });
                out.push(Line::from_iter([Span::raw("  ")].into_iter().chain(words)));
            }
        }
        out
    }
}

/// So much of the thinking shows while the model thinks.
const THINKING_ROWS: usize = 4;

/// Message bodies start in the same column as their label.
const INDENT: usize = 0;

/// An entry that needs nothing but itself.
fn render_plain(entry: &Entry, cols: usize) -> Vec<Line<'static>> {
    match entry {
        Entry::Assistant { .. } | Entry::Tool(_) | Entry::Thinking { .. } => Vec::new(),
        Entry::User(text) => {
            // The view puts them on a surface, with a row of it above and
            // below, like the input.
            let lines = text.trim_end().split('\n');
            let rows = lines.flat_map(|line| wrap(&[Span::raw(line.to_owned())], cols, &[], &[]));
            let edge = || std::iter::once(Line::default());
            edge().chain(rows).chain(edge()).collect()
        }
        Entry::Images(images) => render_images(images, cols),
        Entry::Mail(mail) => {
            let (before, after) = mail.head();
            let head = Line::from(vec![
                Span::styled("⇄ ", theme::key()),
                Span::styled(before, theme::dim()),
                Span::styled(mail.with.clone(), theme::bold()),
                Span::styled(after, theme::dim()),
            ]);
            let edge = [Span::raw("  ")];
            let lines = mail.text.lines();
            let rows = lines.flat_map(|line| {
                let text = [Span::raw(line.to_owned())];
                wrap(&text, cols, &edge, &edge)
            });
            std::iter::once(head).chain(rows).collect()
        }
        Entry::Notice { level, text } => {
            let (mark, style) = match level {
                Level::Info => ("· ", theme::dim()),
                Level::Warn => ("⚠ ", Style::default().fg(theme::WARN)),
                Level::Error => ("✕ ", Style::default().fg(theme::ERR)),
            };
            wrap(
                &[Span::styled(text.clone(), style)],
                cols,
                &[Span::styled(mark, style)],
                &[Span::raw("  ")],
            )
        }
        Entry::Footer { text, ok } => {
            let style = if *ok {
                theme::dim()
            } else {
                Style::default().fg(theme::WARN)
            };
            vec![Line::from(Span::styled(text.clone(), style))]
        }
    }
}

fn render_images(images: &[ImageRef], cols: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for img in images {
        if let Some(t) = img.thumb.filter(|t| INDENT + t.cols as usize <= cols) {
            for cells in picture_rows(t) {
                let indent = vec![Span::raw(" ".repeat(INDENT))];
                out.push(Line::from([indent, cells].concat()));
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
        FINISH => get("task").map(str::to_owned),
        HAND_IN => get("spec").map(str::to_owned),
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
            "question",
        ]
        .iter()
        .find_map(|k| get(k).map(str::to_owned))
    });
    // A script behind a gateway says more by the tools it names.
    let named = || {
        let names = input.get("code").and(input.get("tools"))?.as_array()?;
        let names: Option<Vec<_>> = names.iter().map(Value::as_str).collect();
        names.map(|names| names.join(", "))
    };
    let s = s.or_else(named).unwrap_or_else(|| match input {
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

/// The tool that runs a script which calls other tools.
pub const EXECUTE: &str = agentos_codemode::tools::EXECUTE_TOOL_NAME;

/// Rows of a change, a script and an output that show without a click.
const CHANGE_ROWS: usize = 16;
const SCRIPT_ROWS: usize = 10;
const OUTPUT_ROWS: usize = 5;
const RESULT_ROWS: usize = 8;
const FOUND_ROWS: usize = 6;
const COMMAND_ROWS: usize = 2;

/// So many of the newest steps keep a row of their own while the agent works.
const NEWEST_STEPS: usize = 3;

/// What the model says that a command or a script does, in one line.
fn about(tool: &Tool) -> Option<String> {
    if !matches!(tool.name.as_str(), "shell" | EXECUTE) {
        return None;
    }
    let words = tool.input[ABOUT].as_str()?.split_whitespace();
    let words = plain(&words.collect::<Vec<_>>().join(" "));
    (!words.is_empty()).then_some(words)
}

/// What a script does, when the model does not say it.
fn script_says(tool: &Tool) -> String {
    let calls = called(tool.input["code"].as_str().unwrap_or_default());
    match (tool.input["saved"].as_str(), calls.is_empty()) {
        (Some(name), _) => format!("runs the saved script {name}"),
        (None, true) => "runs a script".to_owned(),
        (None, false) => format!("calls {}", calls.join(", ")),
    }
}

/// A call among others in one row.
fn in_short(tool: &Tool) -> String {
    if let Some(about) = about(tool) {
        return about;
    }
    let says = match (tool.name.as_str(), &tool.title) {
        (EXECUTE, _) => script_says(tool),
        ("shell", _) => tool_summary(&tool.name, &tool.input),
        (name, Some(title)) => format!("{name} {title}"),
        (name, None) => format!("{name} {}", tool_summary(name, &tool.input)),
    };
    truncate(plain(&says).trim(), 40)
}

/// A step that went well and needs no look: it may fold away with others.
fn is_quiet(entry: &Entry) -> bool {
    match entry {
        Entry::Thinking { took, .. } => took.is_some(),
        Entry::Tool(t) => {
            t.status == ToolStatus::Done
                && t.change.is_none()
                && !t.problem
                && !script_failed(t)
                && ![TASK_LIST, PLAN, FINISH, HAND_IN].contains(&t.name.as_str())
        }
        _ => false,
    }
}

/// Steps in a row that fold into one row.
struct Group {
    /// The first entry, and the one after the last.
    from: usize,
    to: usize,
    /// Those without a row of their own.
    hidden: Vec<usize>,
    open: bool,
}

/// The time that passed in `spans`, counted once where they overlap.
fn time_of(mut spans: Vec<(Instant, Instant)>) -> Duration {
    spans.sort();
    let mut all = Duration::ZERO;
    let mut end = None;
    for (from, to) in spans {
        let from = end.map_or(from, |end: Instant| end.max(from));
        all += to.saturating_duration_since(from);
        end = Some(end.map_or(to, |end: Instant| end.max(to)));
    }
    all
}

/// The MCP tools a script calls, each once: `mcp.call("codeos.refs", …)`.
pub fn called(script: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for call in script.split("mcp.call(").skip(1) {
        let call = call.trim_start();
        let quote = call.chars().next().filter(|c| "\"'`".contains(*c));
        let name = quote.and_then(|quote| call[1..].split_once(quote));
        if let Some((name, _)) = name.filter(|(name, _)| !names.contains(name)) {
            names.push(name);
        }
    }
    names
}

/// Whether the result of a script says that it failed.
fn script_failed(tool: &Tool) -> bool {
    let output = tool.output.as_deref().filter(|_| tool.name == EXECUTE);
    let result = output.and_then(|text| serde_json::from_str::<Value>(text).ok());
    result.is_some_and(|result| result["ok"] == false)
}

/// JSON with a line per value, anything else as it is.
fn readable(output: &str) -> (String, Option<Language>) {
    let json = serde_json::from_str::<Value>(output).ok();
    let json = json.filter(|json| json.is_object() || json.is_array());
    match json.and_then(|json| serde_json::to_string_pretty(&json).ok()) {
        Some(pretty) => (pretty, Some(Language::Json)),
        None => (output.trim_end().to_owned(), None),
    }
}

/// `cells` in one row, cut at `cols`.
fn cut_row(cells: Vec<Span<'static>>, cols: usize) -> Line<'static> {
    let mut room = cols;
    let mut row = Vec::new();
    for cell in links::mark(&cells).unwrap_or(cells) {
        let text = truncate(&plain(&cell.content), room);
        room = room.saturating_sub(width(&text));
        row.push(Span::styled(text, cell.style));
        if room == 0 {
            break;
        }
    }
    Line::from(row)
}

/// What a command printed, without the words of the shell tool around it.
fn printed(result: &str) -> String {
    let parts = || {
        let (_, rest) = result.split_once("\nstdout:\n")?;
        rest.split_once("\nstderr:\n")
    };
    match parts() {
        Some((out, err)) => {
            let parts = [out.trim_end(), err.trim_end()];
            let parts = parts.into_iter().filter(|part| !part.is_empty());
            parts.collect::<Vec<_>>().join("\n")
        }
        None => result.trim_end().to_owned(),
    }
}

/// `text` in the colors of `language`, cut to `room` columns.
fn one_line(text: &str, language: Language, room: usize) -> Vec<Span<'static>> {
    let text = truncate(text, room);
    let lines = code::lines(Some(language), &text);
    lines.into_iter().next().unwrap_or_default()
}

/// The marks at the end of a row: it can be opened, it can be closed.
const CLOSED: &str = " ▸";
const OPEN: &str = " ▾";

fn render_tool(tool: &Tool, cols: usize, pictures: &Pictures) -> Vec<Line<'static>> {
    let mut rows = tool_rows(tool, cols, pictures);
    let open = rows.len() > 1;
    if let Some(mark) = rows[0].spans.last_mut().filter(|_| open) {
        mark.content = OPEN.into();
    }
    rows
}

fn tool_rows(tool: &Tool, cols: usize, pictures: &Pictures) -> Vec<Line<'static>> {
    let full = tool.fold == Fold::Full;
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
        // A script that ran to an error is not one that worked.
        ToolStatus::Done if script_failed(tool) => ("✗", Style::default().fg(theme::ERR)),
        ToolStatus::Done if tool.problem => ("!", Style::default().fg(theme::WARN)),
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
        ToolStatus::Requested => match tool.asked.elapsed() {
            short if short < Duration::from_secs(1) => String::new(),
            waits => format!("checking {}", format_ms(waits.as_millis() as u64)),
        },
        // Also a call that a new message came before, which nobody denied.
        ToolStatus::Denied => "not run".to_owned(),
        _ => tool.duration_ms.map(format_ms).unwrap_or_default(),
    };
    let tasks = (tool.name == TASK_LIST)
        .then(|| task_list::as_text(&tool.input))
        .flatten();
    // One mark per row: the status icon. Clicking the row opens it.
    let about = about(tool);
    let name = match about {
        Some(_) => String::new(),
        None => format!("{}  ", tool.name),
    };
    let head_w = INDENT + 2 + width(&name);
    let counts = tool.change.as_ref().map(Change::counts);
    let counts = counts.map(|(added, removed)| [format!("+{added}"), format!(" -{removed}  ")]);
    let right_w =
        width(&right) + width(CLOSED) + counts.iter().flatten().map(|c| width(c)).sum::<usize>();
    let room = cols.saturating_sub(head_w + right_w + 2);
    let summary = match &tasks {
        Some(tasks) => {
            let done = tasks.lines().filter(|t| t.starts_with("[x]")).count();
            format!("{done} of {} done", tasks.lines().count())
        }
        None => match (&tool.change, &tool.title) {
            (Some(change), _) => change.path.clone(),
            (None, Some(title)) if tool.name != "shell" => title.replace('\n', " "),
            _ => tool_summary(&tool.name, &tool.input),
        },
    };
    let summary = match (&about, tool.name.as_str()) {
        (Some(about), _) => vec![Span::raw(truncate(about, room))],
        (None, "shell") => one_line(&summary, Language::Shell, room),
        // The script itself stands below.
        (None, EXECUTE) => vec![Span::styled(
            truncate(&script_says(tool), room),
            theme::dim(),
        )],
        _ => vec![Span::styled(truncate(&summary, room), theme::dim())],
    };
    let summary_w: usize = summary.iter().map(|s| width(&s.content)).sum();
    let pad = cols.saturating_sub(head_w + summary_w + right_w);
    let mut head = vec![
        Span::raw(" ".repeat(INDENT)),
        Span::styled(format!("{icon} "), icon_style),
        Span::styled(name, theme::bold()),
    ];
    head.extend(summary);
    head.push(Span::raw(" ".repeat(pad)));
    if let Some([added, removed]) = counts {
        head.push(Span::styled(added, Style::default().fg(theme::ADD)));
        head.push(Span::styled(removed, Style::default().fg(theme::DEL)));
    }
    head.push(Span::styled(right, theme::faint()));
    head.push(Span::styled(CLOSED, theme::faint()));
    let mut out = vec![Line::from(head)];
    if tool.fold == Fold::Closed {
        return out;
    }
    if tool.name == PLAN {
        // A document to read, with its diagrams, not the result of a call.
        let live = String::from_utf8_lossy(&tool.live);
        let text = tool.output.as_deref().unwrap_or(&live);
        out.push(Line::default());
        out.extend(markdown::render(text, cols, INDENT, pictures));
        return out;
    }

    let gutter = vec![
        Span::raw(" ".repeat(INDENT + 2)),
        Span::styled("│ ", theme::faint()),
    ];
    // The plan is what the person wants to see, so it is open by itself.
    let open = tasks.iter().filter(|_| full || !tool.replaced);
    for task in open.flat_map(|tasks| tasks.lines()) {
        let (mark, title) = task.split_at(4.min(task.len()));
        let (mark, style) = match mark {
            "[x] " => ("✓ ", theme::dim()),
            "[>] " => ("▸ ", theme::bold()),
            _ => ("○ ", Style::default()),
        };
        out.extend(wrap(
            &[Span::styled(format!("{mark}{title}"), style)],
            cols,
            &gutter,
            &[gutter.clone(), vec![Span::raw("  ")]].concat(),
        ));
    }
    let more = |n: usize, what: &str| {
        let click = if full { "" } else { ", click to show" };
        let s = if n == 1 { "" } else { "s" };
        let text = format!("… {n} {what}line{s}{click}");
        Line::from([gutter.clone(), vec![Span::styled(text, theme::faint())]].concat())
    };
    // The row says it in words, so the command itself stands here.
    if let Some(command) = tool.input["command"]
        .as_str()
        .filter(|_| about.is_some() && tool.name == "shell" && !full)
    {
        let lines = code::lines(
            Some(Language::Shell),
            &format!("$ {}", command.trim_start()),
        );
        let rest = lines.len().saturating_sub(COMMAND_ROWS);
        for line in lines.into_iter().take(COMMAND_ROWS) {
            out.push(cut_row([gutter.clone(), line].concat(), cols));
        }
        if rest > 0 {
            out.push(more(rest, "more "));
        }
    }
    // While a card asks about a change, the card shows it.
    let open = matches!(
        tool.status,
        ToolStatus::Requested | ToolStatus::Running | ToolStatus::Done
    );
    // Of a drawing the picture says more than its source.
    let drawing = tool.change.as_ref().filter(|_| open).and_then(|change| {
        let room = cols.saturating_sub(INDENT + 4) as u16;
        match pictures.show(Kind::of_file(change)?, &change.new, room) {
            Shown::Thumb(thumb) => Some(thumb),
            _ => None,
        }
    });
    if let Some(thumb) = drawing {
        out.extend(picture_rows(thumb).map(|cells| Line::from([gutter.clone(), cells].concat())));
    }
    let has_diff = full || (open && drawing.is_none());
    if let Some(change) = tool.change.as_ref().filter(|_| has_diff) {
        let most = if full { 400 } else { CHANGE_ROWS };
        let (rows, rest) = change.render(cols.saturating_sub(INDENT + 4), most);
        out.extend(
            rows.into_iter()
                .map(|row| Line::from([gutter.clone(), row.spans].concat())),
        );
        if rest > 0 {
            out.push(more(rest, "more "));
        }
    }
    let script = match tool.name.as_str() {
        EXECUTE => tool.input.get("code").and_then(Value::as_str),
        _ => None,
    };
    if let Some(script) = script {
        let lines = code::lines(Some(Language::JavaScript), script.trim_end());
        let most = if full { 400 } else { SCRIPT_ROWS };
        let rest = lines.len().saturating_sub(most);
        for line in lines.into_iter().take(most) {
            let rows = wrap(&line, cols, &gutter, &gutter);
            out.extend(rows.into_iter().map(|row| on_surface(row, cols)));
        }
        if rest > 0 {
            out.push(more(rest, "more "));
        }
    }
    // What the script made of all it called.
    let made = tool.output.as_deref().filter(|_| script.is_some() && !full);
    if let Some(made) = made.filter(|made| !made.trim().is_empty()) {
        let (text, language) = readable(made);
        let lines = code::lines(language, &text);
        let rest = lines.len().saturating_sub(RESULT_ROWS);
        for line in lines.into_iter().take(RESULT_ROWS) {
            let cells: Vec<Span> = [gutter.clone(), line].concat();
            out.push(cut_row(cells, cols));
        }
        if rest > 0 {
            out.push(more(rest, "more "));
        }
    }
    let found = tool.output.as_deref().filter(|_| tool.problem && !full);
    if let Some(found) = found {
        let lines: Vec<&str> = found.trim_end().lines().collect();
        for line in lines.iter().take(FOUND_ROWS) {
            let cells = [gutter.clone(), vec![Span::raw((*line).to_owned())]].concat();
            out.push(cut_row(cells, cols));
        }
        if lines.len() > FOUND_ROWS {
            out.push(more(lines.len() - FOUND_ROWS, "more "));
        }
    }
    // The end of what a command printed says how it went.
    let ended = match (tool.name.as_str(), tool.status, full) {
        ("shell", ToolStatus::Done, false) => tool.output.as_deref(),
        ("shell", ToolStatus::Failed, false) => tool.error.as_deref(),
        _ => None,
    };
    if let Some(result) = ended {
        let text = printed(result);
        let mut lines: Vec<&str> = text.lines().collect();
        // The first line of an error stands below by itself.
        if tool.status == ToolStatus::Failed && text == result.trim_end() {
            lines.clear();
        }
        let rest = lines.len().saturating_sub(OUTPUT_ROWS);
        if rest > 0 {
            out.push(more(rest, "earlier "));
        }
        for line in &lines[rest..] {
            let room = cols.saturating_sub(INDENT + 4);
            let line = links::row(&plain(line), theme::dim(), room);
            out.push(Line::from([gutter.clone(), line].concat()));
        }
    }
    if tool.status == ToolStatus::Running {
        let rows = if full { 40 } else { 4 };
        let printed = whole_lines(&tool.live).unwrap_or_default();
        let lines: Vec<&str> = printed.trim_end().lines().collect();
        for line in &lines[lines.len().saturating_sub(rows)..] {
            let room = cols.saturating_sub(INDENT + 4);
            let line = links::row(&plain(line), theme::dim(), room);
            out.push(Line::from([gutter.clone(), line].concat()));
        }
    }
    if let Some(err) = &tool.error {
        if !full {
            let first = err.lines().next().unwrap_or("");
            let style = Style::default().fg(theme::ERR);
            let msg = links::row(first, style, cols.saturating_sub(INDENT + 4));
            out.push(Line::from([gutter.clone(), msg].concat()));
        }
    }
    if !full {
        return out;
    }
    // Text in the colors of its language, else in `style`.
    let block = |text: &str,
                 language: Option<Language>,
                 style: Style,
                 max: usize,
                 out: &mut Vec<Line<'static>>| {
        let text: Vec<String> = text.trim_end().lines().map(plain).collect();
        let lines = code::lines(language, &text.join("\n"));
        let rest = lines.len().saturating_sub(max);
        for mut line in lines.into_iter().take(max) {
            for span in &mut line {
                span.style = style.patch(span.style);
            }
            out.extend(wrap(&line, cols, &gutter, &gutter));
        }
        if rest > 0 {
            out.push(more(rest, "more "));
        }
    };
    let get = |k: &str| tool.input.get(k).and_then(Value::as_str);
    let plain_style = Style::default();
    match tool.name.as_str() {
        "shell" => block(
            &format!("$ {}", get("command").unwrap_or("")),
            Some(Language::Shell),
            plain_style,
            40,
            &mut out,
        ),
        _ if tasks.is_some() || tool.change.is_some() || script.is_some() => {}
        _ => {
            let pretty = serde_json::to_string_pretty(&tool.input).unwrap_or_default();
            if pretty != "{}" {
                block(&pretty, Some(Language::Json), plain_style, 30, &mut out);
            }
        }
    }
    if let Some(err) = &tool.error {
        block(err, None, Style::default().fg(theme::ERR), 40, &mut out);
    }
    // Memories read better as a list than as JSON.
    let memories = memory::recalled_by(tool);
    for memory in memories.iter().flatten() {
        let when = format!("  {}", memory.when());
        let text = [
            Span::raw(memory.statement.clone()),
            Span::styled(when, theme::dim()),
        ];
        let mark = [gutter.clone(), vec![Span::styled("• ", theme::dim())]].concat();
        let rest = [gutter.clone(), vec![Span::raw("  ")]].concat();
        out.extend(wrap(&text, cols, &mark, &rest));
    }
    match &tool.output {
        _ if memories.is_some() => {}
        Some(output) if !output.trim().is_empty() && Some(output) != tool.error.as_ref() => {
            out.push(Line::from(
                gutter
                    .iter()
                    .cloned()
                    .chain([Span::styled("output", theme::faint())])
                    .collect::<Vec<_>>(),
            ));
            let (output, language) = match tool.name.as_str() {
                "shell" => (printed(output), None),
                "read_file" | "read" => {
                    let path = get("path").or(get("filePath")).unwrap_or_default();
                    (output.clone(), Language::of_path(path))
                }
                _ => readable(output),
            };
            block(&output, language, plain_style, 200, &mut out);
        }
        _ => {}
    }
    out
}

/// A line of output as a terminal would leave it: without color codes, tabs
/// as spaces, and of a progress bar only its last state.
fn plain(line: &str) -> String {
    let line = line.trim_end_matches('\r');
    let line = line.rsplit('\r').next().unwrap_or(line);
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                // `ESC [ ... letter`; of any other sequence one character.
                if chars.next() == Some('[') {
                    chars.by_ref().find(|c| ('@'..='~').contains(c));
                }
            }
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::graphics::{id_color, placeholder};
    use crate::tui::wrap::line_text;
    use serde_json::json;

    fn render_tool(tool: &Tool, cols: usize) -> Vec<Line<'static>> {
        super::render_tool(tool, cols, &Pictures::default())
    }

    #[test]
    fn a_written_drawing_shows_as_a_picture() {
        let input = json!({"path": "a.svg", "content": "<svg/>\n"});
        let t = tool("write_file", input);
        assert!(line_text(&render_tool(&t, 60)[1]).contains("+ <svg/>"));
        let mut pictures = Pictures::default();
        pictures.on = true;
        super::render_tool(&t, 60, &pictures);
        let thumb = Thumb {
            id: 5,
            cols: 3,
            rows: 2,
        };
        pictures.drawn(pictures.take_wanted()[0].key, Ok(thumb));
        let rows = super::render_tool(&t, 60, &pictures);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].spans[2].content, placeholder(0, 0));
    }

    fn tool(name: &str, input: Value) -> Tool {
        Tool {
            duration_ms: Some(12),
            output: Some("line one\nline two".into()),
            ..Tool::new("t1".into(), name.into(), input, ToolStatus::Done)
        }
    }

    #[test]
    fn a_running_command_shows_the_end_of_what_it_printed() {
        let mut t = tool("shell", json!({"command": "make"}));
        t.status = ToolStatus::Running;
        t.output = None;
        t.live = b"1\n2\n3\n4\n\x1b[32mok\x1b[0m\t5\r\n10%\r90%\nhalf a li".to_vec();
        let text: Vec<String> = render_tool(&t, 60).iter().map(line_text).collect();
        assert_eq!(text[1..], ["  │ 3", "  │ 4", "  │ ok    5", "  │ 90%"]);
        t.status = ToolStatus::Done;
        assert_eq!(render_tool(&t, 60).len(), 1);
    }

    #[test]
    fn a_task_list_is_shown_as_a_list() {
        let tasks = json!({"tasks": [
            {"title": "read", "status": "done"},
            {"title": "write", "status": "in_progress"},
            {"title": "check", "status": "pending"},
        ]});
        let t = tool(TASK_LIST, tasks);
        let text: Vec<String> = render_tool(&t, 60).iter().map(line_text).collect();
        assert!(text[0].contains("1 of 3 done"), "{}", text[0]);
        assert_eq!(text[1..], ["  │ ✓ read", "  │ ▸ write", "  │ ○ check"]);
        let mut transcript = Transcript::default();
        transcript.push(Entry::Tool(t.clone().into()));
        transcript.push(Entry::Tool(t.into()));
        // One row for the replaced list, four for the newest.
        assert_eq!(transcript.render(60).lines.len(), 5);
    }

    #[test]
    fn tool_row_shows_summary_and_duration_on_one_row() {
        let t = tool("read_file", json!({"path": "src/main.rs"}));
        let rows = render_tool(&t, 50);
        assert_eq!(rows.len(), 1);
        let text = line_text(&rows[0]);
        assert!(text.contains("read_file  src/main.rs"), "{text}");
        assert!(text.ends_with("12ms ▸"), "{text}");
        assert_eq!(width(&text), 50);
        let script = json!({ "code": "1", "tools": ["notion__find", "notion__add"] });
        assert_eq!(tool_summary("x", &script), "notion__find, notion__add");
    }

    #[test]
    fn expanded_edit_shows_diff_and_output() {
        let mut t = tool(
            "edit_file",
            json!({"path": "a.rs", "old_string": "x", "new_string": "y"}),
        );
        let rows = |t: &Tool| -> Vec<String> {
            let rows = render_tool(t, 60);
            rows.iter()
                .map(|l| line_text(l).trim_end().to_owned())
                .collect()
        };
        let text = rows(&t);
        assert!(text[0].contains("a.rs") && text[0].ends_with("+1 -1  12ms ▾"));
        assert_eq!(text[1..], ["  │ - x", "  │ + y"]);
        t.fold = Fold::Closed;
        let text = rows(&t);
        assert!(text.len() == 1 && text[0].ends_with("12ms ▸"));
        t.fold = Fold::Full;
        let text = rows(&t);
        assert_eq!(text[1..3], ["  │ - x", "  │ + y"]);
        assert!(text.iter().any(|l| l.ends_with("line two")));
        // The card shows a change that waits for an answer.
        t.fold = Fold::Preview;
        t.status = ToolStatus::Approval;
        assert_eq!(rows(&t).len(), 1);
    }

    #[test]
    fn a_finished_command_shows_the_end_of_its_output() {
        let mut t = tool("shell", json!({"command": "make"}));
        let out: String = (1..=8).map(|n| format!("{n}\n")).collect();
        t.output = Some(format!("exit_code: 0\nstdout:\n{out}\nstderr:\n"));
        let text: Vec<String> = render_tool(&t, 60).iter().map(line_text).collect();
        assert_eq!(text[1], "  │ … 3 earlier lines, click to show");
        assert_eq!(text[2..], ["  │ 4", "  │ 5", "  │ 6", "  │ 7", "  │ 8"]);
    }

    #[test]
    fn a_script_shows_without_a_click() {
        let script = "const a = mcp.call(\"codeos.refs\", {});\nreturn mcp.call('codeos.refs', a);";
        let mut t = tool(EXECUTE, json!({ "code": script }));
        t.output = Some(r#"{"uses":[1,2]}"#.into());
        let rows = render_tool(&t, 60);
        let rows: Vec<String> = rows.iter().map(line_text).collect();
        assert!(rows[0].contains("calls codeos.refs "), "{}", rows[0]);
        assert!(rows[1].starts_with("  │ const a = mcp.call"));
        // The result has a row per value.
        assert_eq!(rows[4].trim_end(), "  │   \"uses\": [");
        assert!(rows[0].starts_with("✓"));
        t.output = Some(r#"{"ok":false,"message":"file is required"}"#.into());
        assert!(line_text(&render_tool(&t, 60)[0]).starts_with("✗"));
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
        tr.push(Entry::Tool(tool("read_file", json!({"path": "a"})).into()));
        tr.push(Entry::Tool(tool("read_file", json!({"path": "b"})).into()));
        let r = tr.render(40);
        let text: Vec<String> = r.lines.iter().map(line_text).collect();
        assert_eq!(text[..4], ["", "hi", "", ""]);
        assert_eq!(r.owner, vec![0, 0, 0, NOBODY, 1, 2]);
    }

    fn thought(ms: u64) -> Entry {
        Entry::Thinking {
            text: "why".into(),
            since: Instant::now(),
            took: Some(Duration::from_millis(ms)),
            open: false,
        }
    }

    fn rows(tr: &Transcript) -> Vec<String> {
        let rows = tr.render(70).lines;
        rows.iter()
            .map(|l| line_text(l).trim_end().to_owned())
            .collect()
    }

    fn says(about: &str) -> Entry {
        let input = json!({ "command": "cd x; ls", "about": about });
        Entry::Tool(tool("shell", input).into())
    }

    #[test]
    fn a_command_shows_what_it_is_for() {
        let mut t = tool(
            "shell",
            json!({"command": "a\nb\nc", "about": "Run\nthe \u{1b}[31mtests"}),
        );
        let text: Vec<String> = render_tool(&t, 60).iter().map(line_text).collect();
        assert!(text[0].starts_with("✓ Run the tests "), "{}", text[0]);
        assert_eq!(
            text[1..4],
            ["  │ $ a", "  │ b", "  │ … 1 more line, click to show"]
        );
        t.fold = Fold::Closed;
        assert_eq!(render_tool(&t, 60).len(), 1);
        // The field of another tool is its own.
        let other = tool("notes.add", json!({"about": "x"}));
        assert!(line_text(&render_tool(&other, 60)[0]).contains("notes.add"));
    }

    // spec: agentos-code.R-028
    #[test]
    fn finished_steps_fold_into_one_row() {
        let mut tr = Transcript {
            fold: Fold::Closed,
            ..Transcript::default()
        };
        for name in ["one", "two", "three", "four", "five"] {
            tr.push(says(name));
            tr.push(thought(1000));
        }
        // While it works the newest keep their rows.
        let text = rows(&tr);
        assert_eq!(text.len(), 4, "{text:?}");
        assert!(text[0].starts_with("✓ 2 steps  one · two"), "{}", text[0]);
        assert!(text[1].starts_with("✓ three") && text[3].starts_with("✓ five"));
        tr.push(Entry::Assistant {
            text: "Found it.".into(),
        });
        let text = rows(&tr);
        assert_eq!(text.len(), 3, "{text:?}");
        assert!(text[0].starts_with("✓ 5 steps  one · two · three · four · five"));
        assert!(text[0].ends_with("▸"));
        assert_eq!(text[1..], ["", "Found it."]);
        // A click opens it with the thoughts, another closes it and all in it.
        let owner = tr.render(70).owner[0];
        assert!(tr.click(owner, 0, 1, 70));
        assert_eq!(rows(&tr).len(), 13);
        assert!(tr.click(3, 0, 1, 70));
        assert_eq!(rows(&tr).len(), 14);
        assert!(tr.click(owner, 0, 1, 70));
        assert_eq!(rows(&tr).len(), 3);
        tr.fold_all(Fold::Full);
        assert!(rows(&tr).iter().filter(|l| l.contains("cd x; ls")).count() == 5);
    }

    #[test]
    fn what_needs_a_look_keeps_its_row() {
        let mut tr = Transcript {
            fold: Fold::Closed,
            ..Transcript::default()
        };
        let edit = json!({"path": "a.rs", "old_string": "x", "new_string": "y"});
        let mut failed = tool("shell", json!({"command": "make", "about": "Build it"}));
        failed.status = ToolStatus::Failed;
        for entry in [
            says("one"),
            says("two"),
            Entry::Tool(failed.into()),
            says("three"),
            thought(5),
            Entry::Tool(tool("edit_file", edit).into()),
            Entry::Assistant {
                text: "Done.".into(),
            },
        ] {
            tr.push(entry);
        }
        let text = rows(&tr);
        assert_eq!(text.len(), 7, "{text:?}");
        assert!(text[0].starts_with("✓ 2 steps  one · two"));
        assert!(text[1].starts_with("✗ Build it"));
        // One step alone stays as it is, below what was thought.
        assert!(text[2].starts_with("∴ thought for"), "{}", text[2]);
        assert!(text[3].starts_with("✓ three"));
        assert!(text[4].starts_with("✓ edit_file"));
    }

    #[test]
    fn time_that_overlaps_counts_once() {
        let at = |ms| Duration::from_millis(ms);
        let now = Instant::now();
        let spans = vec![
            (now + at(50), now + at(120)),
            (now, now + at(100)),
            (now + at(500), now + at(530)),
        ];
        assert_eq!(time_of(spans), at(150));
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
        assert_eq!(text, vec!["", "look", "", "▣ a.png · 40×20 · 2 KB"]);
        tr.set_thumb(
            9,
            Thumb {
                id: 5,
                cols: 3,
                rows: 2,
            },
        );
        let r = tr.render(40);
        assert_eq!(r.lines.len(), 6);
        assert_eq!(width(&line_text(&r.lines[3])), 3);
        assert_eq!(r.lines[3].spans[1].content, placeholder(0, 0));
        assert_eq!(r.lines[3].spans[1].style.fg, Some(id_color(5)));
    }

    #[test]
    fn last_answer_joins_parts_after_last_message() {
        let mut tr = Transcript::default();
        tr.push(Entry::User("a".into()));
        tr.push(Entry::Assistant { text: "old".into() });
        tr.push(Entry::User("b".into()));
        tr.push(Entry::Assistant { text: "one".into() });
        tr.push(Entry::Tool(tool("x", json!({})).into()));
        tr.push(Entry::Assistant { text: "two".into() });
        assert_eq!(tr.last_answer().as_deref(), Some("one\n\ntwo"));
    }
}
