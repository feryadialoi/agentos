//! TUI state and input handling. Nothing here does I/O: input and runtime
//! events change the state and return [`Effect`]s that the event loop in
//! `mod.rs` carries out. That keeps every key and click testable.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use agentos::session::SessionSummary;
use agentos_core::events::AgentEvent;
use agentos_core::message::{ContentBlock, Message, Role};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use serde_json::Value;

use std::collections::HashMap;
use std::sync::Arc;

use super::composer::Composer;
use super::images::{Attachment, Thumb};
use super::transcript::{Entry, ImageRef, Level, Rendered, Tool, ToolStatus, Transcript};
use crate::chat_text::{keep_end, whole_lines};

/// Something the event loop must do.
#[derive(Debug, PartialEq)]
pub enum Effect {
    Send(String, Vec<Attachment>),
    /// Make and upload a thumbnail for the image with this key.
    Thumbnail(u64, Arc<Vec<u8>>),
    /// Attach the image on the clipboard.
    PasteImage,
    Cancel,
    Answer(u64, Answer),
    NewSession,
    OpenSession(agentos::SessionId),
    LoadSessions,
    LoadModels,
    SetModel(String),
    SetAutoApprove(bool),
    Copy(String),
    /// Take back the file changes of the last run.
    Undo,
    /// Show the MCP servers.
    Servers,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Allow,
    Always,
    Deny,
}

/// A message typed while an answer runs, sent when it ends.
#[derive(Debug, PartialEq)]
pub struct Queued {
    pub text: String,
    pub attachments: Vec<Attachment>,
}

pub struct PendingApproval {
    pub id: u64,
    pub tool: String,
    pub input: Value,
    pub risk: String,
    /// What to know before answering, such as why the call is risky.
    pub warnings: Vec<String>,
    /// What "always" covers, such as "`cargo test`" or "file edits". `None`
    /// for a call that only a person can allow, each time.
    pub always: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// The agent is being built (MCP servers connecting).
    Starting,
    Ready,
    Running {
        since: Instant,
    },
    /// No usable agent; the text says why and what to do.
    Unavailable(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerKind {
    Sessions,
    Models,
}

pub struct PickItem {
    pub label: String,
    pub detail: String,
    pub value: String,
}

pub struct Picker {
    pub kind: PickerKind,
    pub query: String,
    pub items: Vec<PickItem>,
    pub selected: usize,
    pub loading: bool,
}

impl Picker {
    pub fn visible(&self) -> Vec<usize> {
        let q = self.query.to_lowercase();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, it)| {
                q.is_empty()
                    || q.split_whitespace().all(|w| {
                        it.label.to_lowercase().contains(w) || it.detail.to_lowercase().contains(w)
                    })
            })
            .map(|(i, _)| i)
            .collect()
    }
}

pub enum Overlay {
    Picker(Picker),
    /// The keys and commands, from this row on.
    Help(usize),
}

/// A text selection in transcript rows and columns (start may be after
/// end while dragging upward).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (usize, usize),
    pub head: (usize, usize),
    pub dragging: bool,
}

impl Selection {
    pub fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

pub struct Command {
    pub name: &'static str,
    pub help: &'static str,
}

pub const COMMANDS: &[Command] = &[
    Command {
        name: "/new",
        help: "start a new session",
    },
    Command {
        name: "/sessions",
        help: "open an earlier session",
    },
    Command {
        name: "/model",
        help: "switch the model",
    },
    Command {
        name: "/auto",
        help: "turn auto-approve of tool calls on or off",
    },
    Command {
        name: "/tools",
        help: "show or hide tool call details",
    },
    Command {
        name: "/undo",
        help: "take back the last file changes",
    },
    Command {
        name: "/mcp",
        help: "show the MCP servers and their state",
    },
    Command {
        name: "/copy",
        help: "copy the last answer",
    },
    Command {
        name: "/help",
        help: "keys and commands",
    },
    Command {
        name: "/quit",
        help: "exit agentos",
    },
];

/// Screen regions from the last frame, for mouse hit tests.
#[derive(Default, Clone)]
pub struct Regions {
    pub transcript: Rect,
    pub composer: Rect,
    /// The input's text area and its first visible row.
    pub composer_text: Rect,
    pub composer_first: usize,
    pub jump: Option<Rect>,
    /// Text outside the conversation and the input that can be selected.
    pub texts: Vec<Rect>,
    /// (rect, answer) for the approval card's buttons.
    pub buttons: Vec<(Rect, Answer)>,
    pub picker_list: Rect,
    pub picker_first: usize,
}

pub struct App {
    pub transcript: Transcript,
    pub composer: Composer,
    pub phase: Phase,
    pub model: String,
    pub workspace: String,
    pub branch: Option<String>,
    pub session: Option<SessionSummary>,
    pub sessions: Vec<SessionSummary>,
    /// Why sessions are not saved, when they are only in memory.
    pub sessions_off: Option<String>,
    pub approvals: VecDeque<PendingApproval>,
    pub queue: Vec<Queued>,
    /// Images to send with the next message.
    pub attachments: Vec<Attachment>,
    /// Thumbnails uploaded so far, by image key.
    thumbs: HashMap<u64, Thumb>,
    next_key: u64,
    pub overlay: Option<Overlay>,
    /// Rows scrolled up from the bottom; 0 follows new output.
    pub scroll: usize,
    /// Rows the transcript had at the last frame (to hold the view still
    /// while scrolled up and output keeps coming).
    pub last_total: usize,
    /// Keep this first visible row at the next frame (after a click
    /// expands or collapses a tool, so the clicked row does not move).
    pub hold_top: Option<usize>,
    /// A drag that started in the input box.
    composer_drag: bool,
    /// The last click in the conversation: when, where, how many in a row.
    last_click: Option<(Instant, (usize, usize), u8)>,
    pub selection: Option<Selection>,
    /// A selection in one of `regions.texts`, in rows and columns of it.
    pub screen_selection: Option<(Rect, Selection)>,
    /// The text of the last finished selection.
    pub selected: String,
    pub toast: Option<(String, Instant)>,
    pub auto_approve: bool,
    pub context_tokens: u64,
    pub session_tokens: u64,
    pub slash_selected: usize,
    pub quit_armed: Option<Instant>,
    pub regions: Regions,
    /// Width of the composer text area at the last frame.
    pub composer_cols: usize,
    run_tools: u32,
    run_ended: bool,
}

impl App {
    pub fn new(
        workspace: String,
        branch: Option<String>,
        model: String,
        sessions_off: Option<String>,
    ) -> Self {
        App {
            transcript: Transcript::default(),
            composer: Composer::default(),
            phase: Phase::Starting,
            model,
            workspace,
            branch,
            session: None,
            sessions: Vec::new(),
            sessions_off,
            approvals: VecDeque::new(),
            queue: Vec::new(),
            attachments: Vec::new(),
            thumbs: HashMap::new(),
            next_key: 0,
            overlay: None,
            scroll: 0,
            last_total: 0,
            hold_top: None,
            composer_drag: false,
            last_click: None,
            selection: None,
            screen_selection: None,
            selected: String::new(),
            toast: None,
            auto_approve: false,
            context_tokens: 0,
            session_tokens: 0,
            slash_selected: 0,
            quit_armed: None,
            regions: Regions::default(),
            composer_cols: 60,
            run_tools: 0,
            run_ended: true,
        }
    }

