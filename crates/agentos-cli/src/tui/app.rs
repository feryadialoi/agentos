//! TUI state and input handling. Nothing here does I/O: input and runtime
//! events change the state and return [`Effect`]s that the event loop in
//! `mod.rs` carries out. That keeps every key and click testable.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use agentos::session::SessionSummary;
use agentos_core::events::AgentEvent;
use agentos_core::message::{ContentBlock, Message, Role};
use agentos_core::model::Usage;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use serde_json::Value;

use std::collections::HashMap;
use std::sync::Arc;

use super::composer::Composer;
use super::diff::Change;
use super::dragon::Dragon;
use super::images::{Attachment, Thumb};
use super::transcript::{Entry, Fold, ImageRef, Level, Rendered, Tool, ToolStatus, Transcript};
use crate::chat_text::{Server, keep_end, whole_lines};
use crate::settings::{Setting, Settings};

/// Something the event loop must do.
#[derive(Debug, PartialEq)]
pub enum Effect {
    Send(String, Vec<Attachment>),
    /// Make and upload a thumbnail for the image with this key.
    Thumbnail(u64, Arc<Vec<u8>>),
    /// Attach the image on the clipboard.
    PasteImage,
    Cancel,
    /// Give these messages to the running turn.
    SendNow(Vec<String>),
    /// Let the running commands go on in the background.
    Background,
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
    /// Ask how the MCP servers are.
    Servers,
    /// Connect an MCP server again, or switch it off.
    Server(String, bool),
    /// Read the settings of `/config`.
    Settings,
    /// Write one of them; nothing takes it out.
    SaveSetting(Setting, Option<String>),
    /// Go to the next mode of the agent.
    NextMode,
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
    /// The running turn has it, and reads it at its next step.
    pub now: bool,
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
    /// What the call changes in a file.
    pub change: Option<Change>,
}

/// The chart of token use, as uploaded to the terminal.
pub struct Chart {
    pub thumb: Thumb,
    /// How many model calls it shows.
    pub calls: usize,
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
    /// What `/config` can change.
    Config,
    /// One of them, `App::setting`: a text to type, or a model to choose.
    Setting,
    Skills,
    Servers,
    /// One MCP server, `App::server`: what can be done with it, its tools.
    Server,
}

/// The rows of `/config`.
pub const SETTINGS: [(Setting, &str, &str); 3] = [
    (
        Setting::UserNickname,
        "user nickname",
        "what the agent calls you",
    ),
    (
        Setting::AgentNickname,
        "agent nickname",
        "what you call the agent",
    ),
    (
        Setting::Model,
        "default model",
        "what a new session starts with",
    ),
];

/// What the rows above the tools of an MCP server do.
const CONNECT: &str = "connect";
const SWITCH_OFF: &str = "off";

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
    /// The tokens of this session.
    Usage,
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

