//! `agentos` with no subcommand in a terminal: a full-screen chat with the
//! agent. The agent runs in this process; tool calls that need approval
//! show a card in the TUI; sessions are the same SQLite/PostgreSQL store
//! `agentos run --session` uses.
//!
//! `agentos code` is the same screen in front of an agent in a process of
//! its own, reached over ACP (`client.rs`).
//!
//! Design notes:
//! - The screen only changes in response to an event (a key, a mouse
//!   action, a runtime event); the loop ticks only while something
//!   animates (a spinner, a timer, a toast).
//! - ratatui diffs frames, so a redraw writes only changed cells: text
//!   selection, scroll position and clicks survive live output.
//! - stderr is pointed at `~/.agentos/tui.log` while the TUI runs, so logs
//!   and MCP server output never draw over the screen.

mod app;
mod appearance;
mod charts;
mod client;
mod code;
mod composer;
mod diacritics;
mod diff;
mod dragon;
mod files;
mod fleet;
mod gate;
mod graphics;
mod images;
mod links;
mod markdown;
mod memory;
mod pictures;
mod post;
mod shell;
mod status;
mod theme;
mod themes;
mod transcript;
mod view;
mod wrap;

pub use app::tokens;

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agentos::auto_mode::{AutoRun, CardAnswer, CardNote, Mode};
use agentos::session::memory::MemoryStore;
use agentos::session::{SessionStore, SessionSummary};
use agentos::wraps::Wraps;
use agentos::{Agent, OutputView, RunOptions, RunToolPolicy, SessionId, SteerQueue};
use agentos_core::events::AgentEvent;
use agentos_core::hooks::HookedCall;
use agentos_core::message::Message;
use agentos_core::permission::{ApprovalHandler, ApprovalOutcome, PermissionRequest};
use agentos_core::plan_limits::PlanLimits;
use agentos_core::run_journal::{RunJournal, RunProgress};
use agentos_core::tool::SideEffect;
use agentos_mcp::client::Notice;
use agentos_provider::claude_code::ClaudeCodeNames;
use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, EventStream, KeyEventKind,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::acp::content::Prompt;
use crate::acp::mail::Letter;
use crate::acp::records::Records;
use crate::acp::stop_servers;
use crate::allowed::Allowed;
use crate::approval::{Grant, card_answer, grant_of, note_of_hook, warnings};
use crate::chat_text;
use crate::config_resolve::ResolvedConfig;
use crate::hooked::Hooked;
use crate::last;
use crate::mcp_sign_in;
use crate::settings::{self, Setting, Settings};
use crate::usage;
use app::{Answer, App, Effect, PendingApproval};
use images::Attachment;
use post::{Listening, Post};
use transcript::Entry;

/// Messages from background tasks to the event loop.
enum Msg {
    AgentReady(Result<(Arc<Agent>, String), String>),
    Event(AgentEvent),
    /// The conversation has the message that begins the run.
    RunBegan,
    RunEnded {
        session: Option<SessionId>,
        error: Option<String>,
    },
    SessionCreated(SessionSummary),
    Sessions(Vec<SessionSummary>),
    SessionLoaded(SessionSummary, Vec<Message>),
    ToolOutputs(SessionId, Vec<Message>),
    Models(Vec<String>),
    Servers(Vec<chat_text::Server>),
    Hooks(Vec<agentos::hooks::HookInfo>),
    Approval(Box<PendingApproval>, oneshot::Sender<Answer>),
    /// A hook answered this card before the person did.
    Decided(u64, Answer),
    /// A command printed this while it runs.
    Printed(String, Vec<u8>),
    /// The command of the person ended: its row, what it printed and how.
    ShellEnded(String, Vec<u8>, shell::Exit),
    /// The result of a tool call.
    ToolResult(String, String),
    /// Something agentos itself has to say, as Markdown.
    Say(String),
    /// What a command has to say, and how many tokens of context it saved.
    Commanded(String, Option<u64>),
    /// The files that `@` can name.
    Files(Vec<String>),
    Error(String),
    /// Stays on the screen, unlike an error.
    Warn(String),
    /// How much of the Claude plan is used.
    Plan(PlanLimits),
    /// What the plan and the models of this provider are called.
    ClaudeNames(String, ClaudeCodeNames),
    /// What the runs of the last days used.
    Usage(Result<usage::History, String>),
    /// The configuration was read again, with this result.
    Reloaded(String),
    /// The system went from light to dark or back.
    Appearance,
    /// What the memory has for a search.
    Recalled(String, Result<String, String>),
    /// The name of this session among the agents, and the others.
    Fleet(Option<String>, Result<Vec<fleet::Agent>, String>),
    /// Only the name of this chat among the agents.
    KnownAs(String),
    /// The channel to the other agents says something.
    Notice(Notice),
    /// The connections behind the gateway.
    Gate(Result<serde_json::Value, String>),
    /// To whom the person wrote what, and whether it went out.
    Written(String, String, Result<(), String>),
    /// An image is ready to attach (or why it is not).
    Attach(Result<(String, images::Prepared), String>),
    /// A thumbnail is ready to upload: key, RGBA, pixel and cell size.
    Thumb(u64, Vec<u8>, (u32, u32), (u16, u16)),
    /// A diagram is drawn, or why it is not: key and the width it is for.
    Picture(u64, Result<pictures::Image, String>),
    /// The ACP agent of `agentos code` says something.
    Acp(client::News),
}

/// Where the agent of the TUI runs.
pub enum Behind {
    /// In this process.
    Here,
    /// In a process of its own that speaks ACP: this command, or else
    /// `agentos acp`; with this model, when one is given.
    Acp {
        agent: Option<String>,
        model: Option<String>,
    },
}

/// Asks the TUI about tool calls the policy marks `ask`.
struct TuiApproval {
    tx: mpsc::UnboundedSender<Msg>,
    next_id: Mutex<u64>,
    /// What the person always allows in this project.
    always: Allowed,
    /// Auto-approve is on. A call that only a person can allow still asks.
    auto: std::sync::atomic::AtomicBool,
    folder: std::path::PathBuf,
    /// Other ones after a reload.
    wraps: Mutex<Wraps>,
    /// Those of the open session.
    hooks: Mutex<Option<Arc<Hooked>>>,
}

fn risk(side_effect: SideEffect) -> &'static str {
    match side_effect {
        SideEffect::ReadOnly => "reads only",
        SideEffect::MutatesWorkspace => "changes files",
        SideEffect::ExternalProcess => "runs a program",
        SideEffect::Network => "uses the network",
    }
}

impl TuiApproval {
    fn wraps(&self) -> Wraps {
        self.wraps.lock().expect("wraps").clone()
    }

    fn hooks(&self) -> Option<Arc<Hooked>> {
        self.hooks.lock().expect("hooks").clone()
    }

    /// Starts the hooks of a session, and ends those of the one before for
    /// this reason.
    fn open_hooks(
        self: &Arc<Self>,
        resolved: &ResolvedConfig,
        id: String,
        source: &'static str,
        reason: &'static str,
    ) {
        let cards = Arc::downgrade(self);
        let is_auto = move || {
            cards
                .upgrade()
                .is_some_and(|cards| cards.auto.load(std::sync::atomic::Ordering::Relaxed))
        };
        let mode = move || if is_auto() { "auto" } else { "default" };
        let tx = self.tx.clone();
        let tell = move |note| {
            let _ = tx.send(Msg::Event(AgentEvent::Hook(note)));
        };
        let next = Hooked::new(resolved, id, [], Box::new(mode), Box::new(tell));
        if let Some(next) = &next {
            next.start(source);
        }
        let last = std::mem::replace(&mut *self.hooks.lock().expect("hooks"), next);
        if let Some(last) = last {
            tokio::spawn(async move { last.end(reason).await });
        }
    }

    /// Nothing needs to be asked: "always allow" or auto-approve covers it.
    fn covered(&self, grant: Option<&Grant>) -> bool {
        grant.is_some_and(|grant| {
            (!grant.exact && self.auto.load(std::sync::atomic::Ordering::Relaxed))
                || self.always.covers(&grant.keys)
        })
    }