    pub fn running(&self) -> bool {
        matches!(self.phase, Phase::Running { .. })
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), Instant::now()));
    }

    /// Shows `text` (Markdown) as said by agentos itself, not by the model.
    pub fn say(&mut self, text: String) {
        self.scroll = 0;
        self.transcript.push(Entry::Assistant {
            text,
            label: Some(String::new()),
        });
    }

    fn notice(&mut self, level: Level, text: impl Into<String>) {
        self.transcript.push(Entry::Notice {
            level,
            text: text.into(),
        });
    }

    /// Whether something on screen animates, so the loop knows to tick.
    pub fn animating(&self) -> bool {
        self.running()
            || matches!(self.phase, Phase::Starting)
            || self.toast.is_some()
            || self.quit_armed.is_some()
    }

    /// Drops expired toasts and the quit prompt. Returns true if anything
    /// changed.
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, at)| now.duration_since(*at) > Duration::from_millis(2500))
        {
            self.toast = None;
            changed = true;
        }
        if self
            .quit_armed
            .is_some_and(|at| now.duration_since(at) > Duration::from_secs(2))
        {
            self.quit_armed = None;
            changed = true;
        }
        changed
    }

    // ----- slash command popup -----

    /// Commands matching what is typed, when the input is a lone `/word`.
    pub fn slash_matches(&self) -> Vec<&'static Command> {
        let t = self.composer.text();
        if !t.starts_with('/') || t.contains(char::is_whitespace) {
            return Vec::new();
        }
        COMMANDS.iter().filter(|c| c.name.starts_with(t)).collect()
    }

    // ----- sending -----

    fn submit(&mut self) -> Vec<Effect> {
        let text = self.composer.text().trim().to_owned();
        if text.is_empty() {
            if !self.attachments.is_empty() {
                self.toast("write a message to send with the image");
            }
            return Vec::new();
        }
        if text.starts_with('/') && !text.contains(char::is_whitespace) {
            let matches = self.slash_matches();
            let name = match matches.get(self.slash_selected.min(matches.len().saturating_sub(1))) {
                Some(c) => c.name,
                None => {
                    self.toast(format!("unknown command {text}; type / to see the list"));
                    return Vec::new();
                }
            };
            self.composer.submit();
            self.slash_selected = 0;
            return self.command(name);
        }
        match &self.phase {
            Phase::Starting => {
                self.toast("still starting; your message is queued");
                self.composer.submit();
                let attachments = std::mem::take(&mut self.attachments);
                self.queue.push(Queued { text, attachments });
                Vec::new()
            }
            Phase::Unavailable(why) => {
                let why = why.clone();
                self.toast(why);
                Vec::new()
            }
            Phase::Running { .. } => {
                self.composer.submit();
                let attachments = std::mem::take(&mut self.attachments);
                self.queue.push(Queued { text, attachments });
                Vec::new()
            }
            Phase::Ready => {
                self.composer.submit();
                let attachments = std::mem::take(&mut self.attachments);
                self.start_run(Queued { text, attachments })
            }
        }
    }

    fn start_run(&mut self, q: Queued) -> Vec<Effect> {
        let Queued { text, attachments } = q;
        self.transcript.push(Entry::User(text.clone()));
        if !attachments.is_empty() {
            let refs = attachments
                .iter()
                .map(|a| ImageRef {
                    key: a.key,
                    label: a.label.clone(),
                    dims: a.dims,
                    bytes: a.data.len(),
                    thumb: self.thumbs.get(&a.key).copied(),
                })
                .collect();
            self.transcript.push(Entry::Images(refs));
        }
        // The answer opens with the model label, before any tool call.
        self.transcript.push(Entry::Assistant {
            text: String::new(),
            label: Some(short_model(&self.model)),
        });
        self.phase = Phase::Running {
            since: Instant::now(),
        };
        self.run_tools = 0;
        self.run_ended = false;
        self.scroll = 0;
        self.selection = None;
        vec![Effect::Send(text, attachments)]
    }

    fn new_key(&mut self) -> u64 {
        self.next_key += 1;
        self.next_key
    }

    /// Adds an image to the next message.
    pub fn attach(
        &mut self,
        label: String,
        media_type: String,
        data: Vec<u8>,
        dims: (u32, u32),
    ) -> Vec<Effect> {
        let key = self.new_key();
        let data = Arc::new(data);
        self.attachments.push(Attachment {
            key,
            label,
            media_type,
            data: data.clone(),
            dims,
        });
        vec![Effect::Thumbnail(key, data)]
    }

    pub fn set_thumb(&mut self, key: u64, thumb: Thumb) {
        self.thumbs.insert(key, thumb);
        self.transcript.set_thumb(key, thumb);
    }

    /// Runs a slash command by name.
    pub fn command(&mut self, name: &str) -> Vec<Effect> {
        match name {
            "/new" => self.new_session(),
            "/sessions" => self.open_picker(PickerKind::Sessions),
            "/model" => self.open_picker(PickerKind::Models),
            "/auto" => self.toggle_auto(),
            "/tools" => {
                let expand = !self.transcript.any_expanded();
                self.transcript.expand_all(expand);
                Vec::new()
            }
            "/copy" => match self.transcript.last_answer() {
                Some(text) => vec![Effect::Copy(text)],
                None => {
                    self.toast("no answer to copy yet");
                    Vec::new()
                }
            },
            "/help" => {
                self.overlay = Some(Overlay::Help(0));
                Vec::new()
            }
            "/undo" | "/mcp" if self.running() => {
                self.toast("stop the running answer first (Esc)");
                Vec::new()
            }
            "/undo" => vec![Effect::Undo],
            "/mcp" => vec![Effect::Servers],
            "/quit" => vec![Effect::Quit],
            _ => Vec::new(),
        }
    }

    fn new_session(&mut self) -> Vec<Effect> {
        if self.running() {
            self.toast("stop the running answer first (Esc)");
            return Vec::new();
        }
        self.transcript.clear();
        self.session = None;
        self.context_tokens = 0;
        self.session_tokens = 0;
        self.scroll = 0;
        self.selection = None;
        vec![Effect::NewSession]
    }

    fn toggle_auto(&mut self) -> Vec<Effect> {
        self.auto_approve = !self.auto_approve;
        self.toast(if self.auto_approve {
            "auto-approve on: only risky calls ask"
        } else {
            "auto-approve off: tool calls ask first"
        });
        let mut effects = vec![Effect::SetAutoApprove(self.auto_approve)];
        if self.auto_approve {
            // Waiting cards are answered too, but for the risky ones.
            self.approvals.retain(|a| {
                if a.always.is_some() {
                    effects.push(Effect::Answer(a.id, Answer::Allow));
                }
                a.always.is_none()
            });
        }
        effects
    }

    fn open_picker(&mut self, kind: PickerKind) -> Vec<Effect> {
        if kind == PickerKind::Models && self.running() {
            self.toast("stop the running answer before switching models");
            return Vec::new();
        }
        let mut picker = Picker {
            kind,
            query: String::new(),
            items: Vec::new(),
            selected: 0,
            loading: true,
        };
        let effect = match kind {
            PickerKind::Sessions => {
                picker.items = self.session_items();
                picker.loading = self.sessions.is_empty();
                Effect::LoadSessions
            }
            PickerKind::Models => Effect::LoadModels,
        };
        self.overlay = Some(Overlay::Picker(picker));
        vec![effect]
    }

    fn session_items(&self) -> Vec<PickItem> {
        let now = now_ms();
        self.sessions
            .iter()
            .map(|s| PickItem {
                label: if s.title.trim().is_empty() {
                    "(untitled)".into()
                } else {
                    s.title.clone()
                },
                detail: format!(
                    "{} · {} messages",
                    ago(now, s.updated_at_ms),
                    s.message_count
                ),
                value: s.id.to_string(),
            })
            .collect()
    }

    pub fn set_sessions(&mut self, sessions: Vec<SessionSummary>) {
        self.sessions = sessions;
        self.sessions
            .sort_by_key(|s| std::cmp::Reverse(s.updated_at_ms));
        let items = self.session_items();
        if let Some(Overlay::Picker(p)) = &mut self.overlay {
            if p.kind == PickerKind::Sessions {
                p.items = items;
                p.loading = false;
                p.selected = p.selected.min(p.items.len().saturating_sub(1));
            }
        }
    }

    pub fn set_models(&mut self, models: Vec<String>) {
        if let Some(Overlay::Picker(p)) = &mut self.overlay {
            if p.kind == PickerKind::Models {
                p.items = models
                    .into_iter()
                    .map(|m| PickItem {
                        detail: if m == self.model {
                            "current".into()
                        } else {
                            String::new()
                        },
                        label: m.clone(),
                        value: m,
                    })
                    .collect();
                p.selected = p
                    .items
                    .iter()
                    .position(|i| i.value == self.model)
                    .unwrap_or(0);
                p.loading = false;
            }
        }
    }

    fn pick(&mut self) -> Vec<Effect> {
        let Some(Overlay::Picker(p)) = &self.overlay else {
            return Vec::new();
        };
        let visible = p.visible();
        let chosen = visible.get(p.selected).map(|&i| p.items[i].value.clone());
        let kind = p.kind;
        let typed = p.query.trim().to_owned();
        self.overlay = None;
        match kind {
            PickerKind::Sessions => match chosen
                .and_then(|v| uuid::Uuid::parse_str(&v).ok())
                .map(agentos::SessionId::from_uuid)
            {
                Some(id) => {
                    if self.session.as_ref().is_some_and(|s| s.id == id) {
                        return Vec::new();
                    }
                    if self.running() {
                        self.toast("stop the running answer first (Esc)");
                        return Vec::new();
                    }
                    vec![Effect::OpenSession(id)]
                }
                None => Vec::new(),
            },
            PickerKind::Models => {
                // A typed `provider/model` not in the list is used as is.
                let model = chosen.or_else(|| (typed.contains('/')).then_some(typed));
                match model {
                    Some(m) if m != self.model => {
                        self.model = m.clone();
                        self.phase = Phase::Starting;
                        vec![Effect::SetModel(m)]
                    }
                    _ => Vec::new(),
                }
            }
        }
    }

    // ----- runtime events -----

    pub fn agent_ready(&mut self, result: Result<String, String>) -> Vec<Effect> {
        match result {
            Ok(model) => {
                self.model = model;
                self.phase = Phase::Ready;
                if !self.queue.is_empty() {
                    let next = self.queue.remove(0);
                    return self.start_run(next);
                }
            }
            Err(why) => self.phase = Phase::Unavailable(why),
        }
        Vec::new()
    }

    pub fn session_created(&mut self, summary: SessionSummary) {
        self.session = Some(summary.clone());
        if !self.sessions.iter().any(|s| s.id == summary.id) {
            self.sessions.insert(0, summary);
        }
    }

    pub fn on_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::ModelResponseChunk { text } => {
                let appended = self.transcript.update_last(|e| match e {
                    Entry::Assistant { text: t, .. } => {
                        t.push_str(&text);
                        true
                    }
                    _ => false,
                });
                if appended != Some(true) {
                    let text = text.trim_start_matches('\n').to_owned();
                    self.transcript.push(Entry::Assistant { text, label: None });
                }
            }
            AgentEvent::ToolCallRequested { call } => {
                self.run_tools += 1;
                self.transcript.push(Entry::Tool(Tool::new(
                    call.id,
                    call.tool,
                    call.input,
                    ToolStatus::Requested,
                )));
            }
            AgentEvent::ToolApprovalRequested { call } => {
                self.transcript
                    .update_tool(&call.id, |t| t.status = ToolStatus::Approval);
            }
            AgentEvent::ToolCallResolved { call_id, approved } if !approved => {
                self.transcript
                    .update_tool(&call_id, |t| t.status = ToolStatus::Denied);
            }
            AgentEvent::ToolExecutionStarted { call_id, .. } => {
                self.transcript.update_tool(&call_id, |t| {
                    t.status = ToolStatus::Running;
                    t.started = Some(Instant::now());
                });
            }
            AgentEvent::ToolExecutionCompleted {
                call_id,
                duration_ms,
                ..
            } => {
                self.transcript.update_tool(&call_id, |t| {
                    t.status = ToolStatus::Done;
                    t.duration_ms = Some(duration_ms);
                });
            }
            AgentEvent::ToolExecutionFailed { call_id, error } => {
                self.transcript.update_tool(&call_id, |t| {
                    t.status = ToolStatus::Failed;
                    t.duration_ms = t.started.map(|s| s.elapsed().as_millis() as u64);
                    t.error = Some(error);
                });
            }
            AgentEvent::TurnCompleted { usage, .. } => {
                self.context_tokens = usage.input_tokens + usage.output_tokens;
                self.session_tokens += usage.total();
            }
            AgentEvent::ModelFallback {
                from,
                to,
                error_class,
            } => {
                self.notice(
                    Level::Warn,
                    format!("{from} failed ({error_class}); answering with {to}"),
                );
            }
            AgentEvent::ContextCompacted {
                dropped,
                estimate_before,
                estimate_after,
            } => {
                self.notice(
                    Level::Info,
                    format!(
                        "context compacted: {dropped} old messages summarized ({} → {} tokens)",
                        tokens(estimate_before),
                        tokens(estimate_after)
                    ),
                );
            }
            AgentEvent::RunCompleted { usage, turns, .. } => {
                let secs = self.run_secs();
                let tools = match self.run_tools {
                    0 => String::new(),
                    1 => " · 1 tool".into(),
                    n => format!(" · {n} tools"),
                };
                let text = format!(
                    "✓ done in {secs}{tools} · {turns} turn{} · {} tokens",
                    if turns == 1 { "" } else { "s" },
                    tokens(usage.total())
                );
                self.transcript.push(Entry::Footer { text, ok: true });
                self.run_ended = true;
            }
            AgentEvent::RunFailed { error, .. } => {
                self.notice(Level::Error, humanize_error(&error));
                self.run_ended = true;
            }
            AgentEvent::RunCancelled { .. } => {
                let secs = self.run_secs();
                self.transcript.push(Entry::Footer {
                    text: format!("■ stopped after {secs}"),
                    ok: false,
                });
                self.run_ended = true;
            }
            _ => {}
        }
    }

    fn run_secs(&self) -> String {
        match self.phase {
            Phase::Running { since } => {
                let s = since.elapsed().as_secs_f64();
                if s < 60.0 {
                    format!("{s:.1}s")
                } else {
                    format!("{}m{:02}s", s as u64 / 60, s as u64 % 60)
                }
            }
            _ => String::new(),
        }
    }

    /// The run task finished. `error` is set when it failed without a
    /// failure event (it could not start).
    pub fn run_ended(&mut self, error: Option<String>) -> Vec<Effect> {
        if let Some(e) = error {
            if !self.run_ended {
                self.notice(Level::Error, humanize_error(&e));
            }
        }
        self.run_ended = true;
        self.phase = Phase::Ready;
        // Tools still marked running or waiting never finished.
        let open: Vec<String> = self
            .transcript
            .entries()
            .filter_map(|e| match e {
                Entry::Tool(t)
                    if matches!(
                        t.status,
                        ToolStatus::Running | ToolStatus::Requested | ToolStatus::Approval
                    ) =>
                {
                    Some(t.id.clone())
                }
                _ => None,
            })
            .collect();
        for id in open {
            self.transcript.update_tool(&id, |t| {
                t.status = ToolStatus::Failed;
                t.error
                    .get_or_insert_with(|| "stopped before it finished".into());
            });
        }
        // Of a stopped command, what it had printed is all there is.
        let stopped: Vec<String> = self
            .transcript
            .entries()
            .filter_map(|e| match e {
                Entry::Tool(t) if t.output.is_none() && !t.live.is_empty() => Some(t.id.clone()),
                _ => None,
            })
            .collect();
        for id in stopped {
            self.transcript
                .update_tool(&id, |t| t.output = whole_lines(&t.live));
        }
        self.approvals.clear();
        if !self.queue.is_empty() {
            let next = self.queue.remove(0);
            return self.start_run(next);
        }
        Vec::new()
    }

    /// A running command printed this.
    pub fn tool_printed(&mut self, id: &str, bytes: &[u8]) {
        self.transcript
            .update_tool(id, |t| keep_end(&mut t.live, bytes));
    }

    /// The result of a call, as soon as it has one.
    pub fn tool_result(&mut self, id: &str, content: String) {
        self.transcript
            .update_tool(id, |t| t.output = Some(content));
    }

    /// Fills tool outputs from the stored conversation after a run.
    pub fn tool_outputs(&mut self, messages: &[Message]) {
        for m in messages {
            for b in &m.content {
                if let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } = b
                {
                    let content = content.clone();
                    let is_error = *is_error;
                    self.transcript.update_tool(tool_use_id, |t| {
                        if t.output.is_none() {
                            t.output = Some(content);
                            if is_error && t.status == ToolStatus::Done {
                                t.status = ToolStatus::Failed;
                            }
                        }
                    });
                }
            }
        }
    }

    /// Shows a stored session. Returns thumbnail work for its images.
    pub fn load_session(&mut self, summary: SessionSummary, messages: Vec<Message>) -> Vec<Effect> {
        let mut effects = Vec::new();
        self.transcript.clear();
        self.session = Some(summary);
        self.scroll = 0;
        self.selection = None;
        self.context_tokens = 0;
        self.session_tokens = 0;
        let mut last_user = true;
        for m in &messages {
            for b in &m.content {
                match (m.role, b) {
                    (Role::User, ContentBlock::Text { text }) => {
                        self.transcript.push(Entry::User(text.clone()));
                        last_user = true;
                    }
                    (Role::User, ContentBlock::Image { media_type, data }) => {
                        let key = self.new_key();
                        let dims = image::load_from_memory(data)
                            .map(|i| (i.width(), i.height()))
                            .unwrap_or((0, 0));
                        let r = ImageRef {
                            key,
                            // Sessions keep no file name, so say what it is.
                            label: format!(
                                "{} image",
                                media_type.trim_start_matches("image/").to_uppercase()
                            ),
                            dims,
                            bytes: data.len(),
                            thumb: None,
                        };
                        let appended = self.transcript.update_last(|e| match e {
                            Entry::Images(v) => {
                                v.push(r.clone());
                                true
                            }
                            _ => false,
                        });
                        if appended != Some(true) {
                            self.transcript.push(Entry::Images(vec![r]));
                        }
                        effects.push(Effect::Thumbnail(key, Arc::new(data.clone())));
                    }
                    (Role::Assistant, ContentBlock::Text { text }) if !text.trim().is_empty() => {
                        let label = last_user.then(String::new);
                        self.transcript.push(Entry::Assistant {
                            text: text.clone(),
                            label,
                        });
                        last_user = false;
                    }
                    (Role::Assistant, ContentBlock::ToolUse { id, name, input }) => {
                        if last_user {
                            self.transcript.push(Entry::Assistant {
                                text: String::new(),
                                label: Some(String::new()),
                            });
                        }
                        self.transcript.push(Entry::Tool(Tool::new(
                            id.clone(),
                            name.clone(),
                            input.clone(),
                            ToolStatus::Done,
                        )));
                        last_user = false;
                    }
                    _ => {}
                }
            }
        }
        self.tool_outputs(&messages);
        if self.transcript.is_empty() {
            self.notice(Level::Info, "this session has no messages yet");
        }
        effects
    }

    pub fn approval_requested(&mut self, approval: PendingApproval) -> Vec<Effect> {
        if self.auto_approve && approval.always.is_some() {
            return vec![Effect::Answer(approval.id, Answer::Allow)];
        }
        self.approvals.push_back(approval);
        self.scroll = 0;
        Vec::new()
    }

    fn answer(&mut self, answer: Answer) -> Vec<Effect> {
        if answer == Answer::Always && self.approvals.front().is_some_and(|a| a.always.is_none()) {
            self.toast("this call can only be allowed once: y allow · n deny");
            return Vec::new();
        }
        match self.approvals.pop_front() {
            Some(a) => {
                if let (Answer::Always, Some(covers)) = (answer, &a.always) {
                    self.toast(format!("always allowed until you quit: {covers}"));
                }
                vec![Effect::Answer(a.id, answer)]
            }
            None => Vec::new(),
        }
    }

    // ----- keys -----

    pub fn on_paste(&mut self, text: &str) {
        if self.overlay.is_none() && self.approvals.is_empty() {
            self.composer.insert(text);
        } else if let Some(Overlay::Picker(p)) = &mut self.overlay {
            p.query.push_str(text.lines().next().unwrap_or(""));
            p.selected = 0;
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        // Any key ends a finished selection's highlight.
        let on_screen = self.screen_selection.map(|(_, s)| s);
        let marked = self.selection.or(on_screen).is_some_and(|s| !s.dragging);
        if marked {
            self.selection = None;
            self.screen_selection = None;
        }
        // It is copied already, but the hand does this anyway: it must not
        // stop a run, deny a call or type a letter.
        let cmd = key.modifiers.contains(KeyModifiers::SUPER);
        if marked && (ctrl || cmd) && key.code == KeyCode::Char('c') {
            return vec![Effect::Copy(self.selected.clone())];
        }
        if cmd {
            // Shortcuts of the terminal and the system are not text.
            return match (key.code, self.composer.selected_text()) {
                (KeyCode::Char('c'), Some(text)) => vec![Effect::Copy(text)],
                _ => Vec::new(),
            };
        }
        if ctrl && key.code != KeyCode::Char('c') {
            self.quit_armed = None;
        }

        // Ctrl+C: copy the selected input, else clear the input, else stop
        // the run, else quit on the second press.
        if ctrl && key.code == KeyCode::Char('c') {
            if self.overlay.is_some() {
                self.overlay = None;
                return Vec::new();
            }
            if !self.approvals.is_empty() {
                return self.answer(Answer::Deny);
            }
            if let Some(text) = self.composer.selected_text() {
                return vec![Effect::Copy(text)];
            }
            if !self.composer.is_empty() {
                self.composer.clear();
                return Vec::new();
            }
            if self.running() {
                return self.cancel();
            }
            if self.quit_armed.is_some() {
                return vec![Effect::Quit];
            }
            self.quit_armed = Some(Instant::now());
            return Vec::new();
        }

        if let Some(overlay) = &mut self.overlay {
            return match overlay {
                Overlay::Help(row) => {
                    match key.code {
                        KeyCode::Up => *row = row.saturating_sub(1),
                        KeyCode::Down => *row += 1,
                        KeyCode::PageUp => *row = row.saturating_sub(10),
                        KeyCode::PageDown => *row += 10,
                        _ => self.overlay = None,
                    }
                    Vec::new()
                }
                Overlay::Picker(p) => {
                    let n = p.visible().len();
                    match key.code {
                        KeyCode::Esc => self.overlay = None,
                        KeyCode::Enter => return self.pick(),
                        KeyCode::Up => p.selected = p.selected.saturating_sub(1),
                        KeyCode::Down => p.selected = (p.selected + 1).min(n.saturating_sub(1)),
                        KeyCode::PageUp => p.selected = p.selected.saturating_sub(10),
                        KeyCode::PageDown => {
                            p.selected = (p.selected + 10).min(n.saturating_sub(1))
                        }
                        KeyCode::Backspace => {
                            p.query.pop();
                            p.selected = 0;
                        }
                        KeyCode::Char('u') if ctrl => {
                            p.query.clear();
                            p.selected = 0;
                        }
                        KeyCode::Char(c) if !ctrl => {
                            p.query.push(c);
                            p.selected = 0;
                        }
                        _ => {}
                    }
                    Vec::new()
                }
            };
        }

        if !self.approvals.is_empty() {
            return match key.code {
                KeyCode::Char('y') | KeyCode::Enter => self.answer(Answer::Allow),
                KeyCode::Char('a') => self.answer(Answer::Always),
                KeyCode::Char('n') | KeyCode::Esc => self.answer(Answer::Deny),
                KeyCode::BackTab => self.toggle_auto(),
                _ => {
                    self.toast("answer the tool call first: y allow · a always · n deny");
                    Vec::new()
                }
            };
        }

        let slash = self.slash_matches();
        let cols = self.composer_cols;
        match key.code {
            KeyCode::Enter if shift || alt => self.composer.insert("\n"),
            KeyCode::Char('j') if ctrl => self.composer.insert("\n"),
            KeyCode::Enter => {
                // A trailing backslash continues the message on a new line.
                if self.composer.text().ends_with('\\') {
                    self.composer.backspace();
                    self.composer.insert("\n");
                    return Vec::new();
                }
                return self.submit();
            }
            KeyCode::Tab if !slash.is_empty() => {
                let name = slash[self.slash_selected.min(slash.len() - 1)].name;
                self.composer.set(name);
                self.slash_selected = 0;
            }
            KeyCode::Up if !slash.is_empty() => {
                self.slash_selected = self.slash_selected.saturating_sub(1);
            }
            KeyCode::Down if !slash.is_empty() => {
                self.slash_selected = (self.slash_selected + 1).min(slash.len() - 1);
            }
            KeyCode::Esc => {
                if !slash.is_empty() {
                    self.composer.clear();
                } else if self.running() {
                    return self.cancel();
                } else if self.scroll > 0 {
                    self.scroll = 0;
                }
            }
            KeyCode::BackTab => return self.toggle_auto(),
            KeyCode::Char('d') if ctrl => {
                if self.composer.is_empty() {
                    return vec![Effect::Quit];
                }
                self.composer.delete();
            }
            KeyCode::Char('o') if ctrl => return self.command("/tools"),
            KeyCode::Char('n') if ctrl => return self.new_session(),
            KeyCode::Char('p') if ctrl => return self.open_picker(PickerKind::Sessions),
            KeyCode::Char('a') if ctrl => self.composer.home(false),
            KeyCode::Char('e') if ctrl => self.composer.end(false),
            KeyCode::Char('Z') if ctrl => {
                self.composer.redo();
            }
            KeyCode::Char('z') if ctrl && shift => {
                self.composer.redo();
            }
            KeyCode::Char('z') if ctrl && !self.composer.undo() => {
                self.toast("nothing to undo");
            }
            KeyCode::Char('y') if ctrl => {
                self.composer.redo();
            }
            KeyCode::Char('x') if ctrl => {
                if let Some(text) = self.composer.cut() {
                    return vec![Effect::Copy(text)];
                }
            }
            KeyCode::Char('u') if ctrl => self.composer.kill_to_start(),
            KeyCode::Char('k') if ctrl => self.composer.kill_to_end(),
            KeyCode::Char('w') if ctrl => self.composer.delete_word_back(),
            KeyCode::Backspace if alt || ctrl => self.composer.delete_word_back(),
            KeyCode::Backspace if self.composer.is_empty() && !self.attachments.is_empty() => {
                let a = self.attachments.pop().expect("checked");
                self.toast(format!("removed {}", a.label));
            }
            KeyCode::Backspace => self.composer.backspace(),
            KeyCode::Char('v') if ctrl => return vec![Effect::PasteImage],
            KeyCode::Delete => self.composer.delete(),
            KeyCode::Left if alt || ctrl => self.composer.word_left(shift),
            KeyCode::Right if alt || ctrl => self.composer.word_right(shift),
            KeyCode::Char('b') if alt => self.composer.word_left(false),
            KeyCode::Char('f') if alt => self.composer.word_right(false),
            KeyCode::Left => self.composer.left(shift),
            KeyCode::Right => self.composer.right(shift),
            KeyCode::Home if ctrl => self.scroll = usize::MAX / 2,
            KeyCode::End if ctrl => self.scroll = 0,
            KeyCode::Home => self.composer.home(shift),
            KeyCode::End => self.composer.end(shift),
            KeyCode::Up if !self.composer.vertical(cols, false, shift) && !shift => {
                self.composer.history(true);
            }
            KeyCode::Down if !self.composer.vertical(cols, true, shift) && !shift => {
                self.composer.history(false);
            }
            KeyCode::PageUp => self.scroll_by(self.page() as isize),
            KeyCode::PageDown => self.scroll_by(-(self.page() as isize)),
            KeyCode::Char(c) if !ctrl => {
                let mut buf = [0u8; 4];
                self.composer.insert(c.encode_utf8(&mut buf));
                self.slash_selected = 0;
            }
            _ => {}
        }
        Vec::new()
    }

    fn cancel(&mut self) -> Vec<Effect> {
        // Queued messages go back into the input instead of being sent.
        if !self.queue.is_empty() {
            let mut text = self
                .queue
                .iter()
                .map(|q| q.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            for q in self.queue.iter_mut() {
                self.attachments.append(&mut q.attachments);
            }
            if !self.composer.is_empty() {
                text = format!("{}\n\n{text}", self.composer.text());
            }
            self.composer.set(&text);
            self.queue.clear();
        }
        vec![Effect::Cancel]
    }

    fn page(&self) -> usize {
        (self.regions.transcript.height as usize / 2).max(1)
    }

    pub fn scroll_by(&mut self, rows: isize) {
        self.scroll = if rows >= 0 {
            self.scroll.saturating_add(rows as usize)
        } else {
            self.scroll.saturating_sub(rows.unsigned_abs())
        };
    }

    // ----- mouse -----

    /// Transcript position (row index, column) under a screen cell, given
    /// the first visible row.
    fn transcript_pos(
        &self,
        col: u16,
        row: u16,
        top: usize,
        clamp: bool,
    ) -> Option<(usize, usize)> {
        let r = self.regions.transcript;
        let inside = col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height;
        if !inside && !clamp {
            return None;
        }
        let y = row.clamp(r.y, r.y + r.height.saturating_sub(1));
        let x = col.clamp(r.x, r.x + r.width);
        Some((top + (y - r.y) as usize, (x - r.x) as usize))
    }

    /// Handles a mouse event. `top` is the transcript's first visible row
    /// at the last frame, `owner` maps transcript rows to entries.
    /// Returns effects and whether the selection finished (text to copy is
    /// built by the caller, which has the rendered rows).
    pub fn on_mouse(
        &mut self,
        m: MouseEvent,
        top: usize,
        rendered: &Rendered,
    ) -> (Vec<Effect>, bool) {
        let hit = |r: Rect| {
            m.column >= r.x && m.column < r.x + r.width && m.row >= r.y && m.row < r.y + r.height
        };
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = m.kind == MouseEventKind::ScrollUp;
                if let Some(Overlay::Picker(p)) = &mut self.overlay {
                    let n = p.visible().len();
                    p.selected = if up {
                        p.selected.saturating_sub(1)
                    } else {
                        (p.selected + 1).min(n.saturating_sub(1))
                    };
                } else if let Some(Overlay::Help(row)) = &mut self.overlay {
                    *row = if up { row.saturating_sub(1) } else { *row + 1 };
                } else {
                    self.scroll_by(if up { 3 } else { -3 });
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.selection = None;
                self.screen_selection = None;
                if let Some(Overlay::Picker(p)) = &mut self.overlay {
                    let l = self.regions.picker_list;
                    if hit(l) {
                        let idx = self.regions.picker_first + (m.row - l.y) as usize;
                        if idx < p.visible().len() {
                            if p.selected == idx {
                                return (self.pick(), false);
                            }
                            p.selected = idx;
                        }
                    } else {
                        self.overlay = None;
                    }
                    return (Vec::new(), false);
                }
                if matches!(self.overlay, Some(Overlay::Help(_))) {
                    self.overlay = None;
                    return (Vec::new(), false);
                }
                for (r, a) in self.regions.buttons.clone() {
                    if hit(r) {
                        return (self.answer(a), false);
                    }
                }
                if let Some(j) = self.regions.jump {
                    if hit(j) {
                        self.scroll = 0;
                        return (Vec::new(), false);
                    }
                }
                let c = self.regions.composer_text;
                if hit(c) && self.approvals.is_empty() {
                    let row = self.regions.composer_first + (m.row - c.y) as usize;
                    let shift = m.modifiers.contains(KeyModifiers::SHIFT);
                    self.composer
                        .click(self.composer_cols, row, (m.column - c.x) as usize, shift);
                    self.composer_drag = true;
                    return (Vec::new(), false);
                }
                if let Some(area) = self.regions.texts.iter().copied().find(|r| hit(*r)) {
                    let at = screen_pos(area, &m);
                    let sel = Selection {
                        anchor: at,
                        head: at,
                        dragging: true,
                    };
                    self.screen_selection = Some((area, sel));
                    return (Vec::new(), false);
                }
                if let Some(pos) = self.transcript_pos(m.column, m.row, top, false) {
                    // Count quick clicks on the same spot: 2 selects a
                    // word, 3 a row; either is copied at once.
                    let now = Instant::now();
                    let count = match self.last_click {
                        Some((at, p, n))
                            if p == pos && now.duration_since(at) < Duration::from_millis(400) =>
                        {
                            n % 3 + 1
                        }
                        _ => 1,
                    };
                    self.last_click = Some((now, pos, count));
                    let text = rendered
                        .lines
                        .get(pos.0)
                        .map(super::wrap::line_text)
                        .unwrap_or_default();
                    let span = match count {
                        2 => word_cols(&text, pos.1),
                        3 => Some(row_cols(&text)),
                        _ => None,
                    };
                    if let Some((a, b)) = span {
                        self.selection = Some(Selection {
                            anchor: (pos.0, a),
                            head: (pos.0, b),
                            dragging: false,
                        });
                        return (Vec::new(), true);
                    }
                    self.selection = Some(Selection {
                        anchor: pos,
                        head: pos,
                        dragging: true,
                    });
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.composer_drag => {
                let c = self.regions.composer_text;
                let row = (self.regions.composer_first + m.row.saturating_sub(c.y) as usize)
                    .min(self.regions.composer_first + c.height.saturating_sub(1) as usize);
                let col = m.column.saturating_sub(c.x) as usize;
                self.composer.click(self.composer_cols, row, col, true);
            }
            MouseEventKind::Up(MouseButton::Left) if self.composer_drag => {
                self.composer_drag = false;
            }
            MouseEventKind::Drag(MouseButton::Left) if self.screen_selection.is_some() => {
                if let Some((area, sel)) = &mut self.screen_selection {
                    sel.head = screen_pos(*area, &m);
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.screen_selection.is_some() => {
                let some = self.screen_selection.as_mut().is_some_and(|(_, sel)| {
                    sel.dragging = false;
                    sel.anchor != sel.head
                });
                if !some {
                    self.screen_selection = None;
                }
                return (Vec::new(), some);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let r = self.regions.transcript;
                if m.row < r.y {
                    self.scroll_by(1);
                } else if m.row >= r.y + r.height {
                    self.scroll_by(-1);
                }
                if let Some(sel) = self.selection {
                    if sel.dragging {
                        if let Some(pos) = self.transcript_pos(m.column, m.row, top, true) {
                            self.selection = Some(Selection { head: pos, ..sel });
                        }
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(sel) = self.selection {
                    if sel.dragging {
                        if sel.anchor == sel.head {
                            // A click: toggle the tool under it.
                            self.selection = None;
                            if let Some(&i) = rendered.owner.get(sel.anchor.0) {
                                let toggled = self.transcript.update(i, |e| match e {
                                    Entry::Tool(t) => {
                                        t.expanded = !t.expanded;
                                        true
                                    }
                                    _ => false,
                                });
                                if toggled == Some(true) {
                                    self.hold_top = Some(top);
                                }
                            }
                            return (Vec::new(), false);
                        }
                        self.selection = Some(Selection {
                            dragging: false,
                            ..sel
                        });
                        return (Vec::new(), true);
                    }
                }
            }
            _ => {}
        }
        (Vec::new(), false)
    }
}

/// The row and column in `area` that the mouse is on, or the nearest one.
fn screen_pos(area: Rect, m: &MouseEvent) -> (usize, usize) {
    let y = m.row.clamp(area.y, area.bottom().saturating_sub(1));
    let x = m.column.clamp(area.x, area.right());
    ((y - area.y) as usize, (x - area.x) as usize)
}

/// The display columns of the word (letters, digits, `_`, `-`, `.`, `/`,
/// so paths and identifiers select whole) at column `col`.
fn word_cols(text: &str, col: usize) -> Option<(usize, usize)> {
    use unicode_segmentation::UnicodeSegmentation;
    let is_word = |g: &str| {
        g.chars()
            .all(|c| c.is_alphanumeric() || "_-./:~".contains(c))
    };
    let cells: Vec<(usize, usize, bool)> = {
        let mut at = 0;
        text.graphemes(true)
            .map(|g| {
                let w = super::wrap::width(g);
                let cell = (at, w, is_word(g) && !g.trim().is_empty());
                at += w;
                cell
            })
            .collect()
    };
    let i = cells
        .iter()
        .position(|(at, w, _)| col >= *at && col < at + (*w).max(1))?;
    if !cells[i].2 {
        return None;
    }
    let mut a = i;
    while a > 0 && cells[a - 1].2 {
        a -= 1;
    }
    let mut b = i;
    while b + 1 < cells.len() && cells[b + 1].2 {
        b += 1;
    }
    Some((cells[a].0, cells[b].0 + cells[b].1))
}

/// The columns of a row's text, without its leading indent.
fn row_cols(text: &str) -> (usize, usize) {
    let indent = text.len() - text.trim_start().len();
    (indent, super::wrap::width(text.trim_end()))
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then) / 1000;
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", s / 60),
        3600..=86_399 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86_400),
    }
}

pub fn tokens(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else {
        format!("{:.1}k", n as f64 / 1000.0)
    }
}

/// `opencode/glm-5.3-flash` → `glm-5.3-flash`.
pub fn short_model(model: &str) -> String {
    model.rsplit('/').next().unwrap_or(model).to_owned()
}

/// Turns a raw run error into one readable line with the detail kept.
pub fn humanize_error(error: &str) -> String {
    let lower = error.to_lowercase();
    let hint =
        if lower.contains("401") || lower.contains("unauthorized") || lower.contains("api key") {
            "the provider refused the API key"
        } else if lower.contains("429") || lower.contains("rate limit") {
            "the provider is rate limiting"
        } else if lower.contains("timed out") || lower.contains("timeout") {
            "the provider did not answer in time"
        } else if lower.contains("context") && lower.contains("token") {
            "the conversation is too long for this model; start a /new session"
        } else if lower.contains("max turns") || lower.contains("max_turns") {
            "the run hit its turn limit"
        } else {
            "the run failed"
        };
    let detail = error.lines().next().unwrap_or("").trim();
    format!("{hint}: {}", super::wrap::truncate(detail, 300))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_core::events::ToolCallView;
    use crossterm::event::KeyEventKind;
    use serde_json::json;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn typed(app: &mut App, s: &str) {
        for c in s.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    }
    fn ready() -> App {
        let mut app = App::new("~/p".into(), Some("main".into()), "x/m".into(), None);
        app.agent_ready(Ok("x/m".into()));
        app
    }
    fn approval(id: u64) -> PendingApproval {
        PendingApproval {
            id,
            tool: "shell".into(),
            input: json!({"command": "ls"}),
            risk: "runs a command".into(),
            warnings: Vec::new(),
            always: Some("`ls`".into()),
        }
    }

    #[test]
    fn a_risky_call_is_only_allowed_by_a_person_and_once() {
        let mut app = ready();
        app.toggle_auto();
        let risky = PendingApproval {
            always: None,
            ..approval(1)
        };
        assert!(app.approval_requested(risky).is_empty());
        assert!(app.answer(Answer::Always).is_empty());
        assert_eq!(app.approvals.len(), 1);
        app.toggle_auto();
        app.toggle_auto();
        assert_eq!(app.approvals.len(), 1);
        let allowed = app.answer(Answer::Allow);
        assert_eq!(allowed, [Effect::Answer(1, Answer::Allow)]);
    }

    #[test]
    fn enter_sends_and_shows_message() {
        let mut app = ready();
        typed(&mut app, "hello");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            vec![Effect::Send("hello".into(), vec![])]
        );
        assert!(app.running());
        assert!(matches!(app.transcript.entry(0), Some(Entry::User(t)) if t == "hello"));
        assert!(matches!(
            app.transcript.last(),
            Some(Entry::Assistant { label: Some(_), .. })
        ));
        assert!(app.composer.is_empty());
    }

    #[test]
    fn typing_while_running_queues_and_esc_returns_it() {
        let mut app = ready();
        typed(&mut app, "one");
        app.on_key(key(KeyCode::Enter));
        typed(&mut app, "two");
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(
            app.queue,
            vec![Queued {
                text: "two".into(),
                attachments: vec![]
            }]
        );
        assert_eq!(app.on_key(key(KeyCode::Esc)), vec![Effect::Cancel]);
        assert_eq!(app.composer.text(), "two");
        assert!(app.queue.is_empty());
    }

    #[test]
    fn queued_message_is_sent_when_run_ends() {
        let mut app = ready();
        typed(&mut app, "one");
        app.on_key(key(KeyCode::Enter));
        typed(&mut app, "two");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(
            app.run_ended(None),
            vec![Effect::Send("two".into(), vec![])]
        );
    }

    #[test]
    fn approval_keys_answer_in_order_and_block_typing() {
        let mut app = ready();
        app.approval_requested(approval(1));
        app.approval_requested(approval(2));
        assert!(app.on_key(key(KeyCode::Char('x'))).is_empty());
        assert!(app.composer.is_empty());
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            vec![Effect::Answer(1, Answer::Allow)]
        );
        assert_eq!(
            app.on_key(key(KeyCode::Esc)),
            vec![Effect::Answer(2, Answer::Deny)]
        );
        assert!(app.approvals.is_empty());
    }

    #[test]
    fn auto_approve_answers_waiting_and_new_cards() {
        let mut app = ready();
        app.approval_requested(approval(1));
        let effects = app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(
            effects,
            vec![
                Effect::SetAutoApprove(true),
                Effect::Answer(1, Answer::Allow)
            ]
        );
        assert_eq!(
            app.approval_requested(approval(2)),
            vec![Effect::Answer(2, Answer::Allow)]
        );
    }

    #[test]
    fn ctrl_c_clears_then_stops_then_quits_on_second_press() {
        let mut app = ready();
        typed(&mut app, "draft");
        assert!(app.on_key(ctrl('c')).is_empty());
        assert!(app.composer.is_empty());
        assert!(app.on_key(ctrl('c')).is_empty());
        assert!(app.quit_armed.is_some());
        assert_eq!(app.on_key(ctrl('c')), vec![Effect::Quit]);
    }

    #[test]
    fn slash_popup_completes_and_runs() {
        let mut app = ready();
        typed(&mut app, "/mo");
        assert_eq!(app.slash_matches().len(), 1);
        assert_eq!(app.on_key(key(KeyCode::Enter)), vec![Effect::LoadModels]);
        assert!(matches!(
            app.overlay,
            Some(Overlay::Picker(Picker {
                kind: PickerKind::Models,
                ..
            }))
        ));
    }

    #[test]
    fn attachments_go_with_the_message_and_backspace_removes_them() {
        let mut app = ready();
        let fx = app.attach("a.png".into(), "image/png".into(), vec![1, 2], (4, 2));
        assert!(matches!(fx.as_slice(), [Effect::Thumbnail(1, _)]));
        app.attach("b.png".into(), "image/png".into(), vec![3], (4, 2));
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(app.attachments.len(), 1);
        assert!(
            app.on_key(key(KeyCode::Enter)).is_empty(),
            "image alone is not sent"
        );
        typed(&mut app, "what is this");
        let fx = app.on_key(key(KeyCode::Enter));
        assert!(
            matches!(fx.as_slice(), [Effect::Send(t, a)] if t == "what is this" && a.len() == 1)
        );
        assert!(app.attachments.is_empty());
        assert!(matches!(app.transcript.entry(1), Some(Entry::Images(v)) if v[0].label == "a.png"));
        app.set_thumb(
            1,
            Thumb {
                id: 7,
                cols: 2,
                rows: 1,
            },
        );
        assert!(matches!(app.transcript.entry(1), Some(Entry::Images(v)) if v[0].thumb.is_some()));
    }

    #[test]
    fn unknown_command_is_not_sent() {
        let mut app = ready();
        typed(&mut app, "/nope");
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(app.composer.text(), "/nope");
    }

    #[test]
    fn model_picker_accepts_typed_model() {
        let mut app = ready();
        app.command("/model");
        app.set_models(vec!["x/m".into(), "x/other".into()]);
        typed(&mut app, "zz/custom");
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            vec![Effect::SetModel("zz/custom".into())]
        );
        assert_eq!(app.phase, Phase::Starting);
    }

    #[test]
    fn stream_builds_answer_tools_and_footer() {
        let mut app = ready();
        typed(&mut app, "q");
        app.on_key(key(KeyCode::Enter));
        app.on_event(AgentEvent::ModelResponseChunk {
            text: "Look".into(),
        });
        app.on_event(AgentEvent::ModelResponseChunk { text: "ing".into() });
        app.on_event(AgentEvent::ToolCallRequested {
            call: ToolCallView::new("c1", "read_file", json!({"path": "a"})),
        });
        app.on_event(AgentEvent::ToolExecutionStarted {
            call_id: "c1".into(),
            tool: "read_file".into(),
        });
        app.on_event(AgentEvent::ToolExecutionCompleted {
            call_id: "c1".into(),
            duration_ms: 5,
            output_bytes: 3,
        });
        app.on_event(AgentEvent::ModelResponseChunk {
            text: "Done".into(),
        });
        let kinds: Vec<String> = app
            .transcript
            .entries()
            .map(|e| match e {
                Entry::User(_) => "user".to_string(),
                Entry::Assistant { text, label } => format!("answer:{text}:{}", label.is_some()),
                Entry::Tool(t) => format!("tool:{:?}", t.status),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "user",
                "answer:Looking:true",
                "tool:Done",
                "answer:Done:false"
            ]
        );
        // An answer that starts with a tool call still opens with the label.
        typed(&mut app, "again");
        app.run_ended(None);
        app.on_key(key(KeyCode::Enter));
        app.on_event(AgentEvent::ToolCallRequested {
            call: ToolCallView::new("c2", "glob", json!({})),
        });
        let n = app.transcript.entries().count();
        assert!(matches!(
            app.transcript.entry(n - 2),
            Some(Entry::Assistant { label: Some(_), .. })
        ));
        app.on_event(AgentEvent::RunCompleted {
            run_id: agentos_core::ids::RunId::new(),
            usage: agentos_core::model::Usage {
                input_tokens: 1000,
                output_tokens: 200,
                ..Default::default()
            },
            turns: 2,
        });
        assert!(
            matches!(app.transcript.last(), Some(Entry::Footer { text, .. }) if text.contains("1 tool") && text.contains("1.2k tokens"))
        );
        app.run_ended(None);
        assert_eq!(app.phase, Phase::Ready);
    }

    #[test]
    fn run_end_marks_unfinished_tools() {
        let mut app = ready();
        typed(&mut app, "q");
        app.on_key(key(KeyCode::Enter));
        app.on_event(AgentEvent::ToolCallRequested {
            call: ToolCallView::new("c1", "shell", json!({})),
        });
        app.on_event(AgentEvent::ToolExecutionStarted {
            call_id: "c1".into(),
            tool: "shell".into(),
        });
        app.on_event(AgentEvent::RunCancelled {
            run_id: agentos_core::ids::RunId::new(),
        });
        app.run_ended(None);
        assert!(
            matches!(app.transcript.entry(2), Some(Entry::Tool(t)) if t.status == ToolStatus::Failed)
        );
    }

    #[test]
    fn click_on_tool_row_toggles_it_and_drag_selects() {
        let mut app = ready();
        app.transcript.push(Entry::Tool(Tool::new(
            "c".into(),
            "x".into(),
            json!({}),
            ToolStatus::Done,
        )));
        app.regions.transcript = Rect::new(0, 1, 40, 10);
        let ev = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let r = app.transcript.render(40);
        app.on_mouse(ev(MouseEventKind::Down(MouseButton::Left), 3, 1), 0, &r);
        app.on_mouse(ev(MouseEventKind::Up(MouseButton::Left), 3, 1), 0, &r);
        assert!(matches!(app.transcript.entry(0), Some(Entry::Tool(t)) if t.expanded));
        app.on_mouse(ev(MouseEventKind::Down(MouseButton::Left), 2, 1), 0, &r);
        app.on_mouse(ev(MouseEventKind::Drag(MouseButton::Left), 9, 1), 0, &r);
        let (_, done) = app.on_mouse(ev(MouseEventKind::Up(MouseButton::Left), 9, 1), 0, &r);
        assert!(done);
        assert_eq!(app.selection.unwrap().ordered(), ((0, 2), (0, 9)));
        let _ = KeyEventKind::Press;
    }

    #[test]
    fn copying_a_marked_text_again_does_nothing_else() {
        let mut app = ready();
        app.approval_requested(approval(1));
        app.regions.texts = vec![Rect::new(1, 5, 30, 4)];
        let r = app.transcript.render(40);
        let ev = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let left = MouseButton::Left;
        app.on_mouse(ev(MouseEventKind::Down(left), 3, 5), 0, &r);
        app.on_mouse(ev(MouseEventKind::Drag(left), 90, 90), 0, &r);
        let (_, copy) = app.on_mouse(ev(MouseEventKind::Up(left), 90, 90), 0, &r);
        assert!(copy);
        let (_, sel) = app.screen_selection.expect("a selection");
        assert_eq!(sel.ordered(), ((0, 2), (3, 30)));
        app.selected = "text".into();
        // The first Ctrl+C or Cmd+C copies; the card still waits.
        let copy = vec![Effect::Copy("text".into())];
        assert_eq!(app.on_key(ctrl('c')), copy);
        assert_eq!(app.approvals.len(), 1);
        app.on_key(ctrl('c'));
        assert!(app.approvals.is_empty());
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::SUPER));
        assert_eq!(app.composer.text(), "");
    }

    #[test]
    fn double_click_selects_word_and_triple_selects_row() {
        let mut app = ready();
        app.transcript.push(Entry::Notice {
            level: Level::Info,
            text: "see src/main.rs now".into(),
        });
        app.regions.transcript = Rect::new(0, 0, 40, 10);
        let r = app.transcript.render(40);
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 8,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        app.on_mouse(down, 0, &r);
        let (_, copy) = app.on_mouse(down, 0, &r);
        assert!(copy);
        // "· see src/main.rs now": the path starts at column 6.
        assert_eq!(app.selection.unwrap().ordered(), ((0, 6), (0, 17)));
        let (_, copy) = app.on_mouse(down, 0, &r);
        assert!(copy);
        assert_eq!(app.selection.unwrap().ordered(), ((0, 0), (0, 21)));
    }

    #[test]
    fn composer_undo_copy_and_shift_select() {
        let mut app = ready();
        typed(&mut app, "hello world");
        app.on_key(KeyEvent::new(
            KeyCode::Left,
            KeyModifiers::SHIFT | KeyModifiers::ALT,
        ));
        assert_eq!(app.on_key(ctrl('c')), vec![Effect::Copy("world".into())]);
        assert_eq!(app.composer.text(), "hello world", "copy keeps the text");
        assert_eq!(app.on_key(ctrl('x')), vec![Effect::Copy("world".into())]);
        assert_eq!(app.composer.text(), "hello ");
        app.on_key(ctrl('z'));
        assert_eq!(app.composer.text(), "hello world");
    }
}