pub struct Command<'a> {
    pub name: &'a str,
    pub help: &'a str,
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
        help: "show all, nothing or the start of tool calls",
    },
    Command {
        name: "/usage",
        help: "show the tokens of this session as a chart",
    },
    Command {
        name: "/undo",
        help: "take back the last file changes",
    },
    Command {
        name: "/mcp",
        help: "show the MCP servers and switch them on or off",
    },
    Command {
        name: "/skills",
        help: "show the skills and use one",
    },
    Command {
        name: "/config",
        help: "nicknames and the default model",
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
    /// The list of commands over the input, and the first one it shows.
    pub commands: Option<(Rect, usize)>,
    /// Where the chart of token use stands, while it shows.
    pub chart: Option<Rect>,
    /// What shows of the dragon.
    pub dragon: Option<Rect>,
    /// Where text is typed.
    pub cursor: Option<(u16, u16)>,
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
    pub settings: Settings,
    /// The setting that is being changed.
    pub setting: Setting,
    /// `/name` and description of each skill.
    pub skills: Vec<(String, String)>,
    /// The MCP servers as they were when last asked.
    pub servers: Vec<Server>,
    /// The name of the one that is open.
    pub server: String,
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
    /// The width of the conversation at the last frame, and its first row:
    /// the entry it belongs to and which row of it. Another width breaks
    /// lines elsewhere, and the view stays at that entry.
    pub reading: (u16, Option<(usize, usize)>),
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
    /// The mode of the agent, when it has modes.
    pub mode: Option<String>,
    /// Tokens of the newest model call, and how many fit.
    pub context_tokens: u64,
    pub context_size: Option<u64>,
    pub session_tokens: u64,
    /// Tokens of each model call.
    pub calls: Vec<u64>,
    pub chart: Option<Chart>,
    /// What the run has used up to its last model call.
    run_usage: Usage,
    /// `session_tokens` when the run began.
    run_from: u64,
    /// The run is a command: it needs no summary.
    is_command: bool,
    pub slash_selected: usize,
    pub quit_armed: Option<Instant>,
    pub regions: Regions,
    pub dragon: Dragon,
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
            settings: Settings::default(),
            setting: Setting::UserNickname,
            skills: Vec::new(),
            servers: Vec::new(),
            server: String::new(),
            approvals: VecDeque::new(),
            queue: Vec::new(),
            dragon: Dragon::default(),
            attachments: Vec::new(),
            thumbs: HashMap::new(),
            next_key: 0,
            overlay: None,
            scroll: 0,
            last_total: 0,
            reading: (0, None),
            hold_top: None,
            composer_drag: false,
            last_click: None,
            selection: None,
            screen_selection: None,
            selected: String::new(),
            toast: None,
            auto_approve: false,
            mode: None,
            context_tokens: 0,
            context_size: None,
            session_tokens: 0,
            calls: Vec::new(),
            chart: None,
            run_usage: Usage::default(),
            run_from: 0,
            is_command: false,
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
        self.transcript.push(Entry::Assistant { text });
    }

    /// Forgets the conversation and shows `session` instead.
    pub fn clear_session(&mut self, session: Option<SessionSummary>) {
        self.transcript.clear();
        self.session = session;
        self.context_tokens = 0;
        self.session_tokens = 0;
        self.calls.clear();
        self.scroll = 0;
        self.selection = None;
    }

    /// A model call used this many tokens, of `size` that fit.
    pub fn used(&mut self, tokens: u64, size: Option<u64>) {
        self.context_tokens = tokens;
        self.context_size = size.or(self.context_size);
        self.session_tokens += tokens;
        self.calls.push(tokens);
    }

    pub fn add_tool(&mut self, tool: Tool) {
        self.run_tools += 1;
        self.transcript.push(Entry::Tool(tool.into()));
    }

    pub fn notice(&mut self, level: Level, text: impl Into<String>) {
        self.transcript.push(Entry::Notice {
            level,
            text: text.into(),
        });
    }

    /// When something on screen moves next. `None`: nothing does.
    pub fn moves_in(&self) -> Option<Duration> {
        let animates = self.running()
            || matches!(self.phase, Phase::Starting)
            || self.toast.is_some()
            || self.quit_armed.is_some();
        let dragon = self
            .regions
            .dragon
            .map(|_| self.dragon.moves_in(self.running()));
        let other = animates.then_some(Duration::from_millis(120));
        dragon.into_iter().chain(other).min()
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

    /// Commands and skills matching what is typed, when the input is a lone
    /// `/word`.
    pub fn slash_matches(&self) -> Vec<Command<'_>> {
        let t = self.composer.text();
        if !t.starts_with('/') || t.contains(char::is_whitespace) {
            return Vec::new();
        }
        let own = COMMANDS.iter().map(|c| (c.name, c.help));
        let skills = self
            .skills
            .iter()
            .map(|(name, about)| (&name[..], &about[..]));
        let all: Vec<(&str, &str)> = own.chain(skills).collect();
        // Names that begin like this, then those that have it inside.
        let begin = all.iter().filter(|(name, _)| name.starts_with(t));
        let inside = |(name, _): &&(&str, &str)| !name.starts_with(t) && name.contains(&t[1..]);
        let found = begin.chain(all.iter().filter(inside));
        found.map(|&(name, help)| Command { name, help }).collect()
    }

    /// The skills, or the commands of another agent. Each is used as
    /// `/name what for`.
    pub fn set_skills(&mut self, skills: impl IntoIterator<Item = (String, String)>) {
        let skills = skills
            .into_iter()
            .map(|(name, about)| (format!("/{name}"), about));
        let own = |name: &str| COMMANDS.iter().any(|c| c.name == name);
        self.skills = skills.filter(|(name, _)| !own(name)).collect();
        self.skills.sort();
    }

    /// Whether the text is `/name` of a skill; then it goes to the agent.
    fn is_skill(&self, name: &str) -> bool {
        self.skills.iter().any(|(skill, _)| skill == name)
    }

    /// What stands at the end of a command's row: what is set now, or the
    /// key that does the same.
    pub fn command_note(&self, name: &str) -> String {
        match name {
            "/new" => "ctrl+n".into(),
            "/sessions" => "ctrl+p".into(),
            "/tools" => "ctrl+o".into(),
            "/model" => short_model(&self.model),
            "/auto" if self.auto_approve => "on".into(),
            "/auto" => "off".into(),
            "/usage" if self.session_tokens > 0 => tokens(self.session_tokens),
            "/quit" => "ctrl+d".into(),
            _ => String::new(),
        }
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
        let lone = text.starts_with('/') && !text.contains(char::is_whitespace);
        if lone && !self.is_skill(&text) {
            let matches = self.slash_matches();
            let chosen = self.slash_selected.min(matches.len().saturating_sub(1));
            let Some(name) = matches.get(chosen).map(|c| c.name.to_owned()) else {
                self.toast(format!("unknown command {text}; type / to see the list"));
                return Vec::new();
            };
            self.slash_selected = 0;
            if self.is_skill(&name) {
                // Room for what it is for; enter again sends it as it is.
                self.composer.set(&format!("{name} "));
                return Vec::new();
            }
            self.composer.submit();
            return self.command(&name);
        }
        let message = |app: &mut Self| {
            app.composer.submit();
            Queued {
                text,
                attachments: std::mem::take(&mut app.attachments),
                now: false,
            }
        };
        match &self.phase {
            Phase::Starting => {
                self.toast("still starting; your message is queued");
                let message = message(self);
                self.queue.push(message);
                Vec::new()
            }
            Phase::Unavailable(why) => {
                let why = why.clone();
                self.toast(why);
                Vec::new()
            }
            Phase::Running { .. } => {
                let message = message(self);
                self.queue.push(message);
                Vec::new()
            }
            Phase::Ready => {
                let message = message(self);
                self.start_run(message)
            }
        }
    }

    /// Sends the text in the input, and what waits already, into the
    /// running turn.
    fn send_now(&mut self) -> Vec<Effect> {
        let effects = match self.composer.is_empty() && self.running() {
            true => Vec::new(),
            false => self.submit(),
        };
        if !self.running() || !effects.is_empty() {
            return effects;
        }
        let mut texts = Vec::new();
        for q in self.queue.iter_mut().filter(|q| !q.now) {
            if q.attachments.is_empty() {
                q.now = true;
                texts.push(q.text.clone());
            }
        }
        match (texts.is_empty(), self.queue.iter().any(|q| !q.now)) {
            (true, true) => {
                self.toast("a message with an image is sent when the answer ends");
                Vec::new()
            }
            (true, false) => Vec::new(),
            (false, _) => vec![Effect::SendNow(texts)],
        }
    }

    /// The running turn has read this message.
    pub fn joined(&mut self, text: &str) {
        if let Some(at) = self.queue.iter().position(|q| q.now && q.text == text) {
            self.queue.remove(at);
            self.transcript.push(Entry::User(text.to_owned()));
        }
    }

    /// Whether a shell command of the turn runs.
    pub fn runs_command(&self) -> bool {
        self.running()
            && self.transcript.entries().any(|entry| match entry {
                Entry::Tool(tool) => tool.name == "shell" && tool.status == ToolStatus::Running,
                _ => false,
            })
    }

    fn start_run(&mut self, q: Queued) -> Vec<Effect> {
        let Queued {
            text, attachments, ..
        } = q;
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
        self.transcript.push(Entry::Assistant {
            text: String::new(),
        });
        self.begin_run(false);
        vec![Effect::Send(text, attachments)]
    }

    fn begin_run(&mut self, is_command: bool) {
        self.phase = Phase::Running {
            since: Instant::now(),
        };
        self.is_command = is_command;
        self.run_tools = 0;
        self.run_ended = false;
        self.run_usage = Usage::default();
        self.run_from = self.session_tokens;
        self.scroll = 0;
        self.selection = None;
    }

    /// The agent carries out a command, such as `/undo`, and says how it went.
    pub fn start_command(&mut self) {
        self.say(String::new());
        self.begin_run(true);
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
                let shows = match self.transcript.fold_next() {
                    Fold::Full => "tool calls: everything shows",
                    Fold::Closed => "tool calls: one row each",
                    Fold::Preview => "tool calls: the first lines show",
                };
                self.toast(shows);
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
            "/usage" => {
                self.overlay = Some(Overlay::Usage);
                Vec::new()
            }
            "/undo" if self.running() => {
                self.toast("stop the running answer first (esc)");
                Vec::new()
            }
            "/undo" => vec![Effect::Undo],
            "/mcp" => self.open_picker(PickerKind::Servers),
            "/skills" => self.open_picker(PickerKind::Skills),
            "/config" => self.open_picker(PickerKind::Config),
            "/quit" => vec![Effect::Quit],
            _ => Vec::new(),
        }
    }

    fn new_session(&mut self) -> Vec<Effect> {
        if self.running() {
            self.toast("stop the running answer first (esc)");
            return Vec::new();
        }
        self.clear_session(None);
        vec![Effect::NewSession]
    }

    /// Shift+Tab: the next mode of an agent that has modes, else
    /// auto-approve on or off.
    fn next_mode(&mut self) -> Vec<Effect> {
        match self.mode {
            Some(_) => vec![Effect::NextMode],
            None => self.toggle_auto(),
        }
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
            PickerKind::Skills => {
                let skills = self.skills.iter().map(|(name, about)| PickItem {
                    label: name[1..].to_owned(),
                    detail: about.replace('\n', " "),
                    value: name.clone(),
                });
                picker.items = skills.collect();
                picker.loading = false;
                self.overlay = Some(Overlay::Picker(picker));
                return Vec::new();
            }
            PickerKind::Sessions => {
                picker.items = self.session_items();
                picker.loading = self.sessions.is_empty();
                Effect::LoadSessions
            }
            PickerKind::Models => Effect::LoadModels,
            PickerKind::Config => {
                picker.items = self.config_items();
                picker.selected = SETTINGS
                    .iter()
                    .position(|(setting, ..)| *setting == self.setting)
                    .unwrap_or(0);
                Effect::Settings
            }
            PickerKind::Setting if self.setting == Setting::Model => Effect::LoadModels,
            PickerKind::Setting => {
                let now = self.settings.get(self.setting);
                picker.query = now.unwrap_or_default().to_owned();
                picker.loading = false;
                self.overlay = Some(Overlay::Picker(picker));
                return Vec::new();
            }
            PickerKind::Servers | PickerKind::Server => {
                picker.items = self.server_items(kind);
                Effect::Servers
            }
        };
        self.overlay = Some(Overlay::Picker(picker));
        vec![effect]
    }

    fn config_items(&self) -> Vec<PickItem> {
        let rows = SETTINGS.iter().map(|(setting, name, about)| PickItem {
            label: (*name).to_owned(),
            detail: match self.settings.get(*setting) {
                Some(value) => value.to_owned(),
                None => format!("not set, {about}"),
            },
            value: (*name).to_owned(),
        });
        rows.collect()
    }

    pub fn set_settings(&mut self, settings: Settings) {
        self.settings = settings;
        let items = self.config_items();
        if let Some(Overlay::Picker(p)) = &mut self.overlay {
            if p.kind == PickerKind::Config {
                p.items = items;
                p.loading = false;
            }
        }
    }

    /// Opens a setting, or saves what was typed or chosen for it.
    fn pick_setting(&mut self, chosen: Option<String>, typed: String) -> Vec<Effect> {
        let kind = match &self.overlay {
            Some(Overlay::Picker(p)) => p.kind,
            _ => return Vec::new(),
        };
        if kind == PickerKind::Config {
            let row = SETTINGS
                .iter()
                .find(|(_, name, _)| Some(*name) == chosen.as_deref());
            let Some((setting, ..)) = row else {
                return Vec::new();
            };
            self.setting = *setting;
            return self.open_picker(PickerKind::Setting);
        }
        let value = match self.setting {
            // A typed `provider/model` not in the list is used as is.
            Setting::Model => match chosen.or_else(|| typed.contains('/').then_some(typed)) {
                Some(model) => Some(model),
                None => return Vec::new(),
            },
            _ => Some(typed).filter(|name| !name.is_empty()),
        };
        let mut effects = Vec::new();
        if value.as_deref() != self.settings.get(self.setting) {
            effects.push(Effect::SaveSetting(self.setting, value));
        }
        // Back in the list, which reads them again after the change.
        effects.extend(self.open_picker(PickerKind::Config));
        effects
    }

    /// The rows for the MCP servers, or for the one that is open.
    fn server_items(&self, kind: PickerKind) -> Vec<PickItem> {
        let item = |label: &str, detail: String, value: &str| PickItem {
            label: label.to_owned(),
            detail,
            value: value.to_owned(),
        };
        if kind == PickerKind::Servers {
            let rows = self.servers.iter().map(|server| {
                let state = match (server.connected, server.tools.len()) {
                    (true, 1) => "connected, 1 tool".to_owned(),
                    (true, tools) => format!("connected, {tools} tools"),
                    _ => server.state.clone(),
                };
                item(&server.name, state, &server.name)
            });
            return rows.collect();
        }
        let Some(server) = self.servers.iter().find(|s| s.name == self.server) else {
            return Vec::new();
        };
        let mut items = match server.on {
            true => vec![
                item("Reconnect", "start it again".into(), CONNECT),
                item("Switch off", "for this session".into(), SWITCH_OFF),
            ],
            false => vec![item("Switch on", "connect it".into(), CONNECT)],
        };
        let first_line = |text: &str| text.trim().lines().next().unwrap_or_default().to_owned();
        let tools = server.tools.iter();
        items.extend(tools.map(|(name, about)| item(name, first_line(about), "")));
        items
    }

    /// The servers as they are now; an open list of them follows.
    pub fn set_servers(&mut self, servers: Vec<Server>) {
        self.servers = servers;
        self.show_servers(false);
    }

    fn show_servers(&mut self, loading: bool) {
        let kind = match &self.overlay {
            Some(Overlay::Picker(p)) => p.kind,
            _ => return,
        };
        if !matches!(kind, PickerKind::Servers | PickerKind::Server) {
            return;
        }
        let items = self.server_items(kind);
        if let Some(Overlay::Picker(p)) = &mut self.overlay {
            p.items = items;
            p.loading = loading;
            p.selected = p.selected.min(p.visible().len().saturating_sub(1));
        }
    }

    /// Opens a server from the list, or does what was chosen with it.
    fn pick_server(&mut self, kind: PickerKind, chosen: Option<String>) -> Vec<Effect> {
        let Some(chosen) = chosen else {
            return Vec::new();
        };
        if kind == PickerKind::Servers {
            self.server = chosen;
            return self.open_picker(PickerKind::Server);
        }
        let on = match chosen.as_str() {
            CONNECT => true,
            SWITCH_OFF => false,
            // A tool is there to be read.
            _ => return Vec::new(),
        };
        let name = self.server.clone();
        if let Some(server) = self.servers.iter_mut().find(|s| s.name == name) {
            server.on = on;
            server.connected = false;
            server.tools.clear();
            server.state = if on { "connecting…" } else { "switched off" }.into();
        }
        self.show_servers(true);
        vec![Effect::Server(name, on)]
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
                detail: match s.message_count {
                    0 => ago(now, s.updated_at_ms),
                    n => format!("{} · {n} messages", ago(now, s.updated_at_ms)),
                },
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
        let Some(Overlay::Picker(p)) = &mut self.overlay else {
            return;
        };
        let current = match p.kind {
            PickerKind::Models => &self.model,
            PickerKind::Setting if self.setting == Setting::Model => {
                self.settings.model.as_ref().unwrap_or(&self.model)
            }
            _ => return,
        };
        let items = models.into_iter().map(|m| PickItem {
            detail: if m == *current {
                "current".into()
            } else {
                String::new()
            },
            label: m.clone(),
            value: m,
        });
        p.items = items.collect();
        p.selected = p
            .items
            .iter()
            .position(|i| i.value == *current)
            .unwrap_or(0);
        p.loading = false;
    }

    fn pick(&mut self) -> Vec<Effect> {
        let Some(Overlay::Picker(p)) = &self.overlay else {
            return Vec::new();
        };
        let visible = p.visible();
        let chosen = visible.get(p.selected).map(|&i| p.items[i].value.clone());
        let kind = p.kind;
        let typed = p.query.trim().to_owned();
        if matches!(kind, PickerKind::Servers | PickerKind::Server) {
            return self.pick_server(kind, chosen);
        }
        if matches!(kind, PickerKind::Config | PickerKind::Setting) {
            return self.pick_setting(chosen, typed);
        }
        self.overlay = None;
        match kind {
            PickerKind::Config | PickerKind::Setting => Vec::new(),
            PickerKind::Servers | PickerKind::Server => Vec::new(),
            PickerKind::Skills => {
                if let Some(name) = chosen {
                    self.composer.set(&format!("{name} "));
                }
                Vec::new()
            }
            PickerKind::Sessions => match chosen
                .and_then(|v| uuid::Uuid::parse_str(&v).ok())
                .map(agentos::SessionId::from_uuid)
            {
                Some(id) => {
                    if self.session.as_ref().is_some_and(|s| s.id == id) {
                        return Vec::new();
                    }
                    if self.running() {
                        self.toast("stop the running answer first (esc)");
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
                    self.transcript.push(Entry::Assistant { text });
                }
            }
            AgentEvent::ToolCallRequested { call } => {
                self.add_tool(Tool::new(
                    call.id,
                    call.tool,
                    call.input,
                    ToolStatus::Requested,
                ));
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
                // The event carries the sum of the run up to here.
                let before = std::mem::replace(&mut self.run_usage, usage);
                self.used(usage.total().saturating_sub(before.total()), None);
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
                let s = if turns == 1 { "" } else { "s" };
                self.run_completed(&format!(" · {turns} turn{s}"), usage.total());
            }
            AgentEvent::RunFailed { error, .. } => {
                self.notice(Level::Error, humanize_error(&error));
                self.run_ended = true;
            }
            AgentEvent::RunCancelled { .. } => self.run_cancelled(),
            _ => {}
        }
    }

    /// The summary under a finished run.
    fn run_completed(&mut self, turns: &str, used: u64) {
        let secs = self.run_secs();
        let tools = match self.run_tools {
            0 => String::new(),
            1 => " · 1 tool".into(),
            n => format!(" · {n} tools"),
        };
        let used = match used {
            0 => String::new(),
            n => format!(" · {} tokens", tokens(n)),
        };
        let mut who = vec![short_model(&self.model), secs];
        who.splice(0..0, self.transcript.agent.clone());
        who.retain(|word| !word.is_empty());
        let text = format!("✓ {}{tools}{turns}{used}", who.join(" · "));
        self.transcript.push(Entry::Footer { text, ok: true });
        self.run_ended = true;
    }

    fn run_cancelled(&mut self) {
        let secs = self.run_secs();
        self.transcript.push(Entry::Footer {
            text: format!("■ stopped after {secs}"),
            ok: false,
        });
        self.run_ended = true;
    }

    /// The turn of an ACP agent ended for this reason.
    pub fn run_stopped(&mut self, reason: &str) {
        let why = match reason {
            "cancelled" => return self.run_cancelled(),
            "end_turn" if self.is_command => {
                self.run_ended = true;
                return;
            }
            "end_turn" => {
                return self.run_completed("", self.session_tokens - self.run_from);
            }
            "max_turn_requests" => "it took too many steps; ask it to go on",
            "max_tokens" => "the answer got too long; ask it to go on",
            "refusal" => "the model refused to go on",
            other => other,
        };
        self.notice(Level::Warn, format!("the agent stopped: {why}"));
        self.run_ended = true;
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
        // What it did not read in time starts the next turn.
        for q in &mut self.queue {
            q.now = false;
        }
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
        self.clear_session(Some(summary));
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
                        self.transcript
                            .push(Entry::Assistant { text: text.clone() });
                        last_user = false;
                    }
                    (Role::Assistant, ContentBlock::ToolUse { id, name, input }) => {
                        if last_user {
                            self.transcript.push(Entry::Assistant {
                                text: String::new(),
                            });
                        }
                        let (id, name) = (id.clone(), name.clone());
                        let tool = Tool::new(id, name, input.clone(), ToolStatus::Done);
                        self.transcript.push(Entry::Tool(tool.into()));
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
                Overlay::Usage => {
                    self.overlay = None;
                    Vec::new()
                }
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
                        // Back to the list it was opened from.
                        KeyCode::Esc if p.kind == PickerKind::Server => {
                            return self.open_picker(PickerKind::Servers);
                        }
                        KeyCode::Esc if p.kind == PickerKind::Setting => {
                            return self.open_picker(PickerKind::Config);
                        }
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
                KeyCode::BackTab => self.next_mode(),
                _ => {
                    self.toast("answer the tool call first");
                    Vec::new()
                }
            };
        }

        let slash = self.slash_matches();
        let slash: Vec<String> = slash.into_iter().map(|c| c.name.to_owned()).collect();
        let cols = self.composer_cols;
        match key.code {
            KeyCode::Enter if shift || alt => self.composer.insert("\n"),
            KeyCode::Char('j') if ctrl => self.composer.insert("\n"),
            KeyCode::Enter if ctrl => return self.send_now(),
            KeyCode::Char('b') if ctrl => {
                if self.runs_command() {
                    return vec![Effect::Background];
                }
                self.toast("no command is running");
            }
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
                self.composer
                    .set(&slash[self.slash_selected.min(slash.len() - 1)]);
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
            KeyCode::BackTab => return self.next_mode(),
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
                } else if self.regions.commands.is_some_and(|(r, _)| hit(r)) {
                    let last = self.slash_matches().len().saturating_sub(1);
                    self.slash_selected = match up {
                        true => self.slash_selected.saturating_sub(1),
                        false => (self.slash_selected + 1).min(last),
                    };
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
                if matches!(self.overlay, Some(Overlay::Help(_) | Overlay::Usage)) {
                    self.overlay = None;
                    return (Vec::new(), false);
                }
                if let Some((_, first)) = self.regions.commands.filter(|(r, _)| hit(*r)) {
                    let at =
                        first + (m.row - self.regions.commands.map_or(0, |(r, _)| r.y)) as usize;
                    self.slash_selected = at;
                    return (self.submit(), false);
                }
                if self.regions.dragon.is_some_and(hit) {
                    self.dragon.wake();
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
                                let first = rendered.owner.iter().position(|o| *o == i);
                                let rows = rendered.owner.iter().filter(|o| **o == i).count();
                                let row = sel.anchor.0 - first.unwrap_or(sel.anchor.0);
                                let cols = self.regions.transcript.width as usize;
                                if self.transcript.click(i, row, rows, cols) {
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
            change: None,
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
            Some(Entry::Assistant { text }) if text.is_empty()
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
                attachments: vec![],
                now: false,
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
    fn ctrl_enter_sends_into_the_running_turn() {
        let now = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
        let mut app = ready();
        typed(&mut app, "one");
        // Nothing runs: it sends as enter does.
        assert_eq!(app.on_key(now), vec![Effect::Send("one".into(), vec![])]);
        typed(&mut app, "two");
        app.on_key(key(KeyCode::Enter));
        typed(&mut app, "three");
        let sent = vec![Effect::SendNow(vec!["two".into(), "three".into()])];
        assert_eq!(app.on_key(now), sent);
        // Each is given once.
        assert!(app.on_key(now).is_empty());

        app.joined("two");
        assert!(matches!(app.transcript.last(), Some(Entry::User(t)) if t == "two"));
        // What the turn did not read is sent after it.
        let next = vec![Effect::Send("three".into(), vec![])];
        assert_eq!(app.run_ended(None), next);
        assert!(app.queue.is_empty());
    }

    #[test]
    fn ctrl_b_needs_a_running_command() {
        let away = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
        let mut app = ready();
        typed(&mut app, "one");
        app.on_key(key(KeyCode::Enter));
        assert!(app.on_key(away).is_empty());
        let input = serde_json::json!({ "command": "sleep 9" });
        app.add_tool(Tool::new(
            "1".into(),
            "shell".into(),
            input,
            ToolStatus::Running,
        ));
        assert_eq!(app.on_key(away), vec![Effect::Background]);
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
    fn a_skill_is_chosen_and_sent_with_what_it_is_for() {
        let mut app = ready();
        let skill = |name: &str| (name.to_owned(), "Does it".to_owned());
        // A skill cannot take the place of a command of the chat.
        app.set_skills([skill("release-notes"), skill("mcp")]);
        assert_eq!(app.skills.len(), 1);
        typed(&mut app, "/rel");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.composer.text(), "/release-notes ");
        typed(&mut app, "v2");
        let sent = app.on_key(key(KeyCode::Enter));
        assert!(matches!(&sent[..], [Effect::Send(text, _)] if text == "/release-notes v2"));

        let mut app = ready();
        app.set_skills([skill("release-notes")]);
        typed(&mut app, "/skills");
        app.on_key(key(KeyCode::Enter));
        app.on_key(key(KeyCode::Enter));
        // And alone, without a word behind it.
        let sent = app.on_key(key(KeyCode::Enter));
        assert!(matches!(&sent[..], [Effect::Send(text, _)] if text == "/release-notes"));
    }

    #[test]
    fn config_changes_a_nickname_and_the_default_model() {
        let mut app = ready();
        typed(&mut app, "/config");
        assert_eq!(app.on_key(key(KeyCode::Enter)), vec![Effect::Settings]);
        app.set_settings(Settings {
            agent_nickname: Some("AgentOS".into()),
            ..Settings::default()
        });
        app.on_key(key(KeyCode::Enter));
        typed(&mut app, "Aloi");
        let saved = Effect::SaveSetting(Setting::UserNickname, Some("Aloi".into()));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            vec![saved, Effect::Settings]
        );

        // What is set now can be changed; nothing changed is not saved.
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.on_key(key(KeyCode::Enter)), vec![Effect::Settings]);

        app.on_key(key(KeyCode::Down));
        assert_eq!(app.on_key(key(KeyCode::Enter)), vec![Effect::LoadModels]);
        app.set_models(vec!["x/m".into(), "x/other".into()]);
        app.on_key(key(KeyCode::Down));
        let saved = Effect::SaveSetting(Setting::Model, Some("x/other".into()));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            vec![saved, Effect::Settings]
        );
        // The model of this session stays.
        assert_eq!(app.model, "x/m");
    }

    #[test]
    fn mcp_lists_the_servers_and_manages_one() {
        let mut app = ready();
        typed(&mut app, "/mcp");
        assert_eq!(app.on_key(key(KeyCode::Enter)), vec![Effect::Servers]);
        let server = Server {
            name: "codeos".into(),
            state: "connected".into(),
            connected: true,
            on: true,
            tools: vec![("refs".into(), "Finds uses\nof a symbol".into())],
        };
        app.set_servers(vec![server]);
        let rows = |app: &App| -> Vec<String> {
            let Some(Overlay::Picker(p)) = &app.overlay else {
                return Vec::new();
            };
            let rows = p.items.iter();
            rows.map(|i| format!("{}: {}", i.label, i.detail)).collect()
        };
        assert_eq!(rows(&app), ["codeos: connected, 1 tool"]);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(
            rows(&app)[1..],
            ["Switch off: for this session", "refs: Finds uses"]
        );
        app.on_key(key(KeyCode::Down));
        let off = vec![Effect::Server("codeos".into(), false)];
        assert_eq!(app.on_key(key(KeyCode::Enter)), off);
        assert_eq!(rows(&app), ["Switch on: connect it"]);
        // esc goes back to the list first.
        app.on_key(key(KeyCode::Esc));
        assert_eq!(rows(&app), ["codeos: switched off"]);
        app.on_key(key(KeyCode::Esc));
        assert!(app.overlay.is_none());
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
                Entry::Assistant { text } => format!("answer:{text}"),
                Entry::Tool(t) => format!("tool:{:?}", t.status),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["user", "answer:Looking", "tool:Done", "answer:Done"]
        );
        // An answer can start with a tool call.
        typed(&mut app, "again");
        app.run_ended(None);
        app.on_key(key(KeyCode::Enter));
        app.on_event(AgentEvent::ToolCallRequested {
            call: ToolCallView::new("c2", "glob", json!({})),
        });
        let n = app.transcript.entries().count();
        assert!(matches!(
            app.transcript.entry(n - 2),
            Some(Entry::Assistant { text }) if text.is_empty()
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
    fn tokens_are_counted_once_per_model_call() {
        let mut app = ready();
        let turn = |index, input_tokens| AgentEvent::TurnCompleted {
            index,
            usage: Usage {
                input_tokens,
                ..Usage::default()
            },
        };
        for _ in 0..2 {
            app.start_command();
            // The second event includes the tokens of the first.
            app.on_event(turn(1, 100));
            app.on_event(turn(2, 250));
        }
        assert_eq!(app.calls, [100, 150, 100, 150]);
        assert_eq!((app.context_tokens, app.session_tokens), (150, 500));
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
        let tool = Tool::new("c".into(), "x".into(), json!({}), ToolStatus::Done);
        app.transcript.push(Entry::Tool(tool.into()));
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
        assert!(matches!(app.transcript.entry(0), Some(Entry::Tool(t)) if t.fold == Fold::Full));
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