    async fn card(
        &self,
        request: &PermissionRequest,
        grant: Option<&Grant>,
        note: Option<CardNote>,
    ) -> CardAnswer {
        let hooks = self.hooks();
        if let Some(hooks) = &hooks {
            hooks.asks(&request.tool);
        }
        let grant = grant.filter(|_| !note.as_ref().is_some_and(|note| note.once_only));
        let id = {
            let mut n = self.next_id.lock().expect("approval id");
            *n += 1;
            *n
        };
        let (reply, answer) = oneshot::channel();
        let pending = PendingApproval {
            id,
            tool: request.tool.clone(),
            input: request.input.clone(),
            risk: risk(request.side_effect).to_owned(),
            warnings: warnings(request, note.as_ref()),
            always: grant.map(|grant| grant.covers.clone()),
            exact: grant.is_some_and(|grant| grant.exact),
            change: diff::Change::of_call(&request.tool, &request.input),
            question: None,
            draft: Default::default(),
        };
        // The card answers in every case, so that it goes with its answer. When
        // the person is first, the hooks are stopped.
        let by_hook = async {
            let Some(hooks) = hooks else { return };
            let call = HookedCall {
                id: request.call_id.clone().unwrap_or_default(),
                tool: request.tool.clone(),
                input: request.input.clone(),
            };
            let answer = match hooks.decides(call).await {
                Ok(()) => Answer::Allow,
                Err(why) => {
                    let tool = &request.tool;
                    Answer::Say(format!("A hook did not allow the call of `{tool}`: {why}"))
                }
            };
            let _ = self.tx.send(Msg::Decided(id, answer));
        };
        // A dropped reply (TUI closed, run stopped) is no answer.
        let answer = match self.tx.send(Msg::Approval(Box::new(pending), reply)) {
            Ok(()) => {
                let mut answer = answer;
                tokio::select! {
                    biased;
                    answer = &mut answer => answer.ok(),
                    () = by_hook => answer.await.ok(),
                }
            }
            Err(_) => None,
        };
        if let (Some(Answer::Always), Some(grant)) = (&answer, grant) {
            self.always.add(&grant.keys);
        }
        card_answer(answer.map(|answer| answer != Answer::Deny))
    }
}

#[async_trait::async_trait]
impl ApprovalHandler for TuiApproval {
    async fn request_approval(&self, request: &PermissionRequest) -> bool {
        self.request_approval_outcome(request).await == ApprovalOutcome::Approved
    }

    async fn request_approval_outcome(&self, request: &PermissionRequest) -> ApprovalOutcome {
        let wraps = self.wraps();
        let request = &wraps.open_request(request);
        let grant = grant_of(request, &self.folder, &wraps);
        if self.covered(grant.as_ref()) {
            return ApprovalOutcome::Approved;
        }
        self.card(request, grant.as_ref(), None).await.outcome
    }

    async fn request_from_person(&self, request: &PermissionRequest, why: &str) -> ApprovalOutcome {
        let request = &self.wraps().open_request(request);
        self.card(request, None, Some(note_of_hook(why)))
            .await
            .outcome
    }
}

/// Sends what the events do not carry: what commands print while they run,
/// and the results of the calls.
#[derive(Debug)]
struct Watching(mpsc::UnboundedSender<Msg>, Arc<Notify>);

impl OutputView for Watching {
    fn printed(&self, call: &String, bytes: &[u8]) {
        let _ = self.0.send(Msg::Printed(call.clone(), bytes.to_vec()));
    }

    fn leave(&self) -> Option<Arc<Notify>> {
        Some(self.1.clone())
    }
}

#[async_trait::async_trait]
impl RunJournal for Watching {
    async fn began(&self, _position: usize) -> Result<(), String> {
        Ok(())
    }

    async fn answered(&self, _progress: &RunProgress) -> Result<(), String> {
        Ok(())
    }

    async fn started(&self, _call: &String, _tool: &str) -> Result<(), String> {
        Ok(())
    }

    async fn finished(&self, call: &String, content: &str, _error: bool) -> Result<(), String> {
        let _ = self.0.send(Msg::ToolResult(call.clone(), content.into()));
        Ok(())
    }
}

/// The configured auto mode in front of the cards, for one run.
struct AutoTuiApproval {
    run: Arc<AutoRun>,
    cards: Arc<TuiApproval>,
}

#[async_trait::async_trait]
impl ApprovalHandler for AutoTuiApproval {
    async fn request_approval(&self, request: &PermissionRequest) -> bool {
        self.request_approval_outcome(request).await == ApprovalOutcome::Approved
    }

    async fn request_approval_outcome(&self, request: &PermissionRequest) -> ApprovalOutcome {
        let wraps = self.cards.wraps();
        let request = &wraps.open_request(request);
        let grant = grant_of(request, &self.cards.folder, &wraps);
        let covered = self.cards.covered(grant.as_ref());
        self.run
            .resolve(request, covered, |note| {
                self.cards.card(request, grant.as_ref(), note)
            })
            .await
    }

    async fn request_from_person(&self, request: &PermissionRequest, why: &str) -> ApprovalOutcome {
        self.cards.request_from_person(request, why).await
    }
}

/// Restores the terminal however the TUI ends.
struct TerminalGuard {
    saved_stderr: Option<i32>,
    /// Kitty graphics support and cell size in pixels.
    caps: graphics::Caps,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        let saved_stderr = redirect_stderr();
        crossterm::terminal::enable_raw_mode()?;
        let mut out = std::io::stdout();
        crossterm::execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange
        )?;
        if crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false) {
            // Tells Shift+Enter apart from Enter where the terminal can.
            let _ = crossterm::execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            );
        }
        // Ask the terminal about kitty graphics before anything reads input.
        // AGENTOS_TUI_IMAGES=off skips the question (and the images).
        let caps = match std::env::var("AGENTOS_TUI_IMAGES").as_deref() {
            Ok("off") | Ok("0") => graphics::Caps {
                kitty: false,
                cell_w: 8,
                cell_h: 16,
            },
            _ => graphics::probe(),
        };
        Ok(TerminalGuard { saved_stderr, caps })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
        if let Some(fd) = self.saved_stderr.take() {
            // SAFETY: restoring the stderr descriptor duplicated at start.
            unsafe {
                libc::dup2(fd, 2);
                libc::close(fd);
            }
        }
    }
}

/// Draws with this theme from now on. Returns whether anything changes.
fn use_theme(name: &str) -> bool {
    let changed = theme::has_true_color() && theme::choose(name);
    if changed {
        graphics::paint_ground(theme::chosen_theme().map(|theme| theme.ground));
    }
    changed
}

fn restore_terminal() {
    status::clear();
    if theme::chosen_theme().is_some() {
        graphics::paint_ground(None);
    }
    let mut out = std::io::stdout();
    let _ = crossterm::execute!(
        out,
        DisableFocusChange,
        PopKeyboardEnhancementFlags,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    let _ = crossterm::terminal::disable_raw_mode();
}

fn log_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    std::path::PathBuf::from(home)
        .join(".agentos")
        .join("tui.log")
}

/// Points stderr at the log file. Returns the saved descriptor.
fn redirect_stderr() -> Option<i32> {
    use std::os::fd::IntoRawFd;
    let path = log_path();
    let _ = std::fs::create_dir_all(path.parent()?);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    let fd = file.into_raw_fd();
    // SAFETY: plain descriptor duplication; fd 2 is replaced, the old one kept.
    unsafe {
        let saved = libc::dup(2);
        if saved < 0 {
            libc::close(fd);
            return None;
        }
        libc::dup2(fd, 2);
        libc::close(fd);
        Some(saved)
    }
}

/// Copies text to the clipboard: pbcopy, wl-copy or xclip when present,
/// else the terminal's OSC 52.
fn copy_to_clipboard(text: &str) -> bool {
    use std::process::{Command, Stdio};
    for (cmd, args) in [
        ("pbcopy", &[][..]),
        ("wl-copy", &[][..]),
        ("xclip", &["-selection", "clipboard"][..]),
    ] {
        if let Ok(mut child) = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().map(|s| s.success()).unwrap_or(false) {
                return true;
            }
        }
    }
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = std::io::stdout();
    out.write_all(format!("\x1b]52;c;{encoded}\x07").as_bytes())
        .is_ok()
        && out.flush().is_ok()
}

pub fn home_relative(path: &std::path::Path) -> String {
    let p = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let s = p.display().to_string();
    match std::env::var("HOME") {
        Ok(home) if s.starts_with(&home) => format!("~{}", &s[home.len()..]),
        _ => s,
    }
}

fn git_branch(path: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(path)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let b = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !b.is_empty()).then_some(b)
}

/// Builds the agent for `model` in the background, in the place of `old`.
fn spawn_build(
    resolved: ResolvedConfig,
    store: Option<Arc<dyn SessionStore>>,
    approval: Arc<TuiApproval>,
    tx: mpsc::UnboundedSender<Msg>,
    listening: Option<Listening>,
    old: Option<Arc<Agent>>,
) {
    tokio::spawn(async move {
        if let Some(old) = old {
            // Its name among the agents is free only when it is gone.
            stop_servers(&old).await;
        }
        let fallback = crate::model_fallback_of(&resolved);
        let name = resolved.nickname.clone();
        let resolved = ResolvedConfig {
            agent_name: name.unwrap_or_else(|| resolved.agent_name.clone()),
            ..resolved
        };
        let result = async {
            let listener = listening.as_ref().map(|to| to.listener.clone());
            let builder = crate::build_agent_builder(
                &resolved,
                &fallback,
                store,
                Some(approval),
                None,
                None,
                listener,
            )
            .await
            .map_err(|e| format!("{e:#}"))?;
            match builder.build() {
                Ok(agent) => {
                    let model = resolved
                        .model
                        .clone()
                        .unwrap_or_else(|| agent.model().to_owned());
                    Ok((Arc::new(agent), model))
                }
                Err(agentos::builder::BuildError::AmbiguousModel(_))
                    if resolved.model.is_none() =>
                {
                    Err(format!("{}", crate::model_selection_hint(&resolved).await))
                }
                Err(e) => Err(format!("{e}")),
            }
        }
        .await;
        let agent = result.as_ref().ok().map(|(agent, _)| agent.clone());
        let _ = tx.send(Msg::AgentReady(result));
        // Nobody has to wait for the name.
        if let Some((agent, listening)) = agent.zip(listening)
            && let Some(name) = listening.keep_name(&agent).await
        {
            let _ = tx.send(Msg::KnownAs(name));
        }
    });
}

