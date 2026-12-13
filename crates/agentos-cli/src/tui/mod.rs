//! `agentos` with no subcommand in a terminal: a full-screen chat with the
//! agent. The agent runs in this process; tool calls that need approval
//! show a card in the TUI; sessions are the same SQLite/PostgreSQL store
//! `agentos run --session` uses.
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
mod composer;
mod markdown;
mod theme;
mod transcript;
mod view;
mod wrap;

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agentos::session::{SessionStore, SessionSummary};
use agentos::{Agent, RunOptions, SessionId};
use agentos_core::events::AgentEvent;
use agentos_core::message::Message;
use agentos_core::permission::{ApprovalHandler, PermissionRequest};
use agentos_core::tool::SideEffect;
use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyEventKind, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::config_resolve::ResolvedConfig;
use app::{Answer, App, Effect, PendingApproval};

/// Messages from background tasks to the event loop.
enum Msg {
    AgentReady(Result<(Arc<Agent>, String), String>),
    Event(AgentEvent),
    RunEnded {
        session: Option<SessionId>,
        error: Option<String>,
    },
    SessionCreated(SessionSummary),
    Sessions(Vec<SessionSummary>),
    SessionLoaded(SessionSummary, Vec<Message>),
    ToolOutputs(SessionId, Vec<Message>),
    Models(Vec<String>),
    Approval(PendingApproval, oneshot::Sender<bool>),
    Error(String),
}

/// Asks the TUI about tool calls the policy marks `ask`.
struct TuiApproval {
    tx: mpsc::UnboundedSender<Msg>,
    next_id: Mutex<u64>,
    always: Mutex<HashSet<String>>,
    auto: std::sync::atomic::AtomicBool,
}

/// What "always allow" remembers: a shell command by its program name,
/// other tools by name.
fn always_key(request: &PermissionRequest) -> String {
    if request.tool == "shell" {
        if let Some(cmd) = request.input.get("command").and_then(|v| v.as_str()) {
            let program = cmd.split_whitespace().next().unwrap_or("");
            return format!("shell: {program}");
        }
    }
    request.tool.clone()
}

fn risk(side_effect: SideEffect) -> &'static str {
    match side_effect {
        SideEffect::ReadOnly => "reads only",
        SideEffect::MutatesWorkspace => "changes files",
        SideEffect::ExternalProcess => "runs a program",
        SideEffect::Network => "uses the network",
    }
}

#[async_trait::async_trait]
impl ApprovalHandler for TuiApproval {
    async fn request_approval(&self, request: &PermissionRequest) -> bool {
        if self.auto.load(std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        let key = always_key(request);
        if self.always.lock().expect("always set").contains(&key) {
            return true;
        }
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
            always_label: key,
        };
        if self.tx.send(Msg::Approval(pending, reply)).is_err() {
            return false;
        }
        // A dropped reply (TUI closed, run stopped) is a refusal.
        answer.await.unwrap_or(false)
    }
}

/// Restores the terminal however the TUI ends.
struct TerminalGuard {
    saved_stderr: Option<i32>,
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
            EnableBracketedPaste
        )?;
        if crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false) {
            // Tells Shift+Enter apart from Enter where the terminal can.
            let _ = crossterm::execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            );
        }
        Ok(TerminalGuard { saved_stderr })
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

