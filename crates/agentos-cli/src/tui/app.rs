//! TUI state and input handling. Nothing here does I/O: input and runtime
//! events change the state and return [`Effect`]s that the event loop in
//! `mod.rs` carries out. That keeps every key and click testable.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use agentos::config::{MascotColor, PermissionCards, ToolCallView};
use agentos::hooks::HookInfo;
use agentos::session::SessionSummary;
use agentos_core::events::{AgentEvent, AutomaticOutcome};
use agentos_core::hooks::HookNoteKind;
use agentos_core::message::{ContentBlock, Message, Role};
use agentos_core::model::Usage;
use agentos_core::plan_limits::PlanLimits;
use agentos_provider::claude_code::ClaudeCodeNames;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use serde_json::Value;

use std::collections::HashMap;
use std::sync::Arc;

use super::composer::Composer;
use super::diff::Change;
use super::dragon::Dragon;
use super::files;
use super::fleet;
use super::gate;
use super::images::{Attachment, Thumb};
use super::links;
use super::memory::{self, Panel};
use super::shell::Exit;
use super::status::Status;
use super::themes::{AUTO, THEMES};
use super::transcript::{Entry, Fold, ImageRef, Level, Rendered, Tool, ToolStatus, Transcript};
use crate::acp::describe::title_and_kind;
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
    SendNow(Vec<(String, Vec<Attachment>)>),
    /// Let the running commands go on in the background.
    Background,
    Answer(u64, Answer),
    NewSession,
    /// Read the configuration, the skills and the hooks again, and go on in
    /// this session.
    Reload,
    OpenSession(agentos::SessionId),
    LoadSessions,
    LoadModels,
    SetModel(String),
    SetAutoApprove(bool),
    Copy(String),
    /// Open this link in the browser.
    OpenLink(String),
    /// Take back the file changes of the last run.
    Undo,
    /// Put a summary in the place of the conversation so far.
    Compact,
    /// Say what fills the context.
    Context,
    /// Look which files can be named with `@`.
    LoadFiles,
    /// Ask how the MCP servers are.
    Servers,
    /// Connect an MCP server again, or switch it off.
    Server(String, bool),
    /// List the hooks.
    Hooks,
    /// List what is always allowed in this project, after taking this one
    /// back.
    Allowed(Option<String>),
    /// Read what the last days used.
    LoadUsage,
    /// Read the settings of `/config`.
    Settings,
    /// Write one of them; nothing takes it out.
    SaveSetting(Setting, Option<String>),
    /// Go to the next mode of the agent.
    NextMode,
    /// Sign in to this MCP server.
    SignIn(String),
    /// Read what the agent offers for this option.
    LoadChoices(&'static str),
    /// Choose one of them.
    Choose(&'static str, String),
    /// Run what was typed after `!`: the id of its row and the command.
    Shell(String, String),
    StopShell,
    /// Draw in the colors of this theme.
    Theme(String),
    /// Search the memory, once nothing more is typed.
    Recall(String),
    /// Start a turn for the messages of other agents that wait. With `true`
    /// the person lets the agents go on.
    ReadMail(bool),
    /// Look at the other agents, and follow them from now on or no more.
    Fleet(Option<bool>),
    /// Send an agent a message of the person.
    WriteTo(String, String),
    /// Look at the connections behind the gateway, after doing this with one.
    Gate(Option<(&'static str, String)>),
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Allow,
    Always,
    Deny,
    /// The way to go on with this number, from 0.
    Choice(usize),
    /// The person's own words: the answer to a question, or what to do
    /// instead of a call.
    Say(String),
}

/// A message typed while an answer runs, read at its next step or sent when
/// it ends.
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
    /// That covers this call alone, and auto-approve does not take it.
    pub exact: bool,
    /// What the call changes in a file.
    pub change: Option<Change>,
    /// Set when there are several ways to go on, as after a plan, instead
    /// of allowing a call.
    pub question: Option<Question>,
    pub draft: Draft,
}

/// The answer that the person is about to give.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Draft {
    /// The chosen row.
    pub at: usize,
    /// What is typed in the row that takes words.
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Question {
    pub title: String,
    pub about: String,
    pub choices: Vec<String>,
    /// It takes an answer in the person's own words too.
    pub takes_words: bool,
}

impl PendingApproval {
    /// The answers of a card with one per row, and what each says.
    pub fn rows(&self) -> Vec<(Answer, String)> {
        let words = || Answer::Say(String::new());
        if let Some(question) = &self.question {
            let choices = question.choices.iter().enumerate();
            let choices = choices.map(|(at, choice)| (Answer::Choice(at), choice.clone()));
            let own = match question.choices.is_empty() {
                true => "your answer",
                false => "another answer",
            };
            let own = question.takes_words.then(|| (words(), own.to_owned()));
            let leave = (Answer::Deny, "leave it".to_owned());
            return choices.chain(own).chain([leave]).collect();
        }
        let always = self.always.as_ref();
        let always = always.map(|covers| (Answer::Always, format!("always allow {covers}")));
        let instead = (words(), "deny, and say what to do instead".to_owned());
        [Some((Answer::Allow, "allow".into())), always, Some(instead)]
            .into_iter()
            .flatten()
            .collect()
    }

    /// The chosen row is the one that takes words.
    pub fn is_typing(&self) -> bool {
        let rows = self.rows();
        matches!(rows.get(self.draft.at), Some((Answer::Say(_), _)))
    }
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
    Hooks,
    /// What is always allowed in this project.
    Allowed,
    Servers,
    /// One MCP server, `App::server`: what can be done with it, its tools.
    Server,
    /// What the agent offers for an option: `MODE` or `EFFORT`.
    Choice(&'static str),
    /// The chosen row shows at once, before it is taken.
    Theme,
}

/// How a turn ends whose message a hook stopped.
pub const BLOCKED: &str = "blocked";

/// The categories of options in ACP.
pub const MODE: &str = "mode";
pub const EFFORT: &str = "thought_level";

/// One thing to choose for an option of the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub name: String,
    pub about: String,
}

/// The rows of `/config`.
pub const SETTINGS: [(Setting, &str, &str); 8] = [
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
    (Setting::Theme, "theme", "it follows your terminal"),
    (
        Setting::ToolCalls,
        "tool calls",
        "how much of each one shows",
    ),
    (
        Setting::Permissions,
        "permissions",
        "who decides whether a tool runs",
    ),
    (
        Setting::PermissionCards,
        "permission cards",
        "how you answer before a tool runs",
    ),
    (
        Setting::MascotColor,
        "mascot color",
        "the dragon at the top, enter keeps it, esc takes it back",
    ),
];

/// The words that a setting can have, with what each does.
fn listed(setting: Setting) -> Vec<(&'static str, &'static str)> {
    match setting {
        Setting::ToolCalls => ToolCallView::ALL
            .map(|view| (view.as_str(), Fold::from(view).words()))
            .to_vec(),
        Setting::Permissions => vec![
            ("auto", "safe calls run by themselves, you decide the rest"),
            ("ask", "you decide every call that is not only reading"),
        ],
        Setting::PermissionCards => PermissionCards::ALL
            .map(|cards| {
                let what = match cards {
                    PermissionCards::List => "choose with ↑ ↓ and enter, or by number",
                    PermissionCards::Letters => "press y, a or n",
                };
                (cards.as_str(), what)
            })
            .to_vec(),
        Setting::MascotColor => MascotColor::ALL
            .map(|color| {
                let what = match color {
                    MascotColor::Onyx => "dark: all charcoal, silver eye",
                    MascotColor::Obsidian => "dark: charcoal, crimson wings, amber eye",
                    MascotColor::Midnight => "dark: navy, violet wings, ice blue eye",
                    MascotColor::Shadow => "dark: plum, teal wings, gold eye",
                    _ => "",
                };
                (color.as_str(), what)
            })
            .to_vec(),
        _ => Vec::new(),
    }
}

/// What the rows above the tools of an MCP server do.
const CONNECT: &str = "connect";
const SWITCH_OFF: &str = "off";
const SIGN_IN: &str = "sign-in";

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
    /// The plan, and the tokens of this session and the last days.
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
        name: "/mode",
        help: "what the agent may do without asking",
    },
    Command {
        name: "/effort",
        help: "how much the model thinks",
    },
    Command {
        name: "/auto",
        help: "turn auto-approve of tool calls on or off",
    },
    Command {
        name: "/allowed",
        help: "show what is always allowed here and take it back",
    },
    Command {
        name: "/tools",
        help: "show all, nothing or the start of tool calls",
    },
    Command {
        name: "/usage",
        help: "show the Claude plan, tokens and cache",
    },
    Command {
        name: "/context",
        help: "show what fills the context",
    },
    Command {
        name: "/compact",
        help: "go on with a summary of the conversation",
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
        name: "/reload",
        help: "use MCP servers, skills and settings added since the start",
    },
    Command {
        name: "/hooks",
        help: "show your commands that run at fixed moments",
    },
    Command {
        name: "/memory",
        help: "show or hide what the agent remembers",
    },
    Command {
        name: "/fleet",
        help: "show or hide the other agents, and write to them",
    },
    Command {
        name: "/gate",
        help: "show or hide the connections of the gateway",
    },
    Command {
        name: "/theme",
        help: "choose the colors, or let them follow your terminal",
    },
    Command {
        name: "/config",
        help: "nicknames, the default model and the theme",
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
        name: "/exit",
        help: "leave the chat",
    },
    Command {
        name: "/quit",
        help: "the same as /exit",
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
    /// The panel of `/memory`, `/fleet` or `/gate`, and where each row of its
    /// list stands.
    pub memory: Option<Rect>,
    pub memories: Vec<(Rect, usize)>,
    /// The list of commands over the input, and the first one it shows.
    pub commands: Option<(Rect, usize)>,
    /// Where the chart of token use stands, while it shows.
    pub chart: Option<Rect>,
    /// What shows of the dragon.
    pub dragon: Option<Rect>,
    /// Where text is typed.
    pub cursor: Option<(u16, u16)>,
    /// What opens with a click.
    pub links: links::Places,
}

pub struct App {
    pub transcript: Transcript,
    pub composer: Composer,
    pub phase: Phase,
    /// The name of the theme that was chosen.
    pub theme: String,
    /// The panel of `/memory`, while it shows.
    pub memory: Option<Panel>,
    /// The panel of `/fleet`; one panel shows at a time.
    pub fleet: Option<fleet::Panel>,
    /// The panel of `/gate`.
    pub gate: Option<gate::Panel>,
    /// Who wrote something that no turn has read, and whether it waits for
    /// the person.
    mail: Vec<String>,
    mail_held: bool,
    /// Agents that came and went, as the last line about it says.
    moved: fleet::Moves,
    /// The same, not said yet: a line would cut the answer in two.
    moved_since: fleet::Moves,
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
    /// Where the listed hooks come from.
    pub hooks_file: String,
    /// The MCP servers as they were when last asked.
    pub servers: Vec<Server>,
    /// The name of the one that is open.
    pub server: String,
    pub approvals: VecDeque<PendingApproval>,
    /// How a card about a tool call is answered.
    pub cards: PermissionCards,
    /// The color the dragon has, see `shown_mascot`.
    /// Auto mode decides here; an agent that has modes says so itself.
    pub auto_mode: bool,
    pub mascot_color: MascotColor,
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
    /// How many rows there were from that one on. Steps fold away above and
    /// below it, and it must not move for that.
    pub rows_below: usize,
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
    /// What the model says next is an answer of its own.
    next_answer: bool,
    /// The answer that an agent behind ACP writes.
    pub answer_id: Option<String>,
    pub auto_approve: bool,
    /// The mode of the agent, when it has modes.
    pub mode: Option<String>,
    /// How much its model thinks, when that can be chosen.
    pub effort: Option<String>,
    /// `!` works: the agent can be told what a command printed.
    pub has_shell: bool,
    /// The agent reads messages while it works, at its next step.
    pub can_steer: bool,
    /// The row of the command that the person runs.
    shell: Option<String>,
    /// Commands and what they printed, for the next message.
    shell_notes: Vec<(String, String)>,
    /// Tokens of the newest model call, and how many fit.
    pub context_tokens: u64,
    pub context_size: Option<u64>,
    pub session_tokens: u64,
    /// Tokens of each model call.
    pub calls: Vec<u64>,
    pub chart: Option<Chart>,
    /// What this session used since it was opened here.
    pub since_open: crate::usage::Total,
    /// What the last days used, once `/usage` has read it.
    pub history: Option<Result<crate::usage::History, String>>,
    /// How much of the Claude plan is used, as last heard.
    pub plan: Option<PlanLimits>,
    /// The providers that answer from that plan.
    pub on_plan: Vec<String>,
    /// What the plan and the models of each of them are called.
    pub claude_names: HashMap<String, ClaudeCodeNames>,
    /// What an agent behind ACP calls the open conversation.
    pub named: Option<String>,
    /// What the run has used up to its last model call.
    run_usage: Usage,
    /// `session_tokens` when the run began.
    run_from: u64,
    /// The run is a command: it needs no summary.
    is_command: bool,
    pub slash_selected: usize,
    /// What `@` can name, since it was typed last.
    pub files: Vec<String>,
    pub quit_armed: Option<Instant>,
    pub regions: Regions,
    pub dragon: Dragon,
    /// Width of the composer text area at the last frame.
    pub composer_cols: usize,
    run_tools: u32,
    run_ended: bool,
    /// How the last run ended, until the person does something here.
    unseen: Option<Status>,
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
            theme: AUTO.to_owned(),
            memory: None,
            fleet: None,
            gate: None,
            mail: Vec::new(),
            mail_held: false,
            moved: fleet::Moves::default(),
            moved_since: fleet::Moves::default(),
            model,
            workspace,
            branch,
            session: None,
            sessions: Vec::new(),
            sessions_off,
            settings: Settings::default(),
            setting: Setting::UserNickname,
            skills: Vec::new(),
            hooks_file: String::new(),
            servers: Vec::new(),
            server: String::new(),
            approvals: VecDeque::new(),
            cards: PermissionCards::default(),
            auto_mode: false,
            mascot_color: MascotColor::default(),
            queue: Vec::new(),
            dragon: Dragon::default(),
            attachments: Vec::new(),
            thumbs: HashMap::new(),
            next_key: 0,
            overlay: None,
            scroll: 0,
            last_total: 0,
            reading: (0, None),
            rows_below: 0,
            hold_top: None,
            composer_drag: false,
            last_click: None,
            selection: None,
            screen_selection: None,
            selected: String::new(),
            toast: None,
            next_answer: false,
            answer_id: None,
            auto_approve: false,
            mode: None,
            effort: None,
            has_shell: false,
            can_steer: false,
            shell: None,
            shell_notes: Vec::new(),
            context_tokens: 0,
            context_size: None,
            session_tokens: 0,
            calls: Vec::new(),
            chart: None,
            since_open: Default::default(),
            history: None,
            plan: None,
            on_plan: Vec::new(),
            claude_names: HashMap::new(),
            named: None,
            run_usage: Usage::default(),
            run_from: 0,
            is_command: false,
            slash_selected: 0,
            files: Vec::new(),
            quit_armed: None,
            regions: Regions::default(),
            composer_cols: 60,
            run_tools: 0,
            run_ended: true,
            unseen: None,
        }
    }

    /// What this chat is doing, for the terminal to show.
    pub fn status(&self) -> Status {
        if let Some(asks) = self.approvals.front() {
            if let Some(question) = &asks.question {
                return Status::Asks(question.title.clone());
            }
            let (what, _) = title_and_kind(&asks.tool, &asks.input);
            return Status::Asks(format!("Allow {what}?"));
        }
        match &self.phase {
            Phase::Starting => Status::Working("Starting".into()),
            Phase::Running { .. } => {
                let command = self.shell.as_ref().and_then(|id| {
                    self.transcript.entries().rev().find_map(|e| match e {
                        Entry::Tool(t) if t.id == *id => t.input["command"].as_str(),
                        _ => None,
                    })
                });
                let asked = || {
                    self.transcript.entries().rev().find_map(|e| match e {
                        Entry::User(text) => Some(text.as_str()),
                        _ => None,
                    })
                };
                Status::Working(command.or_else(asked).unwrap_or_default().to_owned())
            }
            Phase::Unavailable(why) => Status::Failed(why.clone()),
            Phase::Ready => self.unseen.clone().unwrap_or(Status::Idle),
        }
    }

    /// The last run failed, and why.
    fn failed(&mut self, why: String) {
        self.unseen = Some(Status::Failed(why.clone()));
        self.notice(Level::Error, why);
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
        (self.mail, self.mail_held) = (Vec::new(), false);
        self.session = session;
        self.named = None;
        self.shell_notes.clear();
        self.context_tokens = 0;
        self.session_tokens = 0;
        self.since_open = Default::default();
        self.calls.clear();
        self.scroll = 0;
        self.selection = None;
    }

    /// Takes what was heard of the plan, unless something newer is known.
    pub fn set_plan(&mut self, limits: PlanLimits) {
        if self.plan.as_ref().is_none_or(|p| p.at_ms <= limits.at_ms) {
            self.plan = Some(limits);
        }
    }

    /// The limits of the plan while the model answers from it.
    pub fn plan_in_use(&self) -> Option<&PlanLimits> {
        let provider = self.model.split_once('/')?.0;
        let is_used = self.on_plan.iter().any(|name| name == provider);
        self.plan.as_ref().filter(|_| is_used)
    }

    /// The model as Claude Code names it, such as `Opus 5.6`.
    pub fn model_name(&self) -> Option<&str> {
        let (provider, model) = self.model.split_once('/')?;
        let models = &self.claude_names.get(provider)?.models;
        models.get(model).map(String::as_str)
    }

    /// That name, or the configured one without its provider.
    fn shown_model(&self) -> String {
        let name = self.model_name().map(str::to_owned);
        name.unwrap_or_else(|| short_model(&self.model))
    }

    /// The same with the plan it answers from: `Opus 5.6 · Claude Max`. What
    /// has no such name shows as configured.
    pub fn model_and_plan(&self) -> String {
        let model = self.model_name().unwrap_or(&self.model);
        let provider = self.model.split_once('/').map(|(provider, _)| provider);
        let names = provider.and_then(|provider| self.claude_names.get(provider));
        match names.and_then(|names| names.plan.as_ref()) {
            Some(plan) => format!("{model} · {plan}"),
            None => model.to_owned(),
        }
    }

    /// The name of the open conversation, once it has one.
    pub fn conversation(&self) -> Option<&str> {
        let stored = self.session.as_ref().map(|s| s.title.as_str());
        let name = stored.or(self.named.as_deref())?;
        Some(name).filter(|name| !name.trim().is_empty())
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
        // The name itself, those that begin like this, then those that have
        // it inside: `/mode` is not `/model`.
        let exact = all.iter().filter(|(name, _)| *name == t);
        let begin = all
            .iter()
            .filter(|(name, _)| *name != t && name.starts_with(t));
        let inside = |(name, _): &&(&str, &str)| !name.starts_with(t) && name.contains(&t[1..]);
        let found = exact.chain(begin).chain(all.iter().filter(inside));
        found.map(|&(name, help)| Command { name, help }).collect()
    }

    /// The files that fit the `@` at the cursor.
    pub fn file_matches(&self) -> Vec<&str> {
        match self.composer.mention() {
            Some((_, typed)) if !self.typed_shell() => files::matches(&self.files, typed),
            _ => Vec::new(),
        }
    }

    /// Writes the chosen file out. Whether there was one.
    fn complete_file(&mut self) -> bool {
        let found = self.file_matches();
        let chosen = found.get(self.slash_selected.min(found.len().saturating_sub(1)));
        let Some(name) = chosen.map(|path| files::mention(path)) else {
            return false;
        };
        let at = self.composer.mention().map_or(0, |(at, _)| at);
        self.composer.complete(at, &name);
        self.slash_selected = 0;
        true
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
            "/model" => self.shown_model(),
            "/mode" => self.mode.clone().unwrap_or_default(),
            "/effort" => self.effort.clone().unwrap_or_default(),
            "/auto" if self.auto_approve => "on".into(),
            "/auto" => "off".into(),
            "/usage" if self.session_tokens > 0 => tokens(self.session_tokens),
            "/exit" => "ctrl+d".into(),
            _ => String::new(),
        }
    }

    // ----- sending -----

    fn submit(&mut self) -> Vec<Effect> {
        let text = self.composer.text().trim().to_owned();
        if text.is_empty() {
            if !self.attachments.is_empty() {
                self.toast("write a message to send with the image");
                return Vec::new();
            }
            return self.read_mail(true);
        }
        if self.has_shell && text == "!" {
            self.toast("write a command after !");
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
                match self.can_steer {
                    true => self.give_waiting(),
                    false => Vec::new(),
                }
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
        let effects = self.give_waiting();
        if effects.is_empty() && self.queue.iter().any(|q| !q.now) {
            self.toast(match self.runs_shell() {
                true => "messages wait until your command ends",
                false => "your command waits until the answer ends",
            });
        }
        effects
    }

    /// Gives the running turn every waiting message that it can read.
    fn give_waiting(&mut self) -> Vec<Effect> {
        // No turn of the agent runs then.
        if self.runs_shell() {
            return Vec::new();
        }
        let has_shell = self.has_shell;
        let mut messages = Vec::new();
        for q in &mut self.queue {
            // The person's own command is not for the agent to read.
            let is_command = has_shell && q.text.starts_with('!');
            if !q.now && !is_command {
                q.now = true;
                messages.push((q.text.clone(), q.attachments.clone()));
            }
        }
        match messages.is_empty() {
            true => Vec::new(),
            false => vec![Effect::SendNow(messages)],
        }
    }

    /// Whether it can be one message with others. A command of the person
    /// and a skill have to stand at the start of their own.
    fn is_plain(&self, q: &Queued) -> bool {
        let first = q.text.split_whitespace().next().unwrap_or_default();
        let is_command = self.has_shell && first.starts_with('!');
        !is_command && !self.is_skill(first)
    }

    /// Takes the next waiting message for a new turn, with the plain ones
    /// right after it: one answer to all of them comes sooner than one each.
    fn next_waiting(&mut self) -> Option<Queued> {
        if self.queue.is_empty() {
            return None;
        }
        let mut next = self.queue.remove(0);
        while self.is_plain(&next) && self.queue.first().is_some_and(|q| self.is_plain(q)) {
            let more = self.queue.remove(0);
            next.text.push_str("\n\n");
            next.text.push_str(&more.text);
            next.attachments.extend(more.attachments);
        }
        Some(next)
    }

    /// The running turn has read this message.
    pub fn joined(&mut self, text: &str) {
        if let Some(at) = self.queue.iter().position(|q| q.now && q.text == text) {
            let read = self.queue.remove(at);
            self.show_message(read.text, &read.attachments);
        }
    }

    /// Shows what the person wrote, with its images.
    fn show_message(&mut self, text: String, attachments: &[Attachment]) {
        self.transcript.push(Entry::User(text));
        if attachments.is_empty() {
            return;
        }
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

    /// Whether the person's own command runs.
    pub fn runs_shell(&self) -> bool {
        self.shell.is_some()
    }

    /// The command in the input, when it starts with `!`.
    pub fn typed_shell(&self) -> bool {
        self.has_shell && self.composer.text().starts_with('!')
    }

    fn run_shell(&mut self, command: String) -> Vec<Effect> {
        let id = format!("shell-{}", self.new_key());
        let input = serde_json::json!({ "command": command });
        let mut tool = Tool::new(id.clone(), "shell".into(), input, ToolStatus::Running);
        tool.started = Some(Instant::now());
        self.begin_run(true);
        self.add_tool(tool);
        self.shell = Some(id.clone());
        vec![Effect::Shell(id, command)]
    }

    /// The person's command has ended.
    pub fn shell_ended(&mut self, id: &str, output: &[u8], exit: Exit) -> Vec<Effect> {
        let output = String::from_utf8_lossy(output).trim_end().to_owned();
        let failed = match &exit {
            Exit::Code(0) => None,
            Exit::Code(code) => Some(format!("exit code {code}")),
            Exit::Stopped => Some("stopped".to_owned()),
            Exit::NotStarted(why) => Some(format!("it did not start: {why}")),
        };
        let mut command = String::new();
        self.transcript.update_tool(id, |t| {
            command = t.input["command"].as_str().unwrap_or_default().to_owned();
            t.duration_ms = t.started.map(|s| s.elapsed().as_millis() as u64);
            t.live.clear();
            t.status = match failed {
                None => ToolStatus::Done,
                Some(_) => ToolStatus::Failed,
            };
            t.output = Some(output.clone()).filter(|output| !output.is_empty());
            t.error = failed.clone();
        });
        let mut note = output;
        if let Some(failed) = failed {
            note = format!("{note}\n[{failed}]").trim_start().to_owned();
        }
        self.shell_notes.push((command, note));
        self.shell = None;
        self.run_ended(None)
    }

    /// What the person ran since the last message, for the agent to read.
    pub fn take_shell_notes(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.shell_notes)
    }

    /// Whether a shell command of the turn runs.
    pub fn runs_command(&self) -> bool {
        self.running()
            && self.shell.is_none()
            && self.transcript.entries().any(|entry| match entry {
                Entry::Tool(tool) => tool.name == "shell" && tool.status == ToolStatus::Running,
                _ => false,
            })
    }

    fn start_run(&mut self, q: Queued) -> Vec<Effect> {
        let Queued {
            text, attachments, ..
        } = q;
        let command = text.strip_prefix('!').map(str::trim);
        if let Some(command) = command.filter(|_| self.has_shell) {
            // Images wait for the message that they belong to.
            self.attachments.splice(0..0, attachments);
            return self.run_shell(command.to_owned());
        }
        self.show_message(text.clone(), &attachments);
        self.transcript.push(Entry::Assistant {
            text: String::new(),
        });
        self.begin_run(false);
        vec![Effect::Send(text, attachments)]
    }

    fn begin_run(&mut self, is_command: bool) {
        if !is_command {
            // Every turn of the agent reads what waits.
            self.mail.clear();
            self.mail_held = false;
        }
        self.phase = Phase::Running {
            since: Instant::now(),
        };
        self.is_command = is_command;
        self.unseen = None;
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
            "/mode" => self.open_picker(PickerKind::Choice(MODE)),
            "/effort" => self.open_picker(PickerKind::Choice(EFFORT)),
            "/auto" => self.toggle_auto(),
            "/tools" => {
                let shows = self.transcript.fold_next().words();
                self.toast(format!("tool calls: {shows}"));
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
                vec![Effect::LoadUsage]
            }
            "/undo" | "/compact" | "/context" if self.running() => {
                self.toast("stop the running answer first (esc)");
                Vec::new()
            }
            "/compact" if self.transcript.is_empty() => {
                self.toast("there is no conversation to summarize yet");
                Vec::new()
            }
            "/compact" => {
                self.toast("summarizing the conversation…");
                vec![Effect::Compact]
            }
            "/context" => vec![Effect::Context],
            "/undo" => vec![Effect::Undo],
            "/reload" => self.reload(),
            "/mcp" => self.open_picker(PickerKind::Servers),
            "/skills" => self.open_picker(PickerKind::Skills),
            "/hooks" => self.open_picker(PickerKind::Hooks),
            "/allowed" => self.open_picker(PickerKind::Allowed),
            "/memory" => {
                self.memory = match self.memory {
                    Some(_) => None,
                    None => Some(Panel {
                        focused: true,
                        ..Panel::default()
                    }),
                };
                self.gate = None;
                self.close_fleet()
            }
            "/fleet" if self.fleet.is_some() => self.close_fleet(),
            "/fleet" => {
                (self.memory, self.gate) = (None, None);
                self.fleet = Some(fleet::Panel {
                    focused: true,
                    ..fleet::Panel::default()
                });
                vec![Effect::Fleet(Some(true))]
            }
            "/gate" if self.gate.is_some() => {
                self.gate = None;
                Vec::new()
            }
            "/gate" => {
                self.memory = None;
                self.gate = Some(gate::Panel {
                    focused: true,
                    ..gate::Panel::default()
                });
                let mut effects = self.close_fleet();
                effects.push(Effect::Gate(None));
                effects
            }
            "/theme" => self.open_picker(PickerKind::Theme),
            "/config" => self.open_picker(PickerKind::Config),
            "/exit" | "/quit" => vec![Effect::Quit],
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

    fn reload(&mut self) -> Vec<Effect> {
        match self.phase {
            Phase::Running { .. } => self.toast("stop the running answer first (esc)"),
            Phase::Starting => self.toast("still starting"),
            Phase::Ready | Phase::Unavailable(_) => return vec![Effect::Reload],
        }
        Vec::new()
    }

    /// The session goes on with what was read again; `changes` says what is
    /// different.
    pub fn reloaded(&mut self, changes: String) -> Vec<Effect> {
        match self.transcript.is_empty() {
            // Not in the place of the welcome.
            true => self.toast(changes),
            false => self.notice(Level::Info, changes),
        }
        let mut effects = Vec::new();
        if self.fleet.is_some() {
            effects.push(Effect::Fleet(Some(true)));
        }
        if self.gate.is_some() {
            effects.push(Effect::Gate(None));
        }
        effects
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
                let asks = a.always.is_none() || a.exact;
                if !asks {
                    effects.push(Effect::Answer(a.id, Answer::Allow));
                }
                asks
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
            PickerKind::Theme => {
                let auto = PickItem {
                    label: AUTO.to_owned(),
                    detail: "follows your terminal, light or dark".to_owned(),
                    value: AUTO.to_owned(),
                };
                let others = THEMES.iter().map(|theme| PickItem {
                    label: theme.name.to_owned(),
                    detail: if theme.dark { "dark" } else { "light" }.to_owned(),
                    value: theme.name.to_owned(),
                });
                picker.items = [auto].into_iter().chain(others).collect();
                let is_now = |item: &PickItem| item.value == self.theme;
                picker.selected = picker.items.iter().position(is_now).unwrap_or(0);
                picker.loading = false;
                self.overlay = Some(Overlay::Picker(picker));
                return Vec::new();
            }
            PickerKind::Hooks => Effect::Hooks,
            PickerKind::Allowed => Effect::Allowed(None),
            PickerKind::Models => Effect::LoadModels,
            PickerKind::Choice(option) => Effect::LoadChoices(option),
            PickerKind::Config => {
                picker.items = self.config_items();
                picker.selected = SETTINGS
                    .iter()
                    .position(|(setting, ..)| *setting == self.setting)
                    .unwrap_or(0);
                Effect::Settings
            }
            PickerKind::Setting if self.setting == Setting::Model => Effect::LoadModels,
            PickerKind::Setting if self.setting.is_listed() => {
                let ways = listed(self.setting);
                let now = self.settings.get(self.setting);
                let at = ways.iter().position(|(word, _)| Some(*word) == now);
                picker.selected = at.unwrap_or(0);
                let items = ways.into_iter().map(|(word, what)| PickItem {
                    label: word.to_owned(),
                    detail: what.to_owned(),
                    value: word.to_owned(),
                });
                picker.items = items.collect();
                picker.loading = false;
                self.overlay = Some(Overlay::Picker(picker));
                return Vec::new();
            }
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

    /// Whether a panel stands beside the conversation.
    pub fn has_panel(&self) -> bool {
        self.memory.is_some() || self.fleet.is_some() || self.gate.is_some()
    }

    /// Whether what is typed goes to the panel of `/memory`.
    pub fn in_memory(&self) -> bool {
        let focused = self.memory.as_ref().is_some_and(|panel| panel.focused);
        focused && self.overlay.is_none() && self.approvals.is_empty()
    }

    pub fn recalled(&mut self, query: &str, answer: Result<String, String>) {
        // An answer to what was typed before says nothing now.
        if let Some(panel) = self.memory.as_mut().filter(|p| p.query.trim() == query) {
            panel.found = Some(answer.map(|answer| memory::recalled(&answer)));
        }
    }

    fn search_memory(&mut self) -> Vec<Effect> {
        let Some(panel) = &mut self.memory else {
            return Vec::new();
        };
        (panel.selected, panel.open, panel.found) = (0, None, None);
        match panel.query.trim() {
            "" => Vec::new(),
            query => vec![Effect::Recall(query.to_owned())],
        }
    }

    fn move_in_memory(&mut self, by: isize) {
        let Some(panel) = &mut self.memory else {
            return;
        };
        let groups = panel.groups(&self.transcript);
        let count: usize = groups.iter().map(|group| group.memories.len()).sum();
        match &mut panel.open {
            Some((_, row)) => *row = row.saturating_add_signed(by),
            None => {
                let to = panel.selected.saturating_add_signed(by);
                panel.selected = to.min(count.saturating_sub(1));
            }
        }
    }

    fn open_memory(&mut self) {
        if let Some(panel) = &mut self.memory {
            let chosen = panel.at(&self.transcript, panel.selected);
            panel.open = chosen.map(|memory| (memory, 0));
        }
    }

    /// A key while the panel has the keys. `None`: it is not for it.
    fn memory_key(&mut self, key: KeyEvent) -> Option<Vec<Effect>> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let panel = self.memory.as_mut()?;
        match key.code {
            KeyCode::Esc if panel.open.is_some() => panel.open = None,
            KeyCode::Esc if !panel.query.is_empty() => {
                panel.query.clear();
                return Some(self.search_memory());
            }
            KeyCode::Esc => self.memory = None,
            KeyCode::Tab => panel.focused = false,
            KeyCode::Enter if panel.open.is_some() => panel.open = None,
            KeyCode::Enter => self.open_memory(),
            KeyCode::Up => self.move_in_memory(-1),
            KeyCode::Down => self.move_in_memory(1),
            KeyCode::PageUp => self.move_in_memory(-10),
            KeyCode::PageDown => self.move_in_memory(10),
            KeyCode::Backspace => {
                panel.query.pop();
                return Some(self.search_memory());
            }
            KeyCode::Char('u') if ctrl => {
                panel.query.clear();
                return Some(self.search_memory());
            }
            KeyCode::Char(c) if !ctrl => {
                panel.query.push(c);
                return Some(self.search_memory());
            }
            _ => return None,
        }
        Some(Vec::new())
    }

    /// Whether what is typed goes to the panel of `/fleet`.
    pub fn in_fleet(&self) -> bool {
        let focused = self.fleet.as_ref().is_some_and(|panel| panel.focused);
        focused && self.overlay.is_none() && self.approvals.is_empty()
    }

    fn close_fleet(&mut self) -> Vec<Effect> {
        match self.fleet.take() {
            Some(_) => vec![Effect::Fleet(Some(false))],
            None => Vec::new(),
        }
    }

    /// The other agents as they are now.
    pub fn set_fleet(&mut self, me: Option<String>, agents: Result<Vec<fleet::Agent>, String>) {
        let Some(panel) = &mut self.fleet else { return };
        // The chosen one stays chosen when others come before it.
        let chosen = panel.chosen(&self.transcript);
        panel.me = me.or(panel.me.take());
        // What is known stays when one look at it fails.
        if agents.is_ok() || !matches!(panel.agents, Some(Ok(_))) {
            panel.agents = Some(agents);
        }
        let listed = panel.listed(&self.transcript);
        let again = listed.iter().position(|a| Some(&a.name) == chosen.as_ref());
        let last = listed.len().saturating_sub(1);
        panel.selected = again.unwrap_or(panel.selected.min(last));
    }

    fn move_in_fleet(&mut self, by: isize) {
        let Some(panel) = &mut self.fleet else { return };
        match &mut panel.open {
            // At the end it stays there when more is written.
            Some((_, row)) => {
                let to = row.unwrap_or(panel.end).saturating_add_signed(by);
                *row = Some(to).filter(|to| *to < panel.end);
            }
            None => {
                let last = panel.listed(&self.transcript).len().saturating_sub(1);
                panel.selected = panel.selected.saturating_add_signed(by).min(last);
            }
        }
    }

    fn open_agent(&mut self) {
        let Some(panel) = &mut self.fleet else { return };
        if let Some(name) = panel.chosen(&self.transcript) {
            panel.open = Some((name, None));
            panel.typed.clear();
        }
    }

    /// A key while the panel has the keys. `None`: it is not for it.
    fn fleet_key(&mut self, key: KeyEvent) -> Option<Vec<Effect>> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let panel = self.fleet.as_mut()?;
        match key.code {
            KeyCode::Esc if !panel.typed.is_empty() => panel.typed.clear(),
            KeyCode::Esc if panel.open.is_some() => panel.open = None,
            KeyCode::Esc => return Some(self.close_fleet()),
            KeyCode::Tab => panel.focused = false,
            KeyCode::Enter => match &mut panel.open {
                None => self.open_agent(),
                Some((name, row)) if !panel.typed.trim().is_empty() => {
                    *row = None;
                    let text = std::mem::take(&mut panel.typed).trim().to_owned();
                    return Some(vec![Effect::WriteTo(name.clone(), text)]);
                }
                Some(_) => {}
            },
            KeyCode::Up => self.move_in_fleet(-1),
            KeyCode::Down => self.move_in_fleet(1),
            KeyCode::PageUp => self.move_in_fleet(-10),
            KeyCode::PageDown => self.move_in_fleet(10),
            KeyCode::Backspace => {
                panel.typed.pop();
            }
            KeyCode::Char('u') if ctrl => panel.typed.clear(),
            KeyCode::Char(c) if !ctrl => {
                panel.typed.push(c);
                if panel.open.is_none() {
                    panel.selected = 0;
                }
            }
            _ => return None,
        }
        Some(Vec::new())
    }

    /// Whether keys go to the panel of `/gate`.
    pub fn in_gate(&self) -> bool {
        let focused = self.gate.as_ref().is_some_and(|panel| panel.focused);
        focused && self.overlay.is_none() && self.approvals.is_empty()
    }

    /// The connections behind the gateway as they are now.
    pub fn set_gate(&mut self, seen: Result<gate::Seen, String>) {
        let why = self.gate.as_mut().and_then(|panel| panel.take(seen));
        if let Some(why) = why {
            self.toast(why);
        }
    }

    /// Looks again while the panel shows, when something may have changed.
    pub fn look_at_gate(&mut self) -> Vec<Effect> {
        match &self.gate {
            Some(panel) if panel.doing.is_none() => vec![Effect::Gate(None)],
            _ => Vec::new(),
        }
    }

    fn move_in_gate(&mut self, by: isize) {
        if let Some(panel) = &mut self.gate {
            let last = panel.listed().len().saturating_sub(1);
            panel.selected = panel.selected.saturating_add_signed(by).min(last);
        }
    }

    /// Does this with the chosen connection, one thing at a time.
    fn do_at_gate(&mut self, action: fn(&gate::Panel) -> Option<&'static str>) -> Vec<Effect> {
        let Some(panel) = self.gate.as_mut().filter(|p| p.doing.is_none()) else {
            return Vec::new();
        };
        let slug = panel.chosen().map(|connection| connection.slug.clone());
        panel.doing = action(panel).zip(slug);
        let doing = panel.doing.clone();
        doing
            .map(|doing| Effect::Gate(Some(doing)))
            .into_iter()
            .collect()
    }

    /// A key while the panel has the keys. `None`: it is not for it.
    fn gate_key(&mut self, key: KeyEvent) -> Option<Vec<Effect>> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.gate = None,
            KeyCode::Tab => self.gate.as_mut()?.focused = false,
            KeyCode::Enter => return Some(self.do_at_gate(gate::Panel::enter)),
            KeyCode::Char(' ') => return Some(self.do_at_gate(gate::Panel::space)),
            KeyCode::Up => self.move_in_gate(-1),
            KeyCode::Down => self.move_in_gate(1),
            KeyCode::PageUp => self.move_in_gate(-10),
            KeyCode::PageDown => self.move_in_gate(10),
            // Nothing is typed here, so this is for the message.
            KeyCode::Char(_) if !ctrl => {
                self.gate.as_mut()?.focused = false;
                return None;
            }
            _ => return None,
        }
        Some(Vec::new())
    }

    /// The message to an agent went out, or why it did not.
    pub fn written(&mut self, to: String, text: String, sent: Result<(), String>) {
        match sent {
            Ok(()) => self.transcript.push(Entry::Mail(fleet::Mail {
                with: to,
                kind: fleet::SENT.into(),
                id: String::new(),
                text,
            })),
            Err(why) => {
                self.toast(format!("not sent to {to}: {why}"));
                // Nothing that was written gets lost.
                if let Some(panel) = &mut self.fleet {
                    let same = panel.open.as_ref().is_some_and(|(name, _)| *name == to);
                    if same && panel.typed.is_empty() {
                        panel.typed = text;
                    }
                }
            }
        }
    }

    /// Says who came and who is gone, on one line that is kept up to date.
    pub fn agents_moved(&mut self, joined: Vec<String>, left: Vec<String>) -> Vec<Effect> {
        self.moved_since.add(joined, left);
        if !self.running() {
            self.say_moved();
        }
        if self.fleet.is_some() {
            return vec![Effect::Fleet(None)];
        }
        Vec::new()
    }

    fn say_moved(&mut self) {
        let since = std::mem::take(&mut self.moved_since);
        if since == fleet::Moves::default() {
            return;
        }
        if self.transcript.is_empty() {
            // Not in the place of the welcome.
            return self.toast(since.words());
        }
        let before = self.moved.words();
        let goes_on =
            matches!(self.transcript.last(), Some(Entry::Notice { text, .. }) if *text == before);
        if !goes_on {
            self.moved = fleet::Moves::default();
        }
        let fleet::Moves { joined, left } = since;
        self.moved.add(joined, left);
        let words = self.moved.words();
        if goes_on {
            self.transcript.update_last(|entry| {
                if let Entry::Notice { text, .. } = entry {
                    *text = words;
                }
            });
        } else {
            self.notice(Level::Info, words);
        }
    }

    /// Messages of these agents wait for a turn that reads them. When they
    /// are `held`, only the person lets it start.
    pub fn mail_waits(&mut self, from: Vec<String>, held: bool) -> Vec<Effect> {
        let held = held && !from.is_empty();
        if held && !self.mail_held {
            let who = from.last().cloned().unwrap_or_default();
            self.notice(
                Level::Warn,
                format!(
                    "The agent read {} messages of other agents in a row without one from you, \
                     so it stops here. {who} still waits: press enter with nothing typed to let \
                     them go on, or write something.",
                    crate::acp::mail::MOST_IN_A_ROW,
                ),
            );
        }
        (self.mail, self.mail_held) = (from, held);
        let mut effects = self.read_mail(false);
        if self.fleet.is_some() {
            effects.push(Effect::Fleet(None));
        }
        effects
    }

    /// Starts a turn for what other agents wrote, when nothing else is on.
    fn read_mail(&mut self, go_on: bool) -> Vec<Effect> {
        let free = matches!(self.phase, Phase::Ready) && self.queue.is_empty();
        if !free || self.mail.is_empty() || (self.mail_held && !go_on) {
            return Vec::new();
        }
        self.begin_run(false);
        vec![Effect::ReadMail(go_on)]
    }

    /// Shows the theme of the row the list is at.
    fn preview_theme(&self) -> Vec<Effect> {
        let Some(Overlay::Picker(p)) = &self.overlay else {
            return Vec::new();
        };
        let at = p
            .visible()
            .get(p.selected)
            .map(|&i| p.items[i].value.clone());
        let at = at.filter(|_| p.kind == PickerKind::Theme);
        at.map(Effect::Theme).into_iter().collect()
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

    /// The color of the dragon now: in the list of colors, the one of the row
    /// the person is on.
    pub fn shown_mascot(&self) -> MascotColor {
        let Some(Overlay::Picker(p)) = &self.overlay else {
            return self.mascot_color;
        };
        if p.kind != PickerKind::Setting || self.setting != Setting::MascotColor {
            return self.mascot_color;
        }
        let row = p.visible().get(p.selected).map(|&i| &p.items[i].value);
        row.and_then(|name| MascotColor::named(name))
            .unwrap_or(self.mascot_color)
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
            return self.open_picker(match setting {
                Setting::Theme => PickerKind::Theme,
                _ => PickerKind::Setting,
            });
        }
        let value = match self.setting {
            // A typed `provider/model` not in the list is used as is.
            Setting::Model => match chosen.or_else(|| typed.contains('/').then_some(typed)) {
                Some(model) => Some(model),
                None => return Vec::new(),
            },
            Setting::ToolCalls => {
                let all = ToolCallView::ALL.into_iter();
                let mut chosen = all.filter(|view| Some(view.as_str()) == chosen.as_deref());
                let Some(view) = chosen.next() else {
                    return Vec::new();
                };
                self.transcript.fold_all(view.into());
                Some(view.as_str().to_owned())
            }
            Setting::Permissions => match chosen {
                Some(mode) => Some(mode),
                None => return Vec::new(),
            },
            Setting::PermissionCards => {
                let all = PermissionCards::ALL.into_iter();
                let mut chosen = all.filter(|cards| Some(cards.as_str()) == chosen.as_deref());
                let Some(cards) = chosen.next() else {
                    return Vec::new();
                };
                self.cards = cards;
                Some(cards.as_str().to_owned())
            }
            Setting::MascotColor => {
                let Some(color) = chosen.as_deref().and_then(MascotColor::named) else {
                    return Vec::new();
                };
                self.mascot_color = color;
                self.dragon.wake();
                Some(color.as_str().to_owned())
            }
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
                    _ if server.needs_sign_in => "needs a sign-in".to_owned(),
                    _ => server.state.clone(),
                };
                let from = if server.of_extension {
                    "extension · "
                } else {
                    ""
                };
                item(&server.name, format!("{from}{state}"), &server.name)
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
        if server.on && server.needs_sign_in {
            items.insert(0, item("Sign in", "opens your browser".into(), SIGN_IN));
        }
        let first_line = |text: &str| text.trim().lines().next().unwrap_or_default().to_owned();
        let tools = server.tools.iter();
        items.extend(tools.map(|(name, about)| item(name, first_line(about), "")));
        items
    }

    /// The servers as they are now; an open list of them follows.
    pub fn set_hooks(&mut self, hooks: Vec<HookInfo>) {
        if let Some(hook) = hooks.first() {
            self.hooks_file = super::home_relative(std::path::Path::new(&hook.from));
        }
        let Some(Overlay::Picker(p)) = &mut self.overlay else {
            return;
        };
        if p.kind == PickerKind::Hooks {
            let items = hooks.into_iter().map(|hook| PickItem {
                label: format!("{} {}", hook.event, hook.matcher).trim().to_owned(),
                detail: hook.command.replace('\n', " "),
                value: String::new(),
            });
            p.items = items.collect();
            p.loading = false;
        }
    }

    /// What is always allowed in this project, by its keys.
    pub fn set_allowed(&mut self, keys: impl IntoIterator<Item = String>) {
        let Some(Overlay::Picker(p)) = &mut self.overlay else {
            return;
        };
        if p.kind == PickerKind::Allowed {
            let items = keys.into_iter().map(|key| PickItem {
                label: crate::allowed::words(&key).replace('\n', " "),
                detail: String::new(),
                value: key,
            });
            p.items = items.collect();
            p.loading = false;
            p.selected = p.selected.min(p.visible().len().saturating_sub(1));
        }
    }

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
            SIGN_IN => {
                let name = self.server.clone();
                if let Some(server) = self.servers.iter_mut().find(|s| s.name == name) {
                    server.needs_sign_in = false;
                    server.state = "waiting for your browser…".into();
                }
                self.toast(format!("sign in to {name} in your browser"));
                // The list tells when it is connected.
                self.overlay = Some(Overlay::Picker(Picker {
                    kind: PickerKind::Servers,
                    query: String::new(),
                    items: self.server_items(PickerKind::Servers),
                    selected: 0,
                    loading: false,
                }));
                return vec![Effect::SignIn(name)];
            }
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

    /// The choices for the option that is open; `now` is the value it has.
    pub fn set_choices(&mut self, choices: Vec<Choice>, now: Option<&str>) {
        let Some(Overlay::Picker(p)) = &mut self.overlay else {
            return;
        };
        if choices.is_empty() {
            self.overlay = None;
            self.toast("this agent has nothing to choose here");
            return;
        }
        let at = choices.iter().position(|c| Some(c.value.as_str()) == now);
        p.selected = at.unwrap_or(0);
        p.items = choices
            .into_iter()
            .enumerate()
            .map(|(i, choice)| PickItem {
                label: choice.name,
                detail: match Some(i) == at {
                    true => format!("{} (now)", choice.about),
                    false => choice.about,
                },
                value: choice.value,
            })
            .collect();
        p.loading = false;
    }

    /// The agent works like this from now on.
    pub fn chosen(&mut self, option: &str, choice: &Choice) {
        match option {
            MODE => self.mode = Some(choice.name.clone()),
            _ => self.effort = Some(choice.name.clone()),
        }
        self.toast(match choice.about.is_empty() {
            true => choice.name.clone(),
            false => format!("{}: {}", choice.name, choice.about),
        });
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
        if kind == PickerKind::Allowed {
            // The list stays, without the one that is taken back.
            return chosen
                .map(|key| Effect::Allowed(Some(key)))
                .into_iter()
                .collect();
        }
        self.overlay = None;
        match kind {
            PickerKind::Config | PickerKind::Setting => Vec::new(),
            PickerKind::Theme => match chosen {
                Some(name) if name != self.theme => {
                    self.theme = name.clone();
                    let kept = Some(name.clone()).filter(|name| name != AUTO);
                    vec![
                        Effect::Theme(name),
                        Effect::SaveSetting(Setting::Theme, kept),
                    ]
                }
                _ => vec![Effect::Theme(self.theme.clone())],
            },
            PickerKind::Choice(option) => {
                let effect = chosen.map(|value| Effect::Choose(option, value));
                effect.into_iter().collect()
            }
            // The list of hooks is only to look at.
            PickerKind::Servers | PickerKind::Server | PickerKind::Hooks | PickerKind::Allowed => {
                Vec::new()
            }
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
                    // Another agent wrote while the list was open.
                    Some(_) if self.running() => {
                        self.toast("stop the running answer before switching models");
                        Vec::new()
                    }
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
                if let Some(next) = self.next_waiting() {
                    return self.start_run(next);
                }
            }
            Err(why) => self.phase = Phase::Unavailable(why),
        }
        self.read_mail(false)
    }

    pub fn session_created(&mut self, summary: SessionSummary) {
        self.session = Some(summary.clone());
        if !self.sessions.iter().any(|s| s.id == summary.id) {
            self.sessions.insert(0, summary);
        }
    }

    pub fn on_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TurnStarted { .. } => self.next_answer = true,
            AgentEvent::ModelResponseChunk { text } => {
                let next = std::mem::take(&mut self.next_answer);
                let appended = self.transcript.update_last(|e| match e {
                    Entry::Assistant { text: t, .. } => {
                        if next && !t.is_empty() {
                            t.push_str("\n\n");
                        }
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
            AgentEvent::ModelThinkingChunk { text } => {
                let last = self.transcript.last();
                if matches!(last, Some(Entry::Thinking { took: None, .. })) {
                    self.transcript.update_last(|e| {
                        if let Entry::Thinking { text: t, .. } = e {
                            t.push_str(&text);
                        }
                    });
                } else if !text.trim().is_empty() {
                    self.transcript.push(Entry::Thinking {
                        text,
                        since: Instant::now(),
                        took: None,
                        open: self.transcript.fold == Fold::Full,
                    });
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
            // Auto mode may answer it: only a card is for the person. That
            // can come before this event or after it.
            AgentEvent::ToolApprovalRequested { .. } => self.mark_what_waits(),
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
            AgentEvent::AutomaticCall {
                call_id,
                tool,
                about,
                input,
                outcome,
            } => self.automatic(call_id, tool, about, input, outcome),
            AgentEvent::Hook(note) if note.kind == HookNoteKind::Terminal => {
                super::status::pass(&note.text);
            }
            AgentEvent::Hook(note) => {
                let (title, is_warning) = crate::hooked::words(&note);
                let level = if is_warning { Level::Warn } else { Level::Info };
                self.notice(level, format!("{title}: {}", note.text));
            }
            AgentEvent::TurnCompleted { usage, .. } => {
                // The event carries the sum of the run up to here.
                let before = std::mem::replace(&mut self.run_usage, usage);
                let call = usage.since(&before);
                self.used(call.total(), None);
                self.since_open.add_call(&call);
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
                self.failed(humanize_error(&error));
                self.run_ended = true;
            }
            AgentEvent::RunCancelled { .. } => self.run_cancelled(),
            _ => {}
        }
    }

    /// A call that an extension makes by itself: a row like that of a tool.
    fn automatic(
        &mut self,
        id: String,
        name: String,
        about: String,
        input: serde_json::Value,
        outcome: Option<AutomaticOutcome>,
    ) {
        let title = Some(crate::chat_text::automatic(&about, outcome.as_ref()));
        let Some(outcome) = outcome else {
            let mut tool = Tool::new(id, name, input, ToolStatus::Running);
            tool.started = Some(Instant::now());
            tool.title = title;
            return self.add_tool(tool);
        };
        self.transcript.update_tool(&id, |t| {
            t.duration_ms = t.started.map(|s| s.elapsed().as_millis() as u64);
            t.title = title;
            t.status = ToolStatus::Done;
            match outcome {
                AutomaticOutcome::Clean => {}
                AutomaticOutcome::Said { text, problem } => {
                    t.output = Some(text);
                    t.problem = problem;
                }
                AutomaticOutcome::Failed { why } => {
                    t.status = ToolStatus::Failed;
                    t.error = Some(why);
                }
            }
        });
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
        let mut who = vec![self.shown_model(), secs];
        who.splice(0..0, self.transcript.agent.clone());
        who.retain(|word| !word.is_empty());
        let said = self.transcript.entries().rev().find_map(|e| match e {
            Entry::Assistant { text } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        });
        self.unseen = Some(Status::Done(said.unwrap_or_default()));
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
            // The hook has said why.
            BLOCKED => {
                self.run_ended = true;
                return;
            }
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
        let why = format!("the agent stopped: {why}");
        self.unseen = Some(Status::Failed(why.clone()));
        self.notice(Level::Warn, why);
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
        self.transcript.end_thinking();
        if let Some(e) = error {
            if !self.run_ended {
                self.failed(humanize_error(&e));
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
        self.say_moved();
        // What it did not read in time starts the next turn.
        for q in &mut self.queue {
            q.now = false;
        }
        // It may have called tools of the gateway.
        let mut effects = self.look_at_gate();
        if matches!(self.overlay, Some(Overlay::Usage)) {
            effects.push(Effect::LoadUsage);
        }
        effects.extend(match self.next_waiting() {
            None => self.read_mail(false),
            Some(next) => self.start_run(next),
        });
        effects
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
            let is_result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
            let has_results = m.content.iter().any(is_result);
            for b in &m.content {
                match (m.role, b) {
                    (Role::User, ContentBlock::Text { text }) => {
                        for letter in crate::acp::content::letters(text) {
                            self.transcript.push(Entry::Mail((&letter).into()));
                        }
                        let text = crate::acp::content::persons_text(text, has_results);
                        let Some(text) = text else { continue };
                        self.transcript.push(Entry::User(text.to_owned()));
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
        if self.auto_approve && approval.always.is_some() && !approval.exact {
            return vec![Effect::Answer(approval.id, Answer::Allow)];
        }
        self.approvals.push_back(approval);
        self.mark_what_waits();
        self.scroll = 0;
        Vec::new()
    }

    /// Shows which calls wait for the person: those with a card.
    fn mark_what_waits(&mut self) {
        let has_card = |t: &Tool| {
            let mut cards = self.approvals.iter();
            cards.any(|card| card.tool == t.name && card.input == t.input)
        };
        let waits = |entry: &Entry| match entry {
            Entry::Tool(t) if t.status == ToolStatus::Requested && has_card(t) => {
                Some(t.id.clone())
            }
            _ => None,
        };
        let ids: Vec<String> = self.transcript.entries().filter_map(waits).collect();
        for id in ids {
            self.transcript
                .update_tool(&id, |t| t.status = ToolStatus::Approval);
        }
    }

    fn answer(&mut self, answer: Answer) -> Vec<Effect> {
        if answer == Answer::Always && self.approvals.front().is_some_and(|a| a.always.is_none()) {
            self.toast("this call can only be allowed once: y allow · n deny");
            return Vec::new();
        }
        match self.approvals.pop_front() {
            Some(a) => self.settle(a, answer),
            None => Vec::new(),
        }
    }

    /// A hook answered this card, which may not be the one that shows. Nothing
    /// happens when the person was first.
    pub fn decided(&mut self, id: u64, answer: Answer) -> Vec<Effect> {
        let at = self.approvals.iter().position(|a| a.id == id);
        match at.and_then(|at| self.approvals.remove(at)) {
            Some(a) => self.settle(a, answer),
            None => Vec::new(),
        }
    }

    /// Answers a card that is gone from the screen.
    fn settle(&mut self, a: PendingApproval, answer: Answer) -> Vec<Effect> {
        // The plan was read further up; what follows is at the end.
        if a.question.is_some() {
            self.scroll = 0;
        }
        if let (Answer::Always, Some(covers)) = (&answer, &a.always) {
            self.toast(format!(
                "always allowed in this project: {covers} · /allowed takes it back"
            ));
        }
        match answer {
            // The words first, so that the turn has them when it goes on.
            Answer::Say(text) if a.question.is_none() => {
                let mut effects = self.tell(text);
                effects.push(Effect::Answer(a.id, Answer::Deny));
                effects
            }
            answer => vec![Effect::Answer(a.id, answer)],
        }
    }

    /// Takes a row of the card: its answer, or the row itself when that
    /// takes words.
    fn press(&mut self, answer: Answer) -> Vec<Effect> {
        if !matches!(answer, Answer::Say(_)) {
            return self.answer(answer);
        }
        if let Some(asks) = self.approvals.front_mut() {
            let mut rows = asks.rows().into_iter();
            asks.draft.at = rows.position(|(row, _)| row == answer).unwrap_or(0);
        }
        Vec::new()
    }

    /// A key while a card with one answer per row shows.
    fn card_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(asks) = self.approvals.front_mut() else {
            return Vec::new();
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let is_question = asks.question.is_some();
        let is_typing = asks.is_typing();
        let rows = asks.rows();
        let last = rows.len() - 1;
        let draft = &mut asks.draft;
        match key.code {
            KeyCode::Esc => return self.answer(Answer::Deny),
            KeyCode::Up => draft.at = draft.at.checked_sub(1).unwrap_or(last),
            KeyCode::Down | KeyCode::Tab => draft.at = (draft.at + 1) % rows.len(),
            KeyCode::PageUp => self.scroll += 10,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::BackTab if !is_question => return self.next_mode(),
            KeyCode::Enter if is_typing => {
                let text = draft.text.trim().to_owned();
                return match (text.is_empty(), is_question) {
                    (false, _) => self.answer(Answer::Say(text)),
                    (true, false) => self.answer(Answer::Deny),
                    (true, true) => {
                        self.toast("type an answer first, or press esc to leave it");
                        Vec::new()
                    }
                };
            }
            KeyCode::Enter => {
                let (answer, _) = rows[draft.at].clone();
                return self.press(answer);
            }
            KeyCode::Backspace if is_typing => {
                draft.text.pop();
            }
            KeyCode::Char('u') if ctrl && is_typing => draft.text.clear(),
            KeyCode::Char('w') if ctrl && is_typing => {
                let rest = draft.text.trim_end();
                let end = rest.rfind(' ').map_or(0, |at| at + 1);
                draft.text.truncate(end);
            }
            KeyCode::Char(c) if is_typing && !ctrl => draft.text.push(c),
            // The last row of a question goes by esc.
            KeyCode::Char(c @ '1'..='9')
                if !ctrl && (c as usize - '1' as usize) < rows.len() - usize::from(is_question) =>
            {
                return self.press(rows[c as usize - '1' as usize].0.clone());
            }
            _ => {
                let no = if is_question { "leave it" } else { "deny" };
                self.toast(format!("choose with ↑ ↓ and enter, or esc to {no}"));
            }
        }
        Vec::new()
    }

    /// Whether the card that shows has one answer per row.
    pub fn is_list(&self) -> bool {
        let asks = self.approvals.front();
        asks.is_some_and(|a| a.question.is_some() || self.cards == PermissionCards::List)
    }

    /// Sends `text` into the running turn.
    fn tell(&mut self, text: String) -> Vec<Effect> {
        self.queue.push(Queued {
            text: text.clone(),
            attachments: Vec::new(),
            now: true,
        });
        vec![Effect::SendNow(vec![(text, Vec::new())])]
    }

    // ----- keys -----

    pub fn on_paste(&mut self, text: &str) -> Vec<Effect> {
        self.unseen = None;
        if self.in_memory() {
            if let Some(panel) = &mut self.memory {
                panel.query.push_str(text.lines().next().unwrap_or(""));
            }
            return self.search_memory();
        }
        if self.in_fleet() {
            if let Some(panel) = &mut self.fleet {
                panel
                    .typed
                    .push_str(&text.lines().collect::<Vec<_>>().join(" "));
            }
            return Vec::new();
        }
        if self.overlay.is_none() && self.approvals.is_empty() {
            self.composer.insert(text);
        } else if let Some(Overlay::Picker(p)) = &mut self.overlay {
            p.query.push_str(text.lines().next().unwrap_or(""));
            p.selected = 0;
        } else if self.is_list() {
            let typing = self.approvals.front_mut().filter(|asks| asks.is_typing());
            if let Some(asks) = typing {
                let text = text.lines().collect::<Vec<_>>().join(" ");
                asks.draft.text.push_str(&text);
            }
        }
        Vec::new()
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        self.unseen = None;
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
            if let Some(asks) = self.approvals.front_mut() {
                if asks.is_typing() && !asks.draft.text.is_empty() {
                    asks.draft.text.clear();
                    return Vec::new();
                }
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
                        KeyCode::Esc if p.kind == PickerKind::Theme => {
                            self.overlay = None;
                            return vec![Effect::Theme(self.theme.clone())];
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
                    self.preview_theme()
                }
            };
        }

        if self.is_list() {
            return self.card_key(key);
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

        if self.in_memory() {
            if let Some(effects) = self.memory_key(key) {
                return effects;
            }
        }
        if self.in_fleet() {
            if let Some(effects) = self.fleet_key(key) {
                return effects;
            }
        }
        if self.in_gate() {
            if let Some(effects) = self.gate_key(key) {
                return effects;
            }
        }

        let slash = self.slash_matches();
        let slash: Vec<String> = slash.into_iter().map(|c| c.name.to_owned()).collect();
        // Rows of the list over the input, of commands or of files.
        let listed = slash.len() + self.file_matches().len();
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
                if self.complete_file() {
                    return Vec::new();
                }
                return self.submit();
            }
            KeyCode::Tab if listed > 0 && slash.is_empty() => {
                self.complete_file();
            }
            KeyCode::Tab if !slash.is_empty() => {
                self.composer
                    .set(&slash[self.slash_selected.min(slash.len() - 1)]);
                self.slash_selected = 0;
            }
            KeyCode::Tab if self.has_panel() => {
                if let Some(panel) = &mut self.gate {
                    panel.focused = true;
                }
                if let Some(panel) = &mut self.memory {
                    panel.focused = true;
                }
                if let Some(panel) = &mut self.fleet {
                    panel.focused = true;
                }
            }
            KeyCode::Up if listed > 0 => {
                self.slash_selected = self.slash_selected.saturating_sub(1);
            }
            KeyCode::Down if listed > 0 => {
                self.slash_selected = (self.slash_selected + 1).min(listed - 1);
            }
            KeyCode::Esc => {
                if slash.is_empty() && listed > 0 {
                    // The list stays away until the next `@`.
                    self.files.clear();
                } else if !slash.is_empty() {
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
                if c == '@' {
                    return vec![Effect::LoadFiles];
                }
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
        match self.shell {
            Some(_) => vec![Effect::StopShell],
            None => vec![Effect::Cancel],
        }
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

    /// The link under the mouse.
    fn link_at(&self, m: &MouseEvent) -> Option<String> {
        links::address(*self.regions.links.get(&(m.column, m.row))?)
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
        // A pointer that only passes over is no sign of a reader.
        if m.kind != MouseEventKind::Moved {
            self.unseen = None;
        }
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
                    return (self.preview_theme(), false);
                } else if let Some(Overlay::Help(row)) = &mut self.overlay {
                    *row = if up { row.saturating_sub(1) } else { *row + 1 };
                } else if self.regions.memory.is_some_and(hit) {
                    self.move_in_memory(if up { -1 } else { 1 });
                    self.move_in_fleet(if up { -1 } else { 1 });
                    self.move_in_gate(if up { -1 } else { 1 });
                } else if self.regions.commands.is_some_and(|(r, _)| hit(r)) {
                    let listed = self.slash_matches().len() + self.file_matches().len();
                    let last = listed.saturating_sub(1);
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
                        let is_theme = p.kind == PickerKind::Theme;
                        self.overlay = None;
                        let back = is_theme.then(|| Effect::Theme(self.theme.clone()));
                        return (back.into_iter().collect(), false);
                    }
                    return (self.preview_theme(), false);
                }
                if matches!(self.overlay, Some(Overlay::Help(_) | Overlay::Usage)) {
                    self.overlay = None;
                    return (Vec::new(), false);
                }
                let here = self.regions.memory.is_some_and(hit);
                let row = self.regions.memories.iter().find(|(r, _)| hit(*r));
                let row = row.filter(|_| here).map(|(_, place)| *place);
                let press = |focused: &mut bool, selected: &mut usize, pressed: &mut bool| {
                    let had_keys = std::mem::replace(focused, here);
                    if let Some(place) = row {
                        *pressed = had_keys && *selected == place;
                        *selected = place;
                    }
                };
                if let Some(p) = &mut self.memory {
                    press(&mut p.focused, &mut p.selected, &mut p.pressed);
                }
                if let Some(p) = &mut self.fleet {
                    press(&mut p.focused, &mut p.selected, &mut p.pressed);
                }
                if let Some(p) = &mut self.gate {
                    press(&mut p.focused, &mut p.selected, &mut p.pressed);
                }
                if let Some((_, first)) = self.regions.commands.filter(|(r, _)| hit(*r)) {
                    let at =
                        first + (m.row - self.regions.commands.map_or(0, |(r, _)| r.y)) as usize;
                    self.slash_selected = at;
                    if self.complete_file() {
                        return (Vec::new(), false);
                    }
                    return (self.submit(), false);
                }
                if self.regions.dragon.is_some_and(hit) {
                    self.dragon.wake();
                }
                for (r, a) in self.regions.buttons.clone() {
                    if hit(r) {
                        return (self.press(a), false);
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
                if here {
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
                // A click on the chosen memory opens it; a drag copies.
                let memory = self.memory.as_mut().map(|p| std::mem::take(&mut p.pressed));
                let agent = self.fleet.as_mut().map(|p| std::mem::take(&mut p.pressed));
                let gate = self.gate.as_mut().map(|p| std::mem::take(&mut p.pressed));
                if !some {
                    self.screen_selection = None;
                    if let Some(link) = self.link_at(&m) {
                        return (vec![Effect::OpenLink(link)], false);
                    }
                    if gate == Some(true) {
                        return (self.do_at_gate(gate::Panel::enter), false);
                    }
                    if memory == Some(true) {
                        self.open_memory();
                    }
                    if agent == Some(true) {
                        self.open_agent();
                    }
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
                            // A click: open the link or toggle the tool
                            // under it.
                            self.selection = None;
                            if let Some(link) = self.link_at(&m) {
                                return (vec![Effect::OpenLink(link)], false);
                            }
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
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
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
    #[test]
    fn the_terminal_hears_what_the_chat_does() {
        let mut app = ready();
        assert_eq!(app.status(), Status::Idle);
        typed(&mut app, "fix it");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.status(), Status::Working("fix it".into()));
        app.approvals.push_back(approval(1));
        assert_eq!(app.status(), Status::Asks("Allow `ls`?".into()));
        app.approvals.clear();
        app.say("Fixed.".into());
        app.run_stopped("end_turn");
        app.run_ended(None);
        assert_eq!(app.status(), Status::Done("Fixed.".into()));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.status(), Status::Idle);

        typed(&mut app, "again");
        app.on_key(key(KeyCode::Enter));
        app.run_ended(Some("no network".into()));
        assert!(matches!(app.status(), Status::Failed(_)));
        typed(&mut app, "again");
        app.on_key(key(KeyCode::Enter));
        app.run_stopped("cancelled");
        app.run_ended(None);
        assert_eq!(app.status(), Status::Idle);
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
            question: None,
            exact: false,
            draft: Draft::default(),
        }
    }

    #[test]
    fn only_a_call_with_a_card_waits_for_the_person() {
        let mut app = ready();
        for (id, command) in [("a", "ls"), ("b", "make")] {
            app.add_tool(Tool::new(
                id.into(),
                "shell".into(),
                json!({ "command": command }),
                ToolStatus::Requested,
            ));
        }
        let status = |app: &App| -> Vec<ToolStatus> {
            let tools = app.transcript.entries().filter_map(|entry| match entry {
                Entry::Tool(t) => Some(t.status),
                _ => None,
            });
            tools.collect()
        };
        app.mark_what_waits();
        assert_eq!(status(&app), [ToolStatus::Requested; 2]);
        app.approval_requested(approval(1));
        let expected = [ToolStatus::Approval, ToolStatus::Requested];
        assert_eq!(status(&app), expected);
    }

    // spec: agentos-code.R-021
    #[test]
    fn a_card_is_answered_by_choosing_a_row() {
        let press = |app: &mut App, codes: &[KeyCode]| {
            let effects = codes.iter().flat_map(|code| app.on_key(key(*code)));
            effects.collect::<Vec<_>>()
        };
        let mut app = ready();
        app.approval_requested(approval(1));
        // A letter is not an answer: it may be of a message.
        assert!(press(&mut app, &[KeyCode::Char('y')]).is_empty());
        let always = [KeyCode::Down, KeyCode::Enter];
        assert_eq!(
            press(&mut app, &always),
            [Effect::Answer(1, Answer::Always)]
        );
        app.approval_requested(approval(2));
        let allowed = press(&mut app, &[KeyCode::Enter]);
        assert_eq!(allowed, [Effect::Answer(2, Answer::Allow)]);
        app.approval_requested(approval(3));
        let by_number = press(&mut app, &[KeyCode::Char('2')]);
        assert_eq!(by_number, [Effect::Answer(3, Answer::Always)]);
        app.approval_requested(approval(4));
        let denied = press(&mut app, &[KeyCode::Esc]);
        assert_eq!(denied, [Effect::Answer(4, Answer::Deny)]);
    }

    // spec: agentos-code.R-021
    #[test]
    fn a_denied_call_can_say_what_to_do_instead() {
        let mut app = ready();
        typed(&mut app, "go");
        app.on_key(key(KeyCode::Enter));
        app.approval_requested(approval(1));
        app.on_key(key(KeyCode::Up));
        // Digits and letters are words here.
        for c in "use 2 y".chars() {
            assert!(app.on_key(key(KeyCode::Char(c))).is_empty());
        }
        app.on_paste("  files\nonly");
        let said = "use 2 y  files only";
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            [
                Effect::SendNow(vec![(said.into(), vec![])]),
                Effect::Answer(1, Answer::Deny)
            ]
        );
        app.joined(said);
        assert!(app.queue.is_empty());
        // Without words it is a plain no, and ctrl+c first takes them out.
        app.approval_requested(approval(2));
        app.on_key(key(KeyCode::Char('3')));
        app.on_key(key(KeyCode::Char('x')));
        assert!(app.on_key(ctrl('c')).is_empty());
        let denied = app.on_key(key(KeyCode::Enter));
        assert_eq!(denied, [Effect::Answer(2, Answer::Deny)]);
    }

    // spec: agentos-code.R-022
    #[test]
    fn a_question_takes_a_choice_or_words() {
        let ask = |app: &mut App, choices: &[&str]| {
            app.approval_requested(PendingApproval {
                always: None,
                question: Some(Question {
                    title: "Which color?".into(),
                    choices: choices.iter().map(|c| (*c).to_owned()).collect(),
                    takes_words: true,
                    ..Question::default()
                }),
                ..approval(1)
            });
        };
        let mut app = ready();
        // It is for the person, whatever the setting and the mode are.
        app.cards = PermissionCards::Letters;
        app.toggle_auto();
        ask(&mut app, &["red", "blue"]);
        app.on_key(key(KeyCode::Down));
        let blue = app.on_key(key(KeyCode::Enter));
        assert_eq!(blue, [Effect::Answer(1, Answer::Choice(1))]);
        ask(&mut app, &["red", "blue"]);
        app.on_key(key(KeyCode::Char('3')));
        // Nothing to send yet.
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        for c in "teal".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        let teal = app.on_key(key(KeyCode::Enter));
        assert_eq!(teal, [Effect::Answer(1, Answer::Say("teal".into()))]);
        // Without choices the words are typed at once.
        ask(&mut app, &[]);
        app.on_key(key(KeyCode::Char('1')));
        let one = app.on_key(key(KeyCode::Enter));
        assert_eq!(one, [Effect::Answer(1, Answer::Say("1".into()))]);
    }

    // spec: agentos-code.R-018
    #[test]
    fn reload_waits_for_the_turn_and_says_what_changed() {
        let mut app = ready();
        assert_eq!(app.command("/reload"), [Effect::Reload]);
        typed(&mut app, "go");
        app.on_key(key(KeyCode::Enter));
        assert!(app.command("/reload").is_empty());
        app.run_ended(None);
        app.reloaded("reloaded: new skill tidy".into());
        assert!(matches!(
            app.transcript.last(),
            Some(Entry::Notice { text, .. }) if text.contains("new skill tidy")
        ));
    }

    // spec: agentos-code.R-020
    #[test]
    fn the_listed_settings_count_at_once() {
        let mut app = ready();
        app.set_settings(Settings::default());
        let mut set = |setting: Setting, word: &str| {
            app.setting = setting;
            app.open_picker(PickerKind::Setting);
            for c in word.chars() {
                app.on_key(key(KeyCode::Char(c)));
            }
            let effects = app.on_key(key(KeyCode::Enter));
            let saved = Effect::SaveSetting(setting, Some(word.into()));
            assert!(effects.contains(&saved), "{effects:?}");
        };
        set(Setting::ToolCalls, "collapsed");
        set(Setting::PermissionCards, "letters");
        assert!(app.transcript.fold == Fold::Closed);
        assert_eq!(app.cards, PermissionCards::Letters);
    }

    // spec: agentos-code.R-026
    #[test]
    fn the_dragon_shows_a_color_while_it_is_chosen_and_esc_takes_it_back() {
        let mut app = ready();
        app.set_settings(Settings::default());
        app.setting = Setting::MascotColor;
        app.open_picker(PickerKind::Setting);
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.shown_mascot(), MascotColor::Cyan);
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.shown_mascot(), MascotColor::Green);

        app.setting = Setting::MascotColor;
        app.open_picker(PickerKind::Setting);
        for c in "obsi".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        let effects = app.on_key(key(KeyCode::Enter));
        let saved = Effect::SaveSetting(Setting::MascotColor, Some("obsidian".into()));
        assert!(effects.contains(&saved), "{effects:?}");
        assert_eq!(app.shown_mascot(), MascotColor::Obsidian);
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

    // spec: hooks.R-027
    #[test]
    fn a_hook_answers_its_own_card_and_only_before_the_person() {
        let mut app = ready();
        app.approval_requested(approval(1));
        app.approval_requested(approval(2));
        let allowed = app.decided(2, Answer::Allow);
        assert_eq!(allowed, [Effect::Answer(2, Answer::Allow)]);
        assert_eq!(app.approvals.len(), 1);
        app.answer(Answer::Deny);
        assert!(app.decided(1, Answer::Allow).is_empty());

        app.approval_requested(approval(3));
        let refused = app.decided(3, Answer::Say("not today".into()));
        assert!(matches!(&refused[0], Effect::SendNow(said) if said[0].0 == "not today"));
        assert_eq!(refused[1], Effect::Answer(3, Answer::Deny));
    }

    #[test]
    fn mail_starts_a_turn_when_nothing_else_is_on() {
        let mut app = ready();
        let from = || vec!["codex.a.1".to_owned()];
        assert_eq!(app.mail_waits(from(), false), [Effect::ReadMail(false)]);
        assert!(app.running());
        // Another one during the turn starts the next, unless it was read.
        assert!(app.mail_waits(from(), false).is_empty());
        assert_eq!(app.run_ended(None), [Effect::ReadMail(false)]);
        app.mail_waits(from(), false);
        app.mail_waits(Vec::new(), false);
        assert!(app.run_ended(None).is_empty());
        // After too many the person decides: enter lets them go on.
        assert!(app.mail_waits(from(), true).is_empty());
        assert!(!app.running());
        let go_on = app.on_key(key(KeyCode::Enter));
        assert_eq!(go_on, [Effect::ReadMail(true)]);
    }

    // spec: extensions.R-025
    #[test]
    fn who_comes_and_goes_is_one_line_that_never_cuts_an_answer() {
        let mut app = ready();
        let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let lines = |app: &App| {
            let all = app.transcript.entries().filter_map(|entry| match entry {
                Entry::Notice { text, .. } => Some(text.clone()),
                _ => None,
            });
            all.collect::<Vec<_>>()
        };
        // The welcome stays.
        app.agents_moved(names(&["pi.a.1"]), names(&[]));
        assert!(app.transcript.is_empty() && app.toast.is_some());

        app.mail_waits(names(&["codex.a.1"]), false);
        app.transcript.push(Entry::Assistant {
            text: "half".into(),
        });
        app.agents_moved(names(&["codex.a.1", "pi.b.1"]), names(&[]));
        assert!(app.running() && lines(&app).is_empty());
        app.run_ended(None);
        assert_eq!(lines(&app), ["codex.a.1 and pi.b.1 joined"]);
        // It goes on in the same line, also for one that is gone again.
        app.agents_moved(names(&[]), names(&["pi.b.1", "claude.c.1"]));
        let now = "codex.a.1 joined · pi.b.1 and claude.c.1 left";
        assert_eq!(lines(&app), [now]);
        let many = names(&["a", "b", "c", "d", "e"]);
        app.say("something else".into());
        app.agents_moved(many, names(&[]));
        assert_eq!(lines(&app), [now, "a, b, c and 2 more joined"]);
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

    // spec: agentos-code.R-008
    #[test]
    fn enter_gives_a_message_to_the_running_turn() {
        let enter = |app: &mut App, text: &str| {
            typed(app, text);
            app.on_key(key(KeyCode::Enter))
        };
        let mut app = ready();
        app.can_steer = true;
        app.skills = vec![("/review".into(), "Reviews".into())];
        enter(&mut app, "one");
        let given = |text: &str| vec![Effect::SendNow(vec![(text.into(), vec![])])];
        for text in [
            "two",
            "three",
            "/review the branch",
            "/tmp/a is the file",
            "five",
        ] {
            assert_eq!(enter(&mut app, text), given(text));
        }
        app.joined("two");
        assert_eq!(app.queue.len(), 4);

        // The rest comes after the turn, plain ones together.
        let next = app.run_ended(None);
        assert_eq!(next, vec![Effect::Send("three".into(), vec![])]);
        let next = app.run_ended(None);
        assert_eq!(
            next,
            vec![Effect::Send("/review the branch".into(), vec![])]
        );
        let next = app.run_ended(None);
        let both = "/tmp/a is the file\n\nfive";
        assert_eq!(next, vec![Effect::Send(both.into(), vec![])]);
        assert!(app.queue.is_empty());
    }

    // spec: agentos-code.R-008
    #[test]
    fn the_running_turn_gets_a_message_with_its_images() {
        let mut app = ready();
        app.can_steer = true;
        app.has_shell = true;
        let say = |app: &mut App, text: &str, image: Option<&str>| {
            if let Some(name) = image {
                app.attach(name.into(), "image/png".into(), vec![1], (4, 2));
            }
            let images = app.attachments.clone();
            typed(app, text);
            (app.on_key(key(KeyCode::Enter)), images)
        };
        say(&mut app, "one", None);
        let (sent, a) = say(&mut app, "two", Some("a.png"));
        assert_eq!(a.len(), 1);
        assert_eq!(sent, [Effect::SendNow(vec![("two".into(), a)])]);
        assert!(app.queue[0].now && app.attachments.is_empty());
        // Only the person's own command waits.
        let (sent, _) = say(&mut app, "! ls", None);
        assert!(sent.is_empty() && !app.queue[1].now);
        let (_, b) = say(&mut app, "three", Some("b.png"));
        let (_, c) = say(&mut app, "four", Some("c.png"));

        app.joined("two");
        let shown = app.transcript.last();
        assert!(matches!(shown, Some(Entry::Images(v)) if v[0].label == "a.png"));
        app.queue.remove(0);
        // What the turn did not read keeps its images too.
        let next = app.run_ended(None);
        let images = [b, c].concat();
        assert_eq!(next, [Effect::Send("three\n\nfour".into(), images)]);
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
        let both = ["two", "three"].map(|text| (text.to_owned(), vec![]));
        let sent = vec![Effect::SendNow(both.into())];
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
        app.cards = PermissionCards::Letters;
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

    // spec: agentos-code.R-019
    #[test]
    fn exit_leaves_the_chat() {
        for name in ["/exit", "/quit"] {
            let mut app = ready();
            typed(&mut app, name);
            assert_eq!(app.on_key(key(KeyCode::Enter)), [Effect::Quit]);
        }
    }

    #[test]
    fn slash_popup_completes_and_runs() {
        let mut app = ready();
        typed(&mut app, "/mode");
        let names: Vec<&str> = app.slash_matches().iter().map(|c| c.name).collect();
        assert_eq!(names, ["/mode", "/model"]);
        typed(&mut app, "l");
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

    // spec: agentos-code.R-024
    #[test]
    fn a_file_is_chosen_with_at_and_written_out() {
        let mut app = ready();
        typed(&mut app, "why does ");
        assert_eq!(app.on_key(key(KeyCode::Char('@'))), vec![Effect::LoadFiles]);
        app.files = ["a.rs", "src/my b.rs", "src/b.rs"]
            .map(str::to_owned)
            .to_vec();
        typed(&mut app, "b");
        assert_eq!(app.file_matches(), ["src/b.rs", "src/my b.rs"]);
        app.on_key(key(KeyCode::Down));
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(app.composer.text(), "why does @\"src/my b.rs\" ");
        assert!(app.file_matches().is_empty());
        // An address is no file, and a whole name is sent as it is.
        typed(&mut app, "me@b and @a.rs");
        let sent = app.on_key(key(KeyCode::Enter));
        assert!(matches!(&sent[..], [Effect::Send(text, _)] if text.ends_with("me@b and @a.rs")));

        let mut app = ready();
        app.files = vec!["a.rs".into()];
        typed(&mut app, "@a");
        app.on_key(key(KeyCode::Esc));
        assert_eq!((app.file_matches().len(), app.composer.text()), (0, "@a"));
    }

    #[test]
    fn a_skill_is_chosen_and_sent_with_what_it_is_for() {
        let mut app = ready();
        let skill = |name: &str| (name.to_owned(), "Does it".to_owned());
        // A skill cannot take the place of a command of the chat.
        app.set_skills([skill("release-notes"), skill("mcp")]);
        assert_eq!(app.skills.len(), 1);
        typed(&mut app, "/rele");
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
    fn the_memory_is_searched_while_tab_goes_back_to_the_input() {
        let mut app = ready();
        app.command("/memory");
        let searched = app.on_key(key(KeyCode::Char('t')));
        assert_eq!(searched, [Effect::Recall("t".into())]);
        app.on_key(key(KeyCode::Char('e')));
        let answer = r#"{"facts":[{"fact":{"id":"1","statement":"tea"}}]}"#;
        // What came for an earlier search is not shown.
        app.recalled("t", Ok(answer.into()));
        assert!(app.memory.as_ref().unwrap().found.is_none());
        app.recalled("te", Ok(answer.into()));
        app.on_key(key(KeyCode::Enter));
        let open = app.memory.as_ref().unwrap().open.as_ref();
        assert_eq!(open.unwrap().0.statement, "tea");

        // The input has the keys, and the panel stays.
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Char('x')));
        assert_eq!(app.composer.text(), "x");
        app.on_key(key(KeyCode::Tab));
        // Out of the text, the search and the panel.
        for _ in 0..3 {
            assert!(app.memory.is_some());
            app.on_key(key(KeyCode::Esc));
        }
        assert!(app.memory.is_none());
    }

    #[test]
    fn a_theme_shows_while_it_is_chosen_and_esc_takes_it_back() {
        let shown = |name: &str| vec![Effect::Theme(name.into())];
        let mut app = ready();
        app.command("/theme");
        assert_eq!(app.on_key(key(KeyCode::Down)), shown("dark"));
        assert_eq!(app.on_key(key(KeyCode::Esc)), shown("auto"));
        assert!(app.overlay.is_none());

        app.command("/theme");
        for c in "latte".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        let name = "catppuccin-latte";
        let kept = Effect::SaveSetting(Setting::Theme, Some(name.into()));
        let taken = app.on_key(key(KeyCode::Enter));
        assert_eq!(taken, [Effect::Theme(name.into()), kept]);

        // The list opens where it is; back to auto takes the setting out.
        app.command("/theme");
        app.on_key(key(KeyCode::PageUp));
        let taken = app.on_key(key(KeyCode::Enter));
        let out = Effect::SaveSetting(Setting::Theme, None);
        assert_eq!(taken, [Effect::Theme("auto".into()), out]);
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
            needs_sign_in: false,
            of_extension: false,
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
        // One that wants to know who asks.
        app.set_servers(vec![Server {
            name: "gateos".into(),
            state: "http status 401".into(),
            connected: false,
            on: true,
            needs_sign_in: true,
            of_extension: true,
            tools: Vec::new(),
        }]);
        assert_eq!(rows(&app), ["gateos: extension · needs a sign-in"]);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(rows(&app)[0], "Sign in: opens your browser");
        let sign_in = vec![Effect::SignIn("gateos".into())];
        assert_eq!(app.on_key(key(KeyCode::Enter)), sign_in);
        assert_eq!(
            rows(&app),
            ["gateos: extension · waiting for your browser…"]
        );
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
    fn a_command_of_the_person_runs_alone_and_the_agent_reads_it_later() {
        let mut app = ready();
        app.has_shell = true;
        typed(&mut app, "! git status");
        assert!(app.typed_shell());
        let effects = app.on_key(key(KeyCode::Enter));
        let [Effect::Shell(id, command)] = &effects[..] else {
            panic!("{effects:?}");
        };
        assert_eq!(command, "git status");
        assert!(app.runs_shell() && !app.runs_command());
        // Another one waits for its turn, and is never told to the agent.
        typed(&mut app, "!ls");
        app.on_key(key(KeyCode::Enter));
        assert!(app.send_now().is_empty());
        let next = app.shell_ended(id, b"clean\n", Exit::Code(1));
        assert!(matches!(&next[..], [Effect::Shell(_, command)] if command == "ls"));
        let Effect::Shell(second, _) = &next[0] else {
            unreachable!()
        };
        assert_eq!(app.cancel(), vec![Effect::StopShell]);
        app.shell_ended(second, b"a b\n", Exit::Code(0));
        assert!(!app.running());
        let notes = app.take_shell_notes();
        assert_eq!(
            notes[0],
            ("git status".into(), "clean\n[exit code 1]".into())
        );
        assert_eq!(notes[1], ("ls".into(), "a b".into()));
        assert!(app.take_shell_notes().is_empty());
    }

    #[test]
    fn thinking_folds_when_the_answer_begins() {
        let mut app = ready();
        typed(&mut app, "q");
        app.on_key(key(KeyCode::Enter));
        // Some models send it all at once, after they have thought.
        std::thread::sleep(Duration::from_millis(30));
        for text in ["let me ", "see"] {
            app.on_event(AgentEvent::ModelThinkingChunk { text: text.into() });
        }
        assert!(matches!(
            app.transcript.last(),
            Some(Entry::Thinking { text, took: None, since, .. })
                if text == "let me see" && since.elapsed() >= Duration::from_millis(30)
        ));
        app.on_event(AgentEvent::ModelResponseChunk { text: "yes".into() });
        let closed = |e: &Entry| {
            matches!(
                e,
                Entry::Thinking {
                    took: Some(_),
                    open: false,
                    ..
                }
            )
        };
        assert_eq!(app.transcript.entries().filter(|e| closed(e)).count(), 1);
        // So does stopping it.
        app.on_event(AgentEvent::ModelThinkingChunk {
            text: "more".into(),
        });
        app.run_ended(None);
        assert_eq!(app.transcript.entries().filter(|e| closed(e)).count(), 2);
    }

    #[test]
    fn a_choice_shows_what_is_chosen_now() {
        let mut app = ready();
        assert_eq!(app.command("/mode"), vec![Effect::LoadChoices(MODE)]);
        let choice = |value: &str| Choice {
            value: value.into(),
            name: value.to_uppercase(),
            about: "about it".into(),
        };
        app.set_choices(vec![choice("a"), choice("b")], Some("b"));
        let Some(Overlay::Picker(p)) = &app.overlay else {
            panic!("no picker");
        };
        assert_eq!((p.selected, &p.items[1].detail[..]), (1, "about it (now)"));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            vec![Effect::Choose(MODE, "b".into())]
        );
        // An agent without it says so.
        app.command("/effort");
        app.set_choices(Vec::new(), None);
        assert!(app.overlay.is_none());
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