fn load_sessions(store: &Option<Arc<dyn SessionStore>>, tx: &mpsc::UnboundedSender<Msg>) {
    let Some(store) = store.clone() else { return };
    let tx = tx.clone();
    tokio::spawn(async move {
        match store.list_sessions().await {
            Ok(list) => {
                let _ = tx.send(Msg::Sessions(list));
            }
            Err(e) => {
                let _ = tx.send(Msg::Error(format!("could not list sessions: {e}")));
            }
        }
    });
}

fn load_models(resolved: &ResolvedConfig, current: String, tx: &mpsc::UnboundedSender<Msg>) {
    let resolved = resolved.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let mut models = vec![current];
        models.extend(resolved.model.clone());
        models.extend(resolved.fallback_models.clone());
        if let Ok(instances) = crate::construct_provider_instances(&resolved) {
            let lookups = instances.into_iter().map(|(name, provider)| async move {
                match tokio::time::timeout(Duration::from_secs(8), provider.list_models()).await {
                    Ok(Ok(list)) => list.into_iter().map(|m| format!("{name}/{m}")).collect(),
                    _ => Vec::new(),
                }
            });
            for list in futures::future::join_all(lookups).await {
                models.extend(list);
            }
        }
        let mut seen = HashSet::new();
        models.retain(|m| !m.is_empty() && seen.insert(m.clone()));
        let _ = tx.send(Msg::Models(models));
    });
}

struct Run {
    cancel: CancellationToken,
    /// Moves its running commands to the background.
    leave: Arc<Notify>,
    /// Messages for its next step.
    steer: Arc<SteerQueue>,
    /// How many of those it has read are in the conversation.
    joined: usize,
    /// The model answers, so it reads what comes. A command does not.
    is_turn: bool,
    /// What other agents wrote before it.
    letters: Vec<Letter>,
    /// The conversation has them.
    has_begun: bool,
}

impl Run {
    /// Shows the messages it has read since the last time.
    fn show_joined(&mut self, app: &mut App) {
        let read = self.steer.read_so_far();
        for text in &read[self.joined..] {
            let letters = Letter::all_in(text);
            if letters.is_empty() {
                app.joined(text);
            }
            for letter in &letters {
                app.transcript.push(Entry::Mail(letter.into()));
            }
        }
        self.joined = read.len();
    }
}

/// What the event loop holds between events.
#[derive(Default)]
struct LoopState {
    agent: Option<Arc<Agent>>,
    run: Option<Run>,
    /// Messages of other agents; an agent behind ACP keeps them itself.
    post: Option<Post>,
    /// Stops the command that the person runs.
    shell: Option<CancellationToken>,
    /// Waiting approvals: the reply channel of each.
    replies: HashMap<u64, oneshot::Sender<Answer>>,
    /// Kitty image ids uploaded, freed when the TUI ends.
    uploaded: Vec<u32>,
    /// Images that a newer one replaces, freed once the next frame is drawn
    /// without them.
    replaced: Vec<u32>,
}

impl LoopState {
    /// Lets the screen know which messages of other agents wait.
    fn tell_mail(&self, app: &mut App) -> Vec<Effect> {
        let waiting = self.post.as_ref().map(Post::waiting);
        waiting.map_or_else(Vec::new, |(from, held)| app.mail_waits(from, held))
    }

    /// Takes the agent away for one that gets its name.
    fn make_way(&mut self) -> (Option<Listening>, Option<Arc<Agent>>) {
        let listening = self.post.as_ref().and_then(|post| post.listening(true));
        (listening, self.agent.take())
    }

    /// Looks at the other agents again when their panel is open.
    fn look_again(&mut self, resolved: &ResolvedConfig, tx: &mpsc::UnboundedSender<Msg>) {
        if let Some(post) = self.post.as_mut().filter(|post| post.is_followed) {
            post.look(Some(true), self.agent.as_ref(), resolved, tx);
        }
    }

    /// What a turn that begins now reads of other agents. `goes_on`: the
    /// person wrote it, or lets them go on.
    fn take_mail(&mut self, goes_on: bool) -> Vec<Letter> {
        let Some(post) = &mut self.post else {
            return Vec::new();
        };
        if goes_on {
            post.go_on();
        }
        post.take()
    }

    /// Uploads an image to the terminal.
    fn upload(&mut self, image: &pictures::Image) -> Option<images::Thumb> {
        let id = graphics::alloc_id();
        let ((w, h), (cols, rows)) = (image.size, image.cells);
        let mut out = std::io::stdout();
        out.write_all(&graphics::kitty_upload(id, &image.rgba, w, h, cols, rows))
            .and_then(|()| out.flush())
            .ok()?;
        self.uploaded.push(id);
        Some(images::Thumb { id, cols, rows })
    }

    fn free_replaced(&mut self) {
        let mut out = std::io::stdout();
        for id in self.replaced.drain(..) {
            let _ = out.write_all(&graphics::kitty_delete(id));
            self.uploaded.retain(|uploaded| *uploaded != id);
        }
        let _ = out.flush();
    }

    /// Draws the chart of token use for the place it has on the screen.
    /// Returns whether there is a new one to show.
    fn draw_chart(&mut self, app: &mut App, cell: (u16, u16)) -> bool {
        let Some(place) = app.regions.chart else {
            return false;
        };
        let cells = (place.width, place.height);
        let calls = app.calls.len();
        if app
            .chart
            .as_ref()
            .is_some_and(|c| c.calls == calls && (c.thumb.cols, c.thumb.rows) == cells)
        {
            return false;
        }
        let limit = app.context_size.unwrap_or_default();
        let image = pictures::chart(&app.calls, limit, cell, cells);
        let Some(thumb) = image.and_then(|image| self.upload(&image)) else {
            return false;
        };
        let chart = app::Chart { thumb, calls };
        self.replaced
            .extend(app.chart.replace(chart).map(|old| old.thumb.id));
        true
    }
}

/// The session store, or in words for the person why there is none.
async fn open_store(resolved: &ResolvedConfig) -> Result<Arc<dyn SessionStore>, String> {
    if !resolved.sessions_enabled {
        return Err("sessions are off in agentos.jsonc ([sessions] enabled = false)".into());
    }
    // A database that is not there would be tried for 30 s, with an empty
    // screen.
    let limit = Duration::from_secs(5);
    let why = match tokio::time::timeout(limit, crate::try_session_store(resolved)).await {
        Ok(Ok(store)) => return Ok(store),
        Ok(Err(why)) => why
            .replace("storage backend error: ", "")
            .replace("error returned from database: ", ""),
        Err(_) => "PostgreSQL does not answer".into(),
    };
    Err(match resolved.session_database_url {
        Some(_) => format!("{why}. The address is in AGENTOS_DATABASE_URL"),
        None => why,
    })
}

/// Begins what the person reads when `/reload` found a mistake.
const NOT_RELOADED: &str = "nothing was reloaded and all goes on as it was";

/// Reads a stored session for the screen.
fn open_session(store: Arc<dyn SessionStore>, id: SessionId, tx: mpsc::UnboundedSender<Msg>) {
    tokio::spawn(async move {
        let loaded = async {
            let summary = store.get_session(id).await?;
            let messages = store.load_messages(id).await?;
            Ok::<_, agentos::session::SessionError>((summary, messages))
        };
        let _ = tx.send(match loaded.await {
            Ok((s, m)) => Msg::SessionLoaded(s, m),
            Err(e) => Msg::Warn(format!("could not open the session: {e}")),
        });
    });
}

/// What is left in the terminal when the chat ends: the name of the session
/// and the command that opens it again.
fn farewell(title: &str, command: &[&str]) -> String {
    let quoted = command.iter().map(|word| {
        let is_plain = |c: char| c.is_ascii_alphanumeric() || "-_./".contains(c);
        match !word.is_empty() && word.chars().all(is_plain) {
            true => (*word).to_owned(),
            false => format!("'{}'", word.replace('\'', "'\\''")),
        }
    });
    let command = quoted.collect::<Vec<_>>().join(" ");
    // Nothing in a name may steer the terminal.
    let title: String = title.chars().filter(|c| !c.is_control()).collect();
    format!("Session: {title}\nGo on:   {command}\n")
}