fn restore_terminal() {
    let mut out = std::io::stdout();
    let _ = crossterm::execute!(
        out,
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

fn home_relative(path: &std::path::Path) -> String {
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

/// Builds the agent for `model` in the background.
fn spawn_build(
    resolved: ResolvedConfig,
    store: Option<Arc<dyn SessionStore>>,
    approval: Arc<TuiApproval>,
    tx: mpsc::UnboundedSender<Msg>,
) {
    tokio::spawn(async move {
        let fallback = crate::model_fallback_of(&resolved);
        let result = async {
            let builder =
                crate::build_agent_builder(&resolved, &fallback, store, Some(approval), None)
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
        let _ = tx.send(Msg::AgentReady(result));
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
}

pub async fn run(resolved: ResolvedConfig) -> Result<()> {
    // From here on logs go to the log file, so the store's own error lands
    // there too.
    let _guard = TerminalGuard::enter()?;
    let store = crate::open_session_store(&resolved).await;
    let sessions_off = match (
        &store,
        resolved.sessions_enabled,
        &resolved.session_database_url,
    ) {
        (Some(_), _, _) => None,
        (None, false, _) => {
            Some("sessions are off in agentos.jsonc ([sessions] enabled = false)".to_owned())
        }
        (None, true, Some(_)) => Some(format!(
            "sessions unavailable: the PostgreSQL store in AGENTOS_DATABASE_URL did not connect (details in {})",
            log_path().display()
        )),
        (None, true, None) => Some(format!(
            "sessions unavailable: could not open {} (details in {})",
            resolved.session_db.display(),
            log_path().display()
        )),
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
    let approval = Arc::new(TuiApproval {
        tx: tx.clone(),
        next_id: Mutex::new(0),
        always: Mutex::new(HashSet::new()),
        auto: std::sync::atomic::AtomicBool::new(false),
    });

    let mut app = App::new(
        home_relative(&resolved.workspace),
        git_branch(&resolved.workspace),
        resolved
            .model
            .clone()
            .unwrap_or_else(|| "no model set".into()),
        sessions_off,
    );
    let mut resolved = resolved;
    spawn_build(
        resolved.clone(),
        store.clone(),
        approval.clone(),
        tx.clone(),
    );
    load_sessions(&store, &tx);

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    terminal.clear()?;

    let mut agent: Option<Arc<Agent>> = None;
    let mut current_run: Option<Run> = None;
    // Waiting approvals: the reply channel and the "always" key of each.
    let mut replies: HashMap<u64, (oneshot::Sender<bool>, String)> = HashMap::new();
    let mut input = EventStream::new();
    let mut info = None::<view::FrameInfo>;
    terminal.draw(|f| info = Some(view::draw(f, &mut app)))?;

    loop {
        let tick = app
            .animating()
            .then(|| tokio::time::sleep(Duration::from_millis(120)));
        let mut effects: Vec<Effect> = Vec::new();
        tokio::select! {
            ev = input.next() => match ev {
                Some(Ok(Event::Key(k))) if k.kind != KeyEventKind::Release => effects = app.on_key(k),
                Some(Ok(Event::Paste(text))) => app.on_paste(&text),
                Some(Ok(Event::Mouse(m))) => {
                    let (top, owner) = info.as_ref().map(|i| (i.top, i.rendered.owner.as_slice())).unwrap_or((0, &[]));
                    let (fx, copy) = app.on_mouse(m, top, owner);
                    effects = fx;
                    if copy {
                        if let (Some(sel), Some(i)) = (app.selection, info.as_ref()) {
                            let text = selected_text(&i.rendered.lines, sel);
                            if !text.is_empty() {
                                effects.push(Effect::Copy(text));
                            }
                        }
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => break,
            },
            msg = rx.recv() => {
                if let Some(msg) = msg {
                    effects = handle_msg(&mut app, msg, &mut agent, &mut current_run, &mut replies, &store, &tx);
                    // Take everything else already waiting, then draw once.
                    while let Ok(msg) = rx.try_recv() {
                        effects.extend(handle_msg(&mut app, msg, &mut agent, &mut current_run, &mut replies, &store, &tx));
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
            for effect in effects {
                match effect {
                    Effect::Quit => quit = true,
                    Effect::Send(prompt) => match agent.clone() {
                        Some(a) => {
                            current_run = Some(start_run(
                                a,
                                prompt,
                                app.session.as_ref().map(|s| s.id),
                                store.clone(),
                                tx.clone(),
                            ))
                        }
                        None => next.extend(app.run_ended(Some("the agent is not ready".into()))),
                    },
                    Effect::Cancel => {
                        if let Some(r) = &current_run {
                            r.cancel.cancel();
                        }
                        replies.clear();
                    }
                    Effect::Answer(id, answer) => {
                        if let Some((reply, key)) = replies.remove(&id) {
                            if answer == Answer::Always {
                                approval.always.lock().expect("always set").insert(key);
                            }
                            let _ = reply.send(answer != Answer::Deny);
                        }
                    }
                    Effect::SetAutoApprove(on) => approval
                        .auto
                        .store(on, std::sync::atomic::Ordering::Relaxed),
                    Effect::NewSession => {
                        app.toast("new session: your next message starts it");
                    }
                    Effect::OpenSession(id) => {
                        if let Some(store) = store.clone() {
                            let tx = tx.clone();
                            tokio::spawn(async move {
                                let loaded = async {
                                    let summary = store.get_session(id).await?;
                                    let messages = store.load_messages(id).await?;
                                    Ok::<_, agentos::session::SessionError>((summary, messages))
                                }
                                .await;
                                let _ = tx.send(match loaded {
                                    Ok((s, m)) => Msg::SessionLoaded(s, m),
                                    Err(e) => {
                                        Msg::Error(format!("could not open the session: {e}"))
                                    }
                                });
                            });
                        }
                    }
                    Effect::LoadSessions => load_sessions(&store, &tx),
                    Effect::LoadModels => load_models(&resolved, app.model.clone(), &tx),
                    Effect::SetModel(model) => {
                        resolved.model = Some(model);
                        agent = None;
                        spawn_build(
                            resolved.clone(),
                            store.clone(),
                            approval.clone(),
                            tx.clone(),
                        );
                    }
                    Effect::Copy(text) => {
                        let n = text.chars().count();
                        if copy_to_clipboard(&text) {
                            app.toast(format!("copied {n} characters"));
                        } else {
                            app.toast("could not reach the clipboard");
                        }
                    }
                }
            }
            effects = next;
        }
        if quit {
            break;
        }
        terminal.draw(|f| info = Some(view::draw(f, &mut app)))?;
    }

    if let Some(r) = current_run {
        r.cancel.cancel();
    }
    drop(terminal);
    Ok(())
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
        out.push(wrap::slice_cols(&text, from, to).trim_end().to_owned());
    }
    out.join("\n").trim_matches('\n').to_owned()
}

fn handle_msg(
    app: &mut App,
    msg: Msg,
    agent: &mut Option<Arc<Agent>>,
    current_run: &mut Option<Run>,
    replies: &mut HashMap<u64, (oneshot::Sender<bool>, String)>,
    store: &Option<Arc<dyn SessionStore>>,
    tx: &mpsc::UnboundedSender<Msg>,
) -> Vec<Effect> {
    match msg {
        Msg::AgentReady(Ok((a, model))) => {
            *agent = Some(a);
            app.agent_ready(Ok(model))
        }
        Msg::AgentReady(Err(why)) => app.agent_ready(Err(why)),
        Msg::Event(e) => {
            app.on_event(e);
            Vec::new()
        }
        Msg::RunEnded { session, error } => {
            *current_run = None;
            replies.clear();
            if let (Some(id), Some(store)) = (session, store.clone()) {
                let tx = tx.clone();
                tokio::spawn(async move {
                    if let Ok(m) = store.load_messages(id).await {
                        let _ = tx.send(Msg::ToolOutputs(id, m));
                    }
                });
            }
            load_sessions(store, tx);
            app.run_ended(error)
        }
        Msg::SessionCreated(s) => {
            app.session_created(s);
            Vec::new()
        }
        Msg::Sessions(list) => {
            app.set_sessions(list);
            Vec::new()
        }
        Msg::SessionLoaded(s, m) => {
            app.load_session(s, m);
            Vec::new()
        }
        Msg::ToolOutputs(id, m) => {
            if app.session.as_ref().is_some_and(|s| s.id == id) {
                app.tool_outputs(&m);
            }
            Vec::new()
        }
        Msg::Models(list) => {
            app.set_models(list);
            Vec::new()
        }
        Msg::Approval(pending, reply) => {
            replies.insert(pending.id, (reply, pending.always_label.clone()));
            app.approval_requested(pending)
        }
        Msg::Error(e) => {
            app.toast(e);
            Vec::new()
        }
    }
}

fn start_run(
    agent: Arc<Agent>,
    prompt: String,
    session: Option<SessionId>,
    store: Option<Arc<dyn SessionStore>>,
    tx: mpsc::UnboundedSender<Msg>,
) -> Run {
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    tokio::spawn(async move {
        // The first message of a new conversation creates its session, so
        // the next message continues it.
        let session = match (session, &store) {
            (Some(id), _) => Some(id),
            (None, Some(store)) => {
                let title: String = prompt
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(80)
                    .collect();
                match store.create_session(&title).await {
                    Ok(id) => {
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
        let mut stream =
            match agent.stream_with_options(session, &prompt, token, RunOptions::default()) {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx.send(Msg::RunEnded {
                        session,
                        error: Some(e.to_string()),
                    });
                    return;
                }
            };
        while let Some(event) = stream.next().await {
            if tx.send(Msg::Event(event)).is_err() {
                return;
            }
        }
        let error = stream.result().await.err().map(|e| e.to_string());
        let _ = tx.send(Msg::RunEnded { session, error });
    });
    Run { cancel }
}
