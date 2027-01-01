//! The hooks of one session, as the chat, the ACP server and `agentos run`
//! use them (`specs/hooks.md`).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use agentos::hooks::{OfSession, Session};
use agentos_core::hooks::{
    HookEvent, HookNote, HookNoteKind, HookOutcome, HookedCall, Hooks, for_model,
};
use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use tokio::task::AbortHandle;

use crate::config_resolve::ResolvedConfig;

/// How long the agent waits for the person before `idle_prompt`.
const IDLE: Duration = Duration::from_secs(60);

/// How long a session that closes waits for the hooks of its start.
const START_BEFORE_END: Duration = Duration::from_millis(1500);

pub type Tell = Box<dyn Fn(HookNote) + Send + Sync>;

/// What SessionStart adds for the model.
type Started = Shared<BoxFuture<'static, Vec<String>>>;

pub struct Hooked {
    hooks: Arc<OfSession>,
    tell: Tell,
    /// Until the first message takes it.
    started: Mutex<Option<Started>>,
    /// Tells that the agent waits, when it has waited long enough.
    waiting: Mutex<Option<AbortHandle>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Hooked {
    /// `None` when the person has no hooks. `servers` are the MCP servers
    /// beside those of the configuration.
    pub fn new(
        resolved: &ResolvedConfig,
        id: String,
        servers: impl IntoIterator<Item = String>,
        mode: Box<dyn Fn() -> &'static str + Send + Sync>,
        tell: Tell,
    ) -> Option<Arc<Self>> {
        let folder = &resolved.workspace;
        let session = Session {
            id,
            folder: folder.canonicalize().unwrap_or_else(|_| folder.clone()),
            model: resolved.model.clone().unwrap_or_default(),
            servers: resolved
                .mcp_servers
                .keys()
                .cloned()
                .chain(servers)
                .collect(),
            mode,
        };
        let hooks = OfSession::new(resolved.hooks.clone(), session)?;
        Some(Arc::new(Self {
            hooks,
            tell,
            started: Mutex::default(),
            waiting: Mutex::default(),
        }))
    }

    /// For the calls and the end of a turn.
    pub fn of_turn(&self) -> Arc<dyn Hooks> {
        self.hooks.clone()
    }

    async fn at(&self, event: HookEvent) -> HookOutcome {
        let mut outcome = self.hooks.run(&event).await;
        for note in std::mem::take(&mut outcome.notes) {
            (self.tell)(note);
        }
        outcome
    }

    /// The session opens: `startup` or `resume`. The first message waits for
    /// the end of these hooks.
    pub fn start(self: &Arc<Self>, source: &'static str) {
        let hooked = self.clone();
        let running = tokio::spawn(async move {
            let outcome = hooked.at(HookEvent::SessionStart { source }).await;
            outcome.context
        });
        let started = running.map(Result::unwrap_or_default).boxed().shared();
        *lock(&self.started) = Some(started);
    }

    /// A turn begins, with what the person wrote for it. Returns what the
    /// model gets beside that, or `None` when a hook stopped the message.
    pub async fn submitted(&self, prompt: Option<&str>) -> Option<Vec<String>> {
        self.works();
        let started = lock(&self.started).clone();
        let mut context = match started {
            Some(started) => started.await,
            None => Vec::new(),
        };
        if let Some(prompt) = prompt {
            context.extend(self.allowed(prompt).await?);
        }
        *lock(&self.started) = None;
        Some(context.iter().map(|text| for_model(text)).collect())
    }

    /// The person wrote while the agent works. Returns whether it may read
    /// that; what the hooks add comes with its next tool call.
    pub async fn steered(&self, text: &str) -> bool {
        let context = self.allowed(text).await;
        let may = context.is_some();
        self.hooks.add_later(context.unwrap_or_default());
        may
    }

    async fn allowed(&self, prompt: &str) -> Option<Vec<String>> {
        let prompt = prompt.to_owned();
        let outcome = self.at(HookEvent::UserPromptSubmit { prompt }).await;
        (outcome.block.is_none() && !outcome.end).then_some(outcome.context)
    }

    /// The person has to decide about a call of `tool`.
    pub fn asks(self: &Arc<Self>, tool: &str) {
        let message = format!("AgentOS needs your permission to use {tool}");
        let hooked = self.clone();
        tokio::spawn(async move {
            let kind = "permission_prompt";
            hooked.at(HookEvent::Notification { kind, message }).await;
        });
    }

    /// What the hooks answer for the person about `call`, which has a card:
    /// allowed, or not and why. Never ready when they leave it to the person.
    pub async fn decides(&self, call: HookedCall) -> Result<(), String> {
        let outcome = self.at(HookEvent::PermissionRequest(call)).await;
        match (outcome.block, outcome.allow) {
            (Some(why), _) => Err(why),
            (None, true) => Ok(()),
            (None, false) => std::future::pending().await,
        }
    }

    /// The new conversation is stored under `id`.
    pub fn is_stored_as(&self, id: String) {
        self.hooks.is_stored_as(id);
    }

    fn works(&self) {
        if let Some(waiting) = lock(&self.waiting).take() {
            waiting.abort();
        }
    }

    /// The turn is over: from here on the agent waits for the person.
    pub fn rests(self: &Arc<Self>) {
        let hooked = Arc::downgrade(self);
        let waiting = tokio::spawn(async move {
            tokio::time::sleep(IDLE).await;
            if let Some(hooked) = hooked.upgrade() {
                let kind = "idle_prompt";
                let message = "AgentOS is waiting for your input".to_owned();
                hooked.at(HookEvent::Notification { kind, message }).await;
            }
        });
        self.works();
        *lock(&self.waiting) = Some(waiting.abort_handle());
    }

    /// The session closes. One that has just opened ends after the hooks of
    /// its start, unless they take long.
    pub async fn end(&self, reason: &'static str) {
        self.works();
        let started = lock(&self.started).take();
        if let Some(started) = started {
            let _ = tokio::time::timeout(START_BEFORE_END, started).await;
        }
        self.at(HookEvent::SessionEnd { reason }).await;
    }
}

/// A note in words for the person, and whether it is a warning.
pub fn words(note: &HookNote) -> (String, bool) {
    let command = note.command.lines().next().unwrap_or_default();
    let command = match command.char_indices().nth(60) {
        Some((end, _)) => format!("{}…", &command[..end]),
        None => command.to_owned(),
    };
    let what = match (note.kind, note.event.as_str()) {
        (HookNoteKind::Blocked, "UserPromptSubmit") => "stopped your message",
        (HookNoteKind::Blocked, "PreToolUse" | "PermissionRequest") => "stopped the call",
        (HookNoteKind::Blocked, "Stop") => "wants the agent to go on",
        (HookNoteKind::Blocked, _) => "objects",
        (HookNoteKind::Ended, _) => "ended the turn",
        (HookNoteKind::Failed, _) => "failed",
        (HookNoteKind::Message | HookNoteKind::Terminal, _) => "says",
    };
    let title = match command.as_str() {
        // Of several together.
        "" => format!("The {} hooks {what}", note.event),
        command => format!("The {} hook `{command}` {what}", note.event),
    };
    (title, note.kind != HookNoteKind::Message)
}