/// The conversation that a chat begins with.
pub enum Open {
    New,
    /// The last one of the folder.
    Last,
    /// The stored session with this id.
    Session(String),
}

/// What the person reads when they wanted to go on and could not.
fn new_instead(why: &str) -> String {
    format!("{why}. This is a new session; /sessions lists the others")
}

/// Opens the chat.
pub async fn run(resolved: ResolvedConfig, behind: Behind, open: Open) -> Result<()> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::block_in_place(|| {
        appearance::beside(|| runtime.block_on(run_here(resolved, behind, open)))
    })
}

async fn run_here(resolved: ResolvedConfig, behind: Behind, open: Open) -> Result<()> {
    // Before the screen changes: a wrong id is an error of the command.
    let mut stored = match (&behind, &open) {
        (Behind::Here, Open::Session(id)) => Some(crate::parse_session_id(id)?),
        _ => None,
    };
    let mut command = match &behind {
        Behind::Here => vec!["agentos".to_owned(), "chat".into()],
        Behind::Acp { agent: None, .. } => vec!["agentos".into(), "code".into()],
        Behind::Acp {
            agent: Some(agent), ..
        } => ["agentos", "code", "--agent", agent]
            .map(str::to_owned)
            .into(),
    };
    command.extend(resolved.started_with.iter().cloned());
    // From here on logs go to the log file, so the store's own error lands
    // there too.
    let guard = TerminalGuard::enter()?;
    let mut caps = guard.caps;
    tracing::info!(
        kitty = caps.kitty,
        cell_w = caps.cell_w,
        cell_h = caps.cell_h,
        "terminal graphics"
    );
    // Without its store the chat still works, but it is only in memory.
    // An agent in a process of its own keeps its sessions itself.
    let (store, sessions_off) = match behind {
        Behind::Acp { .. } => (None, None),
        Behind::Here => match open_store(&resolved).await {
            Ok(store) => (Some(store), None),
            Err(why) => {
                tracing::error!("sessions unavailable: {why}");
                let memory: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
                (Some(memory), Some(why))
            }
        },
    };
    // Why the last conversation does not open.
    let mut not_opened = None;
    if let (Open::Last, Some(store), None) = (&open, &store, &sessions_off) {
        match last::of(&resolved.workspace, store.as_ref()).await {
            Ok(Some(id)) => stored = Some(id),
            Ok(None) => not_opened = Some(last::NONE_HERE.to_owned()),
            Err(e) => not_opened = Some(format!("could not open the last conversation: {e}")),
        }
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
    let approval = Arc::new(TuiApproval {
        tx: tx.clone(),
        next_id: Mutex::new(0),
        always: Allowed::of(&resolved.workspace),
        auto: std::sync::atomic::AtomicBool::new(false),
        folder: resolved
            .workspace
            .canonicalize()
            .unwrap_or_else(|_| resolved.workspace.clone()),
        wraps: Mutex::new(resolved.extensions.wraps()),
        hooks: Mutex::default(),
    });
    let new_id = || uuid::Uuid::new_v4().to_string();
    let here = std::env::current_dir().and_then(|here| here.canonicalize());
    if here.is_ok_and(|here| here != approval.folder) {
        command.extend(["--workspace".into(), approval.folder.display().to_string()]);
    }

    let mut app = App::new(
        home_relative(&resolved.workspace),
        git_branch(&resolved.workspace),
        resolved
            .model
            .clone()
            .unwrap_or_else(|| "no model set".into()),
        sessions_off,
    );
    app.transcript.pictures.on = caps.kitty;
    app.transcript.fold = resolved.tool_calls.into();
    app.cards = resolved.permission_cards;
    app.mascot_color = resolved.mascot_color;
    app.on_plan = on_plan(&resolved);
    ask_claude_names(&resolved, &tx);
    if let Some(limits) = usage::last_limits() {
        app.set_plan(limits);
    }
    let mut resolved = resolved;
    // Those of the agent here, to say what a reload changed.
    let mut skills = Vec::new();
    let mut st = LoopState::default();
    let client = match behind {
        Behind::Acp { agent, model } => {
            app.model = model.clone().unwrap_or_else(|| "connecting…".into());
            app.has_shell = true;
            let folder = approval.folder.clone();
            let tx = tx.clone();
            let agent = match (agent, resolved.nickname.clone()) {
                (Some(command), _) => client::Program::Other(command),
                (None, nickname) => client::Program::AgentOs { nickname },
            };
            Some(client::start(agent, model, open, folder, caps.kitty, tx))
        }
        Behind::Here => {
            app.auto_mode = resolved.chat_mode() == Mode::Auto;
            app.can_steer = true;
            app.has_shell = true;
            let told = tx.clone();
            usage::follow_limits(move |limits| {
                let _ = told.send(Msg::Plan(limits));
            });
            skills = chat_text::skills(&resolved);
            app.set_skills(skills.clone());
            for problem in &resolved.hooks.warnings {
                app.notice(transcript::Level::Warn, problem);
            }
            let records = app.sessions_off.is_none().then(Records::open);
            let mut post = Post::new(&resolved, records, tx.clone());
            // The name it had before, for the connection made below.
            post.go_to(stored);
            let listening = post.listening(true);
            st.post = Some(post);
            if let Some(why) = not_opened {
                app.notice(transcript::Level::Warn, new_instead(&why));
            }
            match (stored, store.clone()) {
                (Some(id), Some(store)) => {
                    approval.open_hooks(&resolved, id.to_string(), "resume", "other");
                    open_session(store, id, tx.clone());
                }
                _ => approval.open_hooks(&resolved, new_id(), "startup", "other"),
            }
            spawn_build(
                resolved.clone(),
                store.clone(),
                approval.clone(),
                tx.clone(),
                listening,
                None,
            );
            load_sessions(&store, &tx);
            None
        }
    };

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // A diagram that fails costs only itself.
        if !pictures::drawing() {
            restore_terminal();
        }
        default_hook(info);
    }));
    /// One terminal input event: keys, pastes (an image file attaches) and
    /// the mouse (a finished selection is copied).
    fn on_input(
        app: &mut App,
        ev: Event,
        info: Option<&view::FrameInfo>,
        tx: &mpsc::UnboundedSender<Msg>,
    ) -> Vec<Effect> {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => app.on_key(k),
            // Back from the browser, where a sign-in may have ended.
            Event::FocusGained => app.look_at_gate(),
            Event::Paste(text) => match images::pasted_paths(&text) {
                // A dropped or pasted image file attaches instead of
                // pasting its path.
                Some(paths) if app.overlay.is_none() => {
                    for path in paths {
                        let tx = tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let label = path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let r = images::load_file(&path).map(|p| (label, p));
                            let _ = tx.send(Msg::Attach(r));
                        });
                    }
                    Vec::new()
                }
                _ => app.on_paste(&text),
            },
            Event::Mouse(m) => {
                let empty = transcript::Rendered {
                    lines: Vec::new(),
                    owner: Vec::new(),
                };
                let (top, rendered) = info.map(|i| (i.top, &i.rendered)).unwrap_or((0, &empty));
                let (mut effects, copy) = app.on_mouse(m, top, rendered);
                if copy {
                    let text = match (app.selection, app.screen_selection, info) {
                        (Some(sel), _, _) => selected_text(&rendered.lines, sel),
                        (None, Some((area, sel)), Some(info)) => {
                            selected_text(&view::screen_lines(&info.screen, area), sel)
                        }
                        _ => String::new(),
                    };
                    if !text.is_empty() {
                        app.selected = text.clone();
                        effects.push(Effect::Copy(text));
                    }
                }
                effects
            }
            _ => Vec::new(),
        }
    }

    /// Draws a frame, which the terminal shows at once and not in pieces.
    fn paint(
        terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
        app: &mut App,
        info: &mut Option<view::FrameInfo>,
    ) -> std::io::Result<()> {
        let mut out = std::io::stdout();
        crossterm::queue!(out, BeginSynchronizedUpdate)?;
        let drawn = terminal
            .draw(|f| {
                *info = Some(view::draw(f, app));
                if let Some(theme) = theme::chosen_theme() {
                    theme.dress(f.buffer_mut());
                }
            })
            .map(drop);
        // The hidden cursor of the terminal waits where text is typed: the
        // window of an input method opens there.
        if let Some((x, y)) = app.regions.cursor {
            crossterm::queue!(out, crossterm::cursor::MoveTo(x, y))?;
        }
        crossterm::execute!(out, EndSynchronizedUpdate)?;
        drawn
    }

    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    terminal.clear()?;

    let mut input = EventStream::new();
    let mut info = None::<view::FrameInfo>;
    if let Some(name) = &resolved.theme {
        match themes::find(name) {
            Some(theme) => app.theme = theme.name.to_owned(),
            None if name == themes::AUTO => {}
            None => app.toast(format!("there is no theme {name:?}; /theme lists them")),
        }
        use_theme(&app.theme);
    }
    // The terminal takes a moment to follow the system.
    let (told, handle) = (tx.clone(), tokio::runtime::Handle::current());
    appearance::watch(move || {
        let told = told.clone();
        handle.spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = told.send(Msg::Appearance);
        });
    });
    paint(&mut terminal, &mut app, &mut info)?;
    let mut drawn_with = theme::rev();
    let mut told = status::Told::default();

    loop {
        told.tell(app.status());
        told.name(app.conversation());
        // Whether the terminal may have another background now.
        let mut ask_ground = false;
        let tick = app.moves_in().map(tokio::time::sleep);
        let mut effects: Vec<Effect> = Vec::new();
        tokio::select! {
            ev = input.next() => {
                let Some(Ok(ev)) = ev else { break };
                ask_ground = ev == Event::FocusGained;
                effects = on_input(&mut app, ev, info.as_ref(), &tx);
                // Take the input already waiting before drawing, so a burst
                // of trackpad scroll events does not keep scrolling after
                // the wheel stops (as CodeOS does).
                let until = Instant::now() + Duration::from_millis(30);
                // Synchronous poll(0) and read: polling the EventStream here
                // with a no-op waker would leave crossterm holding that
                // waker, and the loop would never wake for input again.
                while Instant::now() < until
                    && crossterm::event::poll(Duration::ZERO).unwrap_or(false)
                {
                    match crossterm::event::read() {
                        Ok(ev) => effects.extend(on_input(&mut app, ev, info.as_ref(), &tx)),
                        Err(_) => break,
                    }
                }
            }
            msg = rx.recv() => {
                if let Some(msg) = msg {
                    ask_ground = matches!(msg, Msg::Appearance);
                    let mut handle = |app: &mut App, msg| match (msg, &client) {
                        (Msg::Acp(news), Some(client)) => client.show(app, news),
                        (msg, _) => handle_msg(app, msg, &mut st, &store, &resolved, &tx),
                    };
                    effects = handle(&mut app, msg);
                    // Take everything else already waiting, then draw once.
                    while let Ok(msg) = rx.try_recv() {
                        ask_ground |= matches!(msg, Msg::Appearance);
                        effects.extend(handle(&mut app, msg));
                    }
                }
            }
            _ = async { match tick { Some(t) => t.await, None => std::future::pending().await } } => {
                app.expire(Instant::now());
            }
        }

        let mut quit = false;
        while !effects.is_empty() {
            let mut next = Vec::new();
            // Words on their way to the running turn.
            let mut words = None;
            for effect in effects {
                let effect = match &client {
                    Some(client) => client.handle(&mut app, effect),
                    None => Some(effect),
                };
                let Some(effect) = effect else { continue };
                match effect {
                    Effect::Quit => quit = true,
                    Effect::Theme(name) => {
                        // What the terminal looked like may be long ago.
                        ask_ground = use_theme(&name) && name == themes::AUTO;
                    }
                    // Only an agent behind ACP has modes.
                    Effect::NextMode | Effect::Choose(..) => {}
                    Effect::LoadChoices(_) => app.set_choices(Vec::new(), None),
                    Effect::Shell(id, command) => {
                        let folder = resolved.workspace.clone();
                        st.shell = Some(shell::run(id, &command, folder, tx.clone()));
                    }
                    Effect::StopShell => {
                        if let Some(stop) = &st.shell {
                            stop.cancel();
                        }
                    }
                    Effect::Send(prompt, attachments) => match st.agent.clone() {
                        Some(a) => {
                            let letters = st.take_mail(true);
                            remember_last(&app, &resolved);
                            st.run = Some(start_run(
                                a,
                                Some(prompt),
                                (attachments, app.take_shell_notes(), letters),
                                app.session.as_ref().map(|s| s.id),
                                store.clone(),
                                resolved.clone(),
                                approval.clone(),
                            ))
                        }
                        None => next.extend(app.run_ended(Some("the agent is not ready".into()))),
                    },
                    // An agent behind ACP reads them by itself.
                    Effect::ReadMail(go_on) => {
                        let letters = st.take_mail(go_on);
                        match st.agent.clone().filter(|_| !letters.is_empty()) {
                            Some(agent) => {
                                st.run = Some(start_run(
                                    agent,
                                    None,
                                    (Vec::new(), app.take_shell_notes(), letters),
                                    app.session.as_ref().map(|s| s.id),
                                    store.clone(),
                                    resolved.clone(),
                                    approval.clone(),
                                ))
                            }
                            None => next.extend(app.run_ended(None)),
                        }
                    }
                    Effect::Thumbnail(key, data) => {
                        if caps.kitty {
                            let tx = tx.clone();
                            let cell = (caps.cell_w, caps.cell_h);
                            let max_cols =
                                (app.composer_cols.saturating_sub(4)).clamp(8, 48) as u16;
                            tokio::task::spawn_blocking(move || {
                                if let Some((rgba, w, h, cols, rows)) =
                                    images::thumbnail(&data, cell, max_cols, 12)
                                {
                                    let _ = tx.send(Msg::Thumb(key, rgba, (w, h), (cols, rows)));
                                }
                            });
                        }
                    }
                    Effect::PasteImage => {
                        let tx = tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let r = match images::clipboard_png() {
                                Some(png) => {
                                    images::prepare(png).map(|p| ("clipboard.png".to_owned(), p))
                                }
                                None => Err("no image on the clipboard".to_owned()),
                            };
                            let _ = tx.send(Msg::Attach(r));
                        });
                    }
                    Effect::Background => {
                        if let Some(r) = &st.run {
                            r.leave.notify_waiters();
                        }
                    }
                    // One that the run does not read stays in the queue.
                    Effect::SendNow(messages) => {
                        if let Some(r) = &st.run {
                            let messages = messages.into_iter().map(|(text, images)| {
                                let images = images.iter().map(Attachment::block).collect();
                                chat_text::for_running_turn(text, images, &skills)
                            });
                            words = give(r.steer.clone(), approval.hooks(), messages.collect());
                        }
                        if let Some(post) = &mut st.post {
                            post.go_on();
                        }
                    }
                    Effect::Cancel => {
                        if let Some(r) = &st.run {
                            // What it has not read is in the input again.
                            r.steer.close();
                            r.cancel.cancel();
                        }
                        st.replies.clear();
                    }
                    Effect::Answer(id, answer) => {
                        if let Some(reply) = st.replies.remove(&id) {
                            match words.take() {
                                // The turn goes on with the answer, so what was said
                                // with it has to be there first.
                                Some(words) => {
                                    tokio::spawn(async move {
                                        let _ = words.await;
                                        let _ = reply.send(answer);
                                    });
                                }
                                None => {
                                    let _ = reply.send(answer);
                                }
                            }
                        }
                    }
                    Effect::SetAutoApprove(on) => approval
                        .auto
                        .store(on, std::sync::atomic::Ordering::Relaxed),
                    Effect::NewSession => {
                        approval.open_hooks(&resolved, new_id(), "startup", "clear");
                        if let Some(post) = &mut st.post {
                            post.go_to(None);
                        }
                        next.extend(st.tell_mail(&mut app));
                        app.toast("new session: your next message starts it");
                    }
                    Effect::OpenSession(id) => {
                        if let Some(store) = store.clone() {
                            approval.open_hooks(&resolved, id.to_string(), "resume", "resume");
                            open_session(store, id, tx.clone());
                        }
                    }
                    Effect::Reload => {
                        // The model of this session stays, unless no agent
                        // could be made with it.
                        let model = resolved.model.clone().filter(|_| st.agent.is_some());
                        let folder = Some(resolved.workspace.clone());
                        match ResolvedConfig::resolve(folder, model, None, false, false) {
                            Err(why) => app
                                .notice(transcript::Level::Warn, format!("{NOT_RELOADED}: {why}")),
                            Ok(now) => {
                                let given = resolved.given.clone();
                                let mut now = now.with_settings(given).with_extensions();
                                now.nickname = resolved.nickname.take();
                                let now_skills = chat_text::skills(&now);
                                let changes = chat_text::Loaded::new(&resolved, &skills)
                                    .changes(&chat_text::Loaded::new(&now, &now_skills));
                                (resolved, skills) = (now, now_skills);
                                app.on_plan = on_plan(&resolved);
                                ask_claude_names(&resolved, &tx);
                                app.set_skills(skills.clone());
                                app.auto_mode = resolved.chat_mode() == Mode::Auto;
                                *approval.wraps.lock().expect("wraps") =
                                    resolved.extensions.wraps();
                                // A new chat has nothing to resume yet, and no
                                // lasting id.
                                let (id, source) = match &app.session {
                                    Some(open) => (open.id.to_string(), "resume"),
                                    None => (new_id(), "startup"),
                                };
                                approval.open_hooks(&resolved, id, source, "resume");
                                if let Some(post) = &mut st.post {
                                    post.reloaded(&resolved);
                                }
                                app.phase = app::Phase::Starting;
                                let (listening, old) = st.make_way();
                                spawn_build(
                                    resolved.clone(),
                                    store.clone(),
                                    approval.clone(),
                                    tx.clone(),
                                    listening,
                                    old,
                                );
                                next.extend(app.reloaded(changes));
                                for problem in &resolved.hooks.warnings {
                                    app.notice(transcript::Level::Warn, problem);
                                }
                            }
                        }
                    }
                    Effect::LoadSessions => load_sessions(&store, &tx),
                    Effect::LoadModels => load_models(&resolved, app.model.clone(), &tx),
                    Effect::SetModel(model) => {
                        resolved.model = Some(model);
                        let (listening, old) = st.make_way();
                        spawn_build(
                            resolved.clone(),
                            store.clone(),
                            approval.clone(),
                            tx.clone(),
                            listening,
                            old,
                        );
                    }
                    Effect::LoadFiles => {
                        let (folder, tx) = (resolved.workspace.clone(), tx.clone());
                        tokio::task::spawn_blocking(move || {
                            let _ = tx.send(Msg::Files(files::list(&folder)));
                        });
                    }
                    effect @ (Effect::Compact | Effect::Context) => match st.agent.clone() {
                        Some(agent) => {
                            app.start_command();
                            let session = app.session.as_ref().map(|s| s.id);
                            let counted = match effect {
                                Effect::Context => Some(app.context_tokens),
                                _ => None,
                            };
                            st.run = Some(conversation_command(agent, session, counted, &tx));
                        }
                        None => app.toast("the agent is not ready yet"),
                    },
                    Effect::Undo => {
                        let (folder, tx) = (approval.folder.clone(), tx.clone());
                        tokio::spawn(async move {
                            let _ = tx.send(match chat_text::undo(&folder).await {
                                Ok(text) => Msg::Say(text),
                                Err(e) => Msg::Error(format!("could not undo: {e}")),
                            });
                        });
                    }
                    effect @ (Effect::Servers | Effect::Server(..)) => match &st.agent {
                        Some(agent) => {
                            let (agent, tx) = (agent.clone(), tx.clone());
                            let known = resolved.mcp_servers.clone();
                            tokio::spawn(async move {
                                if let Effect::Server(name, on) = effect {
                                    if let Some(entry) = known.get(&name) {
                                        chat_text::switch_server(&agent, &name, entry, on).await;
                                    }
                                }
                                let servers = chat_text::server_list(&agent, known.keys()).await;
                                let _ = tx.send(Msg::Servers(servers));
                            });
                        }
                        None => {
                            app.overlay = None;
                            app.toast("the agent is not ready yet");
                        }
                    },
                    Effect::Hooks => app.set_hooks(resolved.hooks.list()),
                    Effect::Allowed(back) => {
                        // An agent behind ACP reads the same file.
                        let always = &approval.always;
                        if let Some(key) = back {
                            app.toast(match always.forget(&key) {
                                Ok(()) => format!("asks again: {}", crate::allowed::words(&key)),
                                Err(error) => format!("not taken back: {error:#}"),
                            });
                        }
                        app.set_allowed(always.keys());
                    }
                    Effect::Fleet(follow) => {
                        if let Some(post) = &mut st.post {
                            post.look(follow, st.agent.as_ref(), &resolved, &tx);
                        }
                    }
                    Effect::WriteTo(to, text) => {
                        if let Some(post) = &st.post {
                            post.write((to, text), st.agent.clone(), tx.clone());
                        }
                    }
                    Effect::LoadUsage => {
                        let (store, resolved) = (store.clone(), resolved.clone());
                        let tx = tx.clone();
                        tokio::spawn(async move {
                            // Another AgentOS may have heard it since.
                            if let Some(limits) = usage::last_limits() {
                                let _ = tx.send(Msg::Plan(limits));
                            }
                            // The agent of `agentos code` keeps its sessions
                            // where this configuration says.
                            let store = match store {
                                Some(store) => Ok(store),
                                None => open_store(&resolved).await,
                            };
                            let history = match store {
                                Ok(store) => usage::history(store.as_ref(), &resolved).await,
                                Err(why) => Err(why),
                            };
                            let _ = tx.send(Msg::Usage(history));
                        });
                    }
                    Effect::Gate(action) => {
                        let (resolved, tx) = (resolved.clone(), tx.clone());
                        tokio::spawn(async move {
                            let action = action.as_ref().map(|(what, slug)| (*what, &**slug));
                            let _ = tx.send(Msg::Gate(crate::gate::look(&resolved, action).await));
                        });
                    }
                    Effect::Recall(query) => {
                        let (agent, tx) = (st.agent.clone(), tx.clone());
                        let typed_out = memory::typed_out();
                        tokio::spawn(async move {
                            if !typed_out.await {
                                return;
                            }
                            let answer = match agent {
                                Some(agent) => chat_text::recall(&agent, &query).await,
                                None => Err("the agent is not ready yet".to_owned()),
                            };
                            let _ = tx.send(Msg::Recalled(query, answer));
                        });
                    }
                    Effect::SignIn(name) => {
                        let entry = resolved.mcp_servers.get(&name).cloned();
                        if let (Some(agent), Some(entry)) = (st.agent.clone(), entry) {
                            let known = resolved.mcp_servers.clone();
                            let tx = tx.clone();
                            tokio::spawn(async move {
                                let folder = agent.workspace();
                                let failed = match mcp_sign_in::start(&name, &entry, folder).await {
                                    Ok(begun) => {
                                        if let Some(failed) = open_page(&begun.url) {
                                            let _ = tx.send(failed);
                                        }
                                        begun.finish().await.err()
                                    }
                                    Err(why) => Some(why),
                                };
                                if let Some(why) = failed {
                                    let _ = tx.send(Msg::Error(why));
                                }
                                chat_text::switch_server(&agent, &name, &entry, true).await;
                                let servers = chat_text::server_list(&agent, known.keys()).await;
                                let _ = tx.send(Msg::Servers(servers));
                            });
                        }
                    }
                    Effect::Settings => match Settings::read(&resolved.workspace) {
                        Ok(settings) => app.set_settings(settings),
                        Err(error) => app.toast(format!("{error:#}")),
                    },
                    Effect::SaveSetting(setting, value) => {
                        let saved = settings::save(setting, value.as_deref())
                            .and_then(|()| Settings::read(&resolved.workspace));
                        match saved {
                            Err(error) => app.toast(format!("not saved: {error:#}")),
                            Ok(now) => {
                                let counts =
                                    value.is_none() || now.get(setting) == value.as_deref();
                                if client.is_none() && setting == Setting::Permissions {
                                    resolved.auto_mode = Some(now.permissions);
                                    app.auto_mode = now.permissions == Mode::Auto;
                                }
                                app.toast(match (counts, setting) {
                                    (false, _) => {
                                        "saved, but this project or the environment sets another one"
                                    }
                                    (true, Setting::Theme) => "saved",
                                    (true, Setting::Permissions) if client.is_some() => {
                                        "saved, for new sessions; shift+tab changes this one"
                                    }
                                    (true, Setting::Permissions) => {
                                        "saved, from your next message on"
                                    }
                                    (true, setting) if setting.is_listed() => "saved",
                                    (true, Setting::Model) => "saved, for new sessions",
                                    (true, _) => "saved, from your next message on",
                                });
                                // An agent behind ACP reads them by itself.
                                let is_name = matches!(
                                    setting,
                                    Setting::UserNickname | Setting::AgentNickname
                                );
                                if setting == Setting::AgentNickname {
                                    // The newer choice of the person.
                                    resolved.nickname = None;
                                }
                                if client.is_none() && is_name {
                                    resolved.user_nickname = now.user_nickname.clone();
                                    resolved.agent_name =
                                        now.agent_nickname.clone().unwrap_or_default();
                                    let listens = resolved.extensions.channel().is_some();
                                    let is_free = matches!(app.phase, app::Phase::Ready);
                                    let (listening, old) = if listens && is_free {
                                        app.phase = app::Phase::Starting;
                                        st.make_way()
                                    } else {
                                        // The old one may be at work and
                                        // keeps its name.
                                        let post = st.post.as_ref();
                                        (post.and_then(|post| post.listening(false)), None)
                                    };
                                    spawn_build(
                                        resolved.clone(),
                                        store.clone(),
                                        approval.clone(),
                                        tx.clone(),
                                        listening,
                                        old,
                                    );
                                }
                                app.set_settings(now);
                            }
                        }
                    }
                    Effect::Copy(text) => {
                        let n = text.chars().count();
                        if copy_to_clipboard(&text) {
                            app.toast(format!("copied {n} characters"));
                        } else {
                            app.toast("could not reach the clipboard");
                        }
                    }
                    Effect::OpenLink(url) => match crate::mcp_sign_in::open(&url) {
                        Ok(()) => app.toast(format!("opening {url}")),
                        Err(why) => app.toast(format!("could not open your browser: {why}")),
                    },
                }
            }
            effects = next;
        }
        if quit {
            break;
        }
        if ask_ground && theme::chosen_theme().is_none() {
            // The answer comes as input, so nothing else may wait for some:
            // the next poll sees the thread of the old stream end.
            drop(input);
            let _ = crossterm::event::poll(Duration::from_millis(20));
            graphics::probe_ground();
            input = EventStream::new();
        }
        if theme::rev() != drawn_with {
            drawn_with = theme::rev();
            app.transcript.pictures.redraw();
            st.replaced.extend(app.chart.take().map(|old| old.thumb.id));
        }
        // Another font size, or a pane that had no size yet at the start.
        if caps.kitty && caps.update_cell() {
            app.transcript.pictures.redraw();
            st.replaced.extend(app.chart.take().map(|old| old.thumb.id));
        }
        paint(&mut terminal, &mut app, &mut info)?;
        let cell = (caps.cell_w, caps.cell_h);
        if caps.kitty && st.draw_chart(&mut app, cell) {
            paint(&mut terminal, &mut app, &mut info)?;
        }
        st.free_replaced();
        for wanted in app.transcript.pictures.take_wanted() {
            let tx = tx.clone();
            tokio::task::spawn_blocking(move || {
                let image = pictures::draw(&wanted, cell);
                let _ = tx.send(Msg::Picture(wanted.key, image));
            });
        }
    }

    if let Some(r) = st.run {
        r.cancel.cancel();
    }
    let mut out = std::io::stdout();
    for id in st.uploaded {
        let _ = out.write_all(&graphics::kitty_delete(id));
    }
    let _ = out.flush();
    drop(terminal);
    drop(guard);
    let last = match client {
        Some(client) => client.end().await,
        None if app.sessions_off.is_some() => None,
        None => app.session.map(|s| (s.id.to_string(), s.title)),
    };
    if let Some((id, title)) = last {
        command.extend(["--session".into(), id]);
        let command: Vec<_> = command.iter().map(String::as_str).collect();
        // The terminal may be gone.
        let _ = out.write_all(farewell(&title, &command).as_bytes());
        let _ = out.flush();
    }
    if let Some(hooks) = approval.hooks() {
        hooks.end("prompt_input_exit").await;
    }
    Ok(())
}

/// The names of the providers that answer from the Claude plan.
fn on_plan(resolved: &ResolvedConfig) -> Vec<String> {
    let kind = Some(agentos::config::ProviderKind::ClaudeCode);
    let on_plan = resolved.providers.iter().filter(|(_, p)| p.kind == kind);
    on_plan.map(|(name, _)| name.clone()).collect()
}

/// Asks the `claude` program of each of them what its plan and its models are
/// called. The chat does not wait for that.
fn ask_claude_names(resolved: &ResolvedConfig, tx: &mpsc::UnboundedSender<Msg>) {
    for provider in on_plan(resolved) {
        let command = resolved.providers[&provider].claude_command().to_owned();
        let tx = tx.clone();
        tokio::spawn(async move {
            let names = agentos_provider::claude_code::names(&command).await;
            let _ = tx.send(Msg::ClaudeNames(provider, names.unwrap_or_default()));
        });
    }
}

/// Keeps the open conversation as the last one of the folder: the person
/// writes in it. One that is only in memory cannot be opened later.
fn remember_last(app: &App, resolved: &ResolvedConfig) {
    if let (Some(session), None) = (&app.session, &app.sessions_off) {
        last::remember(&resolved.workspace, session.id);
    }
}

/// The text inside a selection, rows joined with newlines and trailing
/// spaces trimmed.
fn selected_text(lines: &[ratatui::text::Line<'static>], sel: app::Selection) -> String {
    let (a, b) = sel.ordered();
    let mut out = Vec::new();
    for (row, line) in lines.iter().enumerate().take(b.0 + 1).skip(a.0) {
        let text = wrap::line_text(line);
        let from = if row == a.0 { a.1 } else { 0 };
        let to = if row == b.0 { b.1 } else { usize::MAX };
        let piece = wrap::slice_cols(&text, from, to);
        // Image cells are kitty placeholders, not text.
        let piece: String = piece
            .chars()
            .filter(|c| *c != '\u{10EEEE}' && !diacritics::DIACRITICS.contains(c))
            .collect();
        out.push(piece.trim_end().to_owned());
    }
    out.join("\n").trim_matches('\n').to_owned()
}

/// Opens `url` in the browser. Returns what to tell the person when that
/// did not work.
fn open_page(url: &str) -> Option<Msg> {
    let failed = mcp_sign_in::open(url).err()?;
    Some(Msg::Say(format!(
        "Could not open your browser ({failed}). Sign in here:\n\n{url}"
    )))
}

fn handle_msg(
    app: &mut App,
    msg: Msg,
    st: &mut LoopState,
    store: &Option<Arc<dyn SessionStore>>,
    resolved: &ResolvedConfig,
    tx: &mpsc::UnboundedSender<Msg>,
) -> Vec<Effect> {
    match msg {
        Msg::AgentReady(Ok((a, model))) => {
            st.agent = Some(a);
            st.look_again(resolved, tx);
            app.agent_ready(Ok(model))
        }
        Msg::KnownAs(name) => {
            if let Some(post) = &mut st.post {
                post.known_as(name);
            }
            st.look_again(resolved, tx);
            Vec::new()
        }
        Msg::Notice(notice) => {
            let run = st.run.as_ref();
            let post = st.post.as_mut();
            match post.is_some_and(|post| post.arrived(&notice, run)) {
                true => Vec::new(),
                false => st.tell_mail(app),
            }
        }
        Msg::RunBegan => {
            if let Some(run) = &mut st.run {
                run.has_begun = true;
                for letter in &run.letters {
                    app.transcript.push(Entry::Mail(letter.into()));
                }
            }
            Vec::new()
        }
        Msg::AgentReady(Err(why)) => app.agent_ready(Err(why)),
        Msg::Event(e) => {
            if let (AgentEvent::TurnStarted { .. }, Some(run)) = (&e, &mut st.run) {
                run.show_joined(app);
            }
            app.on_event(e);
            Vec::new()
        }
        Msg::RunEnded { session, error } => {
            let mut effects = Vec::new();
            if let Some(mut run) = st.run.take() {
                // Nothing reads messages any more; the unread ones start
                // the next turn.
                run.steer.close();
                run.show_joined(app);
                // What a turn that never began should have read waits for the
                // person or the next message: it would only fail again.
                if run.has_begun {
                    if let Some(post) = &mut st.post {
                        post.read(&run.letters, &run.steer.read_so_far());
                    }
                    effects = st.tell_mail(app);
                }
            }
            st.replies.clear();
            if let (Some(id), Some(store)) = (session, store.clone()) {
                let tx = tx.clone();
                tokio::spawn(async move {
                    if let Ok(m) = store.load_messages(id).await {
                        let _ = tx.send(Msg::ToolOutputs(id, m));
                    }
                });
            }
            load_sessions(store, tx);
            effects.extend(app.run_ended(error));
            effects
        }
        Msg::SessionCreated(s) => {
            if let Some(post) = &mut st.post {
                post.go_to(Some(s.id));
            }
            app.session_created(s);
            remember_last(app, resolved);
            Vec::new()
        }
        Msg::Plan(limits) => {
            app.set_plan(limits);
            Vec::new()
        }
        Msg::ClaudeNames(provider, names) => {
            app.claude_names.insert(provider, names);
            Vec::new()
        }
        Msg::Usage(history) => {
            app.history = Some(history);
            Vec::new()
        }
        Msg::Sessions(list) => {
            app.set_sessions(list);
            Vec::new()
        }
        Msg::SessionLoaded(s, m) => {
            if let Some(post) = &mut st.post {
                post.go_to(Some(s.id));
            }
            let mut effects = app.load_session(s, m);
            effects.extend(st.tell_mail(app));
            effects
        }
        Msg::Attach(Ok((label, p))) => {
            app.toast(format!("attached {label}"));
            app.attach(label, p.media_type, p.data, p.dims)
        }
        Msg::Attach(Err(e)) => {
            app.toast(e);
            Vec::new()
        }
        Msg::Thumb(key, rgba, size, cells) => {
            if let Some(thumb) = st.upload(&pictures::Image { rgba, size, cells }) {
                app.set_thumb(key, thumb);
            }
            Vec::new()
        }
        Msg::Picture(key, image) => {
            let failed = || "the terminal does not take it".to_owned();
            let drawn = image.and_then(|image| st.upload(&image).ok_or_else(failed));
            let old = app.transcript.pictures.drawn(key, drawn);
            st.replaced.extend(old.map(|old| old.id));
            Vec::new()
        }
        // The loop hands these to the client.
        Msg::Acp(_) => Vec::new(),
        Msg::ToolOutputs(id, m) => {
            if app.session.as_ref().is_some_and(|s| s.id == id) {
                app.tool_outputs(&m);
            }
            Vec::new()
        }
        Msg::Servers(servers) => {
            app.set_servers(servers);
            Vec::new()
        }
        Msg::Hooks(hooks) => {
            app.set_hooks(hooks);
            Vec::new()
        }
        Msg::Models(list) => {
            app.set_models(list);
            Vec::new()
        }
        Msg::Approval(pending, reply) => {
            st.replies.insert(pending.id, reply);
            app.approval_requested(*pending)
        }
        Msg::Decided(id, answer) => app.decided(id, answer),
        Msg::Printed(id, bytes) => {
            app.tool_printed(&id, &bytes);
            Vec::new()
        }
        Msg::ShellEnded(id, output, exit) => {
            st.shell = None;
            app.shell_ended(&id, &output, exit)
        }
        Msg::ToolResult(id, content) => {
            app.tool_result(&id, content);
            Vec::new()
        }
        Msg::Say(text) => {
            app.say(text);
            Vec::new()
        }
        Msg::Commanded(text, saved) => {
            app.say(text);
            app.context_tokens = app.context_tokens.saturating_sub(saved.unwrap_or(0));
            Vec::new()
        }
        Msg::Files(files) => {
            app.files = files;
            Vec::new()
        }
        Msg::Fleet(me, agents) => {
            app.set_fleet(me, agents);
            Vec::new()
        }
        Msg::Gate(answer) => {
            app.set_gate(answer.and_then(|answer| {
                serde_json::from_value(answer).map_err(|error| error.to_string())
            }));
            Vec::new()
        }
        Msg::Written(to, text, sent) => {
            app.written(to, text, sent);
            Vec::new()
        }
        Msg::Recalled(query, answer) => {
            app.recalled(&query, answer);
            Vec::new()
        }
        // The loop asks the terminal.
        Msg::Appearance => Vec::new(),
        Msg::Error(e) => {
            app.toast(e);
            Vec::new()
        }
        Msg::Warn(text) => {
            app.notice(transcript::Level::Warn, text);
            Vec::new()
        }
        Msg::Reloaded(changes) => app.reloaded(changes),
    }
}

fn start_run(
    agent: Arc<Agent>,
    // `None`: only other agents wrote.
    written: Option<String>,
    // The images, the commands of the person with what they printed, and the
    // messages of other agents.
    (attachments, notes, letters): (Vec<Attachment>, Vec<(String, String)>, Vec<Letter>),
    session: Option<SessionId>,
    store: Option<Arc<dyn SessionStore>>,
    resolved: ResolvedConfig,
    cards: Arc<TuiApproval>,
) -> Run {
    let tx = cards.tx.clone();
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let leave = Arc::new(Notify::new());
    let watching = Arc::new(Watching(tx.clone(), leave.clone()));
    let hooks = cards.hooks();
    let steer = Arc::new(SteerQueue::default());
    let heard = steer.clone();
    let prompt = written.clone().unwrap_or_default();
    let title = match (&written, letters.first()) {
        (None, Some(letter)) => format!("Message from {}", letter.from),
        _ => prompt.clone(),
    };
    let from_others: Vec<_> = letters.iter().map(Letter::for_model).collect();
    let mut options = RunOptions {
        tool_policy: RunToolPolicy {
            steer: Some(steer.clone()),
            // Whoever sits at this terminal runs agentos as themselves.
            owner: true,
            journal: Some(watching.clone()),
            output: Some(watching),
            ephemeral_context: chat_text::skill_note(&prompt, &chat_text::skills(&resolved)),
            hooks: hooks.as_ref().map(|hooks| hooks.of_turn()),
            ..RunToolPolicy::default()
        },
        images: attachments.iter().map(Attachment::block).collect(),
        ..RunOptions::default()
    };
    tokio::spawn(async move {
        let mut message = Prompt {
            written: prompt.clone(),
            ..Prompt::default()
        };
        if let Some(hooks) = &hooks {
            let added = tokio::select! {
                added = hooks.submitted(written.as_deref()) => added,
                () = token.cancelled() => None,
            };
            let Some(added) = added else {
                let error = None;
                let _ = tx.send(Msg::RunEnded { session, error });
                return;
            };
            message.attached = added;
        }
        message.attached.extend(
            notes.iter().map(|(command, printed)| {
                format!("I ran `{command}` myself. It printed:\n{printed}")
            }),
        );
        let named = chat_text::named_files(&agent, &prompt, &message.attached).await;
        message.attached.extend(named);
        message.attached.extend(from_others);
        // The first message of a new conversation creates its session, so
        // the next message continues it.
        let session = match (session, &store) {
            (Some(id), _) => Some(id),
            (None, Some(store)) => {
                let title: String = title
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(80)
                    .collect();
                match store.create_session(&title).await {
                    Ok(id) => {
                        if let Some(hooks) = &hooks {
                            hooks.is_stored_as(id.to_string());
                        }
                        if let Ok(summary) = store.get_session(id).await {
                            let _ = tx.send(Msg::SessionCreated(summary));
                        }
                        Some(id)
                    }
                    Err(e) => {
                        let _ = tx.send(Msg::RunEnded {
                            session: None,
                            error: Some(format!("could not create a session: {e}")),
                        });
                        return;
                    }
                }
            }
            (None, None) => None,
        };
        let auto = crate::auto_cmd::for_run(
            &resolved,
            crate::auto_cmd::For::Chat(resolved.model.as_deref()),
            store.as_ref(),
            session,
            &prompt,
            Some(heard),
        );
        let auto = auto.await;
        let auto = match auto {
            Ok(auto) => auto,
            Err(e) => {
                let _ = tx.send(Msg::RunEnded {
                    session,
                    error: Some(format!("auto mode: {e:#}")),
                });
                return;
            }
        };
        if let Some(run) = auto.clone() {
            options.approval = Some(Arc::new(AutoTuiApproval { run, cards }));
        }
        let message = message.message();
        let mut stream = match agent.stream_with_options(session, &message, token, options) {
            Ok(s) => s,
            Err(e) => {
                let _ = tx.send(Msg::RunEnded {
                    session,
                    error: Some(e.to_string()),
                });
                return;
            }
        };
        let _ = tx.send(Msg::RunBegan);
        while let Some(event) = stream.next().await {
            if tx.send(Msg::Event(event)).is_err() {
                return;
            }
        }
        let error = stream.result().await.err().map(|e| e.to_string());
        if let Some(auto) = auto {
            auto.settle().await;
        }
        if let Some(hooks) = hooks {
            hooks.rests();
        }
        let _ = tx.send(Msg::RunEnded { session, error });
    });
    Run {
        cancel,
        leave,
        steer,
        joined: 0,
        is_turn: true,
        letters,
        has_begun: false,
    }
}

/// Carries out `/context` with the tokens `counted` last, else `/compact`. It
/// is like a run, so that esc stops it and messages wait for its end.
fn conversation_command(
    agent: Arc<Agent>,
    session: Option<SessionId>,
    counted: Option<u64>,
    tx: &mpsc::UnboundedSender<Msg>,
) -> Run {
    let (cancel, tx) = (CancellationToken::new(), tx.clone());
    let token = cancel.clone();
    tokio::spawn(async move {
        let work = async {
            match counted {
                Some(counted) => {
                    let text = chat_text::context(&agent, session, counted).await?;
                    Ok((text, None))
                }
                None => chat_text::compact(&agent, session).await,
            }
        };
        let done = tokio::select! {
            done = work => done.map(Some),
            () = token.cancelled() => Ok(None),
        };
        let error = match done {
            Ok(Some((text, now))) => {
                let _ = tx.send(Msg::Commanded(text, now));
                None
            }
            Ok(None) => None,
            Err(why) => Some(why),
        };
        let _ = tx.send(Msg::RunEnded { session, error });
    });
    Run {
        cancel,
        leave: Arc::default(),
        steer: Arc::default(),
        joined: 0,
        is_turn: false,
        letters: Vec::new(),
        has_begun: false,
    }
}

/// Gives what the person wrote to the running turn, once their hooks have
/// seen it. What it returns ends when that is done; `None` when it is.
fn give(
    steer: Arc<SteerQueue>,
    hooks: Option<Arc<crate::hooked::Hooked>>,
    messages: Vec<agentos::Steered>,
) -> Option<tokio::task::JoinHandle<()>> {
    let Some(hooks) = hooks else {
        for message in messages {
            steer.push(message);
        }
        return None;
    };
    Some(tokio::spawn(async move {
        for message in messages {
            if hooks.steered(&message.text).await {
                steer.push(message);
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    // spec: agentos-code.R-019
    #[test]
    fn the_last_words_name_the_session_and_open_it_again() {
        let agent = "opencode acp --title 'x'";
        let command = ["agentos", "code", "--agent", agent, "--session", "a-1"];
        let said = super::farewell("Fix \u{1b}]0;the login\u{7}", &command);
        assert_eq!(
            said,
            "Session: Fix ]0;the login\n\
             Go on:   agentos code --agent 'opencode acp --title '\\''x'\\''' --session a-1\n"
        );
    }
}
