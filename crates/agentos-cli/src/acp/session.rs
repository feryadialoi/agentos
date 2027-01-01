//! One session of the editor: its folder, settings, conversation and agent.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use agentos::auto_mode;
use agentos::config::ProviderKind;
use agentos::extensions::Channel;
use agentos::mcp_registration::Listener;
use agentos::policies::ApprovalChoice;
use agentos::session::SessionStore;
use agentos::{Agent, SessionId, SteerQueue, Steered};
use agentos_core::hooks::{HookNote, HookNoteKind};
use agentos_core::model::Effort;
use agentos_mcp::client::NoticeSender;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::content::Prompt;
use super::fleet;
use super::host::HostSession;
use super::mail::{Letter, Mailbox};
use super::records::{Record, Records, now_ms, rfc3339};
use super::rpc::{Client, RpcError, lock};
use crate::allowed::Allowed;
use crate::chat_text::{Loaded, for_running_turn};
use crate::config_resolve::ResolvedConfig;
use crate::hooked::{self, Hooked};

/// What the editor says it can do.
#[derive(Debug, Clone, Default)]
pub struct Abilities {
    pub reads_files: bool,
    pub writes_files: bool,
    pub forms: bool,
    pub plan_updates: bool,
    pub notices: bool,
    pub compaction: bool,
    pub terminal_auth: bool,
    /// It starts a turn when other agents wrote.
    pub mail: bool,
    /// It shows which other agents come and go.
    pub peers: bool,
    /// It writes what a hook has for the terminal to its own.
    pub terminal: bool,
    /// It shows how much of the Claude plan is used.
    pub usage: bool,
}

impl Abilities {
    pub fn read(value: &Value) -> Self {
        let on = |path: &str| value.pointer(path) == Some(&json!(true));
        let named = |path: &str| value.pointer(path).is_some_and(Value::is_object);
        Self {
            reads_files: on("/fs/readTextFile"),
            writes_files: on("/fs/writeTextFile"),
            forms: named("/elicitation/form"),
            plan_updates: named("/plan"),
            notices: named("/session/notices"),
            compaction: named("/session/compaction"),
            terminal_auth: on("/auth/terminal"),
            mail: on("/_meta/agentos/mail"),
            peers: on("/_meta/agentos/peers"),
            terminal: on("/_meta/agentos/terminal"),
            usage: on("/_meta/agentos/usage"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Default,
    AcceptEdits,
    Plan,
    Auto,
}

impl Mode {
    pub fn id(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "accept_edits",
            Self::Plan => "plan",
            Self::Auto => "auto",
        }
    }

    /// As hooks written for Claude Code know it.
    fn for_hooks(self) -> &'static str {
        match self {
            Self::AcceptEdits => "acceptEdits",
            other => other.id(),
        }
    }

    fn name_and_description(self) -> (&'static str, &'static str) {
        match self {
            Self::Default => ("Manual", "Asks before changes and commands"),
            Self::AcceptEdits => (
                "Accept edits",
                "Changes project files freely, asks before commands",
            ),
            Self::Plan => (
                "Plan",
                "Writes a spec with tasks for you to approve, changes nothing else",
            ),
            Self::Auto => (
                "Auto",
                "Runs clearly safe calls by itself, asks about the rest",
            ),
        }
    }

    pub fn available(resolved: &ResolvedConfig) -> Vec<Self> {
        let mut modes = vec![Self::Default, Self::AcceptEdits, Self::Plan];
        if resolved.chat_mode() == auto_mode::Mode::Auto {
            modes.push(Self::Auto);
        }
        modes
    }

    /// The mode of a new session. Whoever else opens one, an editor or
    /// another agent, starts auto mode by asking for it, unless the
    /// configuration does.
    fn first(resolved: &ResolvedConfig, in_our_chat: bool) -> Self {
        match resolved.auto_mode {
            Some(auto_mode::Mode::Auto) => Self::Auto,
            None if in_our_chat => Self::Auto,
            _ => Self::Default,
        }
    }

    pub fn find(id: &str, resolved: &ResolvedConfig) -> Option<Self> {
        Self::available(resolved)
            .into_iter()
            .find(|mode| mode.id() == id)
    }
}

/// The value that leaves the thinking to the model.
const AUTOMATIC: &str = "auto";

/// How hard the model can think, for the provider that `model` runs on.
fn efforts(model: Option<&str>, resolved: &ResolvedConfig) -> Vec<Effort> {
    let provider = model.and_then(|model| Some(model.split_once('/')?.0));
    let provider = provider.and_then(|name| resolved.providers.get(name));
    let mut efforts = vec![Effort::Low, Effort::Medium, Effort::High];
    let kind = provider.and_then(|provider| provider.kind.as_ref());
    if matches!(
        kind,
        Some(ProviderKind::Anthropic | ProviderKind::ClaudeCode)
    ) {
        efforts.extend([Effort::XHigh, Effort::Max]);
    }
    efforts
}

/// The settings a person can change in the editor.
#[derive(Debug, Clone)]
pub struct Settings {
    pub mode: Mode,
    /// `None`: as the model decides.
    pub effort: Option<Effort>,
    pub model: Option<String>,
    /// Every model known, as `provider/model`.
    pub models: Vec<String>,
}

impl Settings {
    pub fn new(resolved: &ResolvedConfig, models: Vec<String>, abilities: &Abilities) -> Self {
        // A bare name belongs to the only provider; the list has full ones.
        let model = resolved.model.clone().map(|model| {
            let mut names = resolved.providers.keys();
            let known = model
                .split_once('/')
                .is_some_and(|(name, _)| resolved.providers.contains_key(name));
            match (names.next(), names.next()) {
                (Some(only), None) if !known => format!("{only}/{model}"),
                _ => model,
            }
        });
        Self {
            mode: Mode::first(resolved, abilities.terminal),
            effort: None,
            model,
            models,
        }
    }

    /// Takes over what was chosen before, where it still exists.
    pub fn restore(&mut self, record: &Record, resolved: &ResolvedConfig) {
        let (model, effort) = (record.model.as_deref(), record.effort.as_deref());
        self.keep(&record.mode, model, effort, resolved);
    }

    /// The same for a session that is still open.
    pub fn keep_open(&mut self, old: &Self, resolved: &ResolvedConfig) {
        let effort = old.effort.map(Effort::as_str);
        self.keep(old.mode.id(), old.model.as_deref(), effort, resolved);
    }

    fn keep(
        &mut self,
        mode: &str,
        model: Option<&str>,
        effort: Option<&str>,
        resolved: &ResolvedConfig,
    ) {
        if let Some(mode) = Mode::find(mode, resolved) {
            self.mode = mode;
        }
        if let Some(model) = model.filter(|model| usable(model, resolved)) {
            self.model = Some(model.to_owned());
        }
        self.effort = efforts(self.model.as_deref(), resolved)
            .into_iter()
            .find(|known| Some(known.as_str()) == effort);
    }

    pub fn modes_json(&self, resolved: &ResolvedConfig) -> Value {
        let modes = Mode::available(resolved).into_iter().map(|mode| {
            let (name, description) = mode.name_and_description();
            json!({ "id": mode.id(), "name": name, "description": description })
        });
        json!({ "currentModeId": self.mode.id(), "availableModes": modes.collect::<Vec<_>>() })
    }

    pub fn options_json(&self, resolved: &ResolvedConfig) -> Value {
        let modes = Mode::available(resolved).into_iter().map(|mode| {
            let (name, description) = mode.name_and_description();
            json!({ "value": mode.id(), "name": name, "description": description })
        });
        let mut options = vec![json!({
            "id": "mode", "name": "Mode", "category": "mode", "type": "select",
            "description": "What the agent may do without asking",
            "currentValue": self.mode.id(), "options": modes.collect::<Vec<_>>(),
        })];
        if let Some(current) = &self.model {
            options.push(json!({
                "id": "model", "name": "Model", "category": "model", "type": "select",
                "currentValue": current, "options": model_choices(&self.models, current),
            }));
        }
        let mut choices = vec![json!({
            "value": AUTOMATIC, "name": "Automatic", "description": "As much as the model decides",
        })];
        choices.extend(
            efforts(self.model.as_deref(), resolved)
                .iter()
                .map(|effort| {
                    let (name, description) = match effort {
                        Effort::Low => ("Low", "Short thinking, fast answers"),
                        Effort::Medium => ("Medium", "For everyday work"),
                        Effort::High => ("High", "For hard problems, slower"),
                        Effort::XHigh => ("Xhigh", "For long work of many steps"),
                        Effort::Max => ("Max", "As much as it can, slowest and most tokens"),
                    };
                    json!({ "value": effort.as_str(), "name": name, "description": description })
                }),
        );
        options.push(json!({
            "id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
            "description": "How much the model thinks before it answers",
            "currentValue": self.effort.map_or(AUTOMATIC, Effort::as_str), "options": choices,
        }));
        json!(options)
    }

    /// Changes one option. `Err` says what is wrong with it.
    pub fn set(&mut self, id: &str, value: &str, resolved: &ResolvedConfig) -> Result<(), String> {
        match id {
            "mode" => {
                self.mode = Mode::find(value, resolved)
                    .ok_or_else(|| format!("there is no mode {value:?}"))?;
            }
            "model" => {
                let known = self.models.iter().any(|model| model == value)
                    || self.model.as_deref() == Some(value);
                if !known {
                    return Err(format!("there is no model {value:?}"));
                }
                self.model = Some(value.to_owned());
                if self
                    .effort
                    .is_some_and(|now| !efforts(Some(value), resolved).contains(&now))
                {
                    self.effort = Some(Effort::High);
                }
            }
            "effort" if value == AUTOMATIC => self.effort = None,
            "effort" => {
                let efforts = efforts(self.model.as_deref(), resolved);
                let effort = efforts.into_iter().find(|effort| effort.as_str() == value);
                self.effort = Some(effort.ok_or_else(|| format!("there is no effort {value:?}"))?);
            }
            _ => return Err(format!("there is no option {id:?}")),
        }
        Ok(())
    }
}

/// Whether the configuration has the provider of `model`.
fn usable(model: &str, resolved: &ResolvedConfig) -> bool {
    resolved.model.as_deref() == Some(model)
        || model
            .split_once('/')
            .is_some_and(|(provider, _)| resolved.providers.contains_key(provider))
}

/// One list for one provider, else a group for each.
fn model_choices(models: &[String], current: &str) -> Value {
    let mut models = models.to_vec();
    if !models.iter().any(|model| model == current) {
        models.insert(0, current.to_owned());
    }
    let mut groups: Vec<(&str, Vec<Value>)> = Vec::new();
    for spec in &models {
        let (provider, name) = spec.split_once('/').unwrap_or(("other", spec));
        let choice = json!({ "value": spec, "name": name });
        match groups.iter_mut().find(|(group, _)| *group == provider) {
            Some((_, choices)) => choices.push(choice),
            None => groups.push((provider, vec![choice])),
        }
    }
    if groups.len() == 1 {
        return groups.remove(0).1.into();
    }
    groups
        .into_iter()
        .map(|(group, options)| json!({ "group": group, "name": group, "options": options }))
        .collect()
}

/// Where the conversation is and what it is called.
#[derive(Debug, Clone, Default)]
pub struct Conversation {
    /// `None` until the first prompt.
    pub id: Option<SessionId>,
    pub title: Option<String>,
    pub title_is_theirs: bool,
}

/// What the agent of a session was built with; another one is built when it
/// changes.
#[derive(PartialEq)]
struct BuiltWith {
    model: Option<String>,
    agent_name: String,
    user_nickname: Option<String>,
}

pub struct Session {
    pub id: String,
    /// The folder as the editor names it.
    pub cwd: PathBuf,
    /// The same folder with its links resolved.
    pub root: PathBuf,
    pub client: Client,
    pub abilities: Abilities,
    pub resolved: ResolvedConfig,
    pub store: Arc<dyn SessionStore>,
    /// `None` when the conversation lives in memory only.
    pub records: Option<Records>,
    pub host: HostSession,
    pub settings: Mutex<Settings>,
    pub conversation: Mutex<Conversation>,
    /// Tokens of the latest model call.
    pub context_tokens: std::sync::atomic::AtomicU64,
    /// What "Always allow" covers.
    pub grants: Allowed,
    /// Name and description of each skill.
    pub skills: Vec<(String, String)>,
    agent: tokio::sync::Mutex<Option<(BuiltWith, Agent)>>,
    turn: Mutex<Option<(CancellationToken, Reach)>>,
    ended: Notify,
    pub mail: Mutex<Mailbox>,
    /// Takes the notices of the channel of an extension.
    notices: NoticeSender,
    /// Follows the other agents for the client, while it shows them.
    following: Mutex<Option<tokio_util::sync::DropGuard>>,
    /// Looks who comes and goes among them.
    watching: Mutex<Option<tokio_util::sync::DropGuard>>,
    /// `None` when the person has no hooks.
    pub hooks: Option<Arc<Hooked>>,
}

/// Marks the session as busy until it is dropped.
pub struct Turn {
    session: Arc<Session>,
    pub cancel: CancellationToken,
    pub reach: Reach,
}

/// What reaches a running turn from outside.
#[derive(Clone, Default)]
pub struct Reach {
    /// Messages for its next step.
    pub steer: Arc<SteerQueue>,
    /// Moves its running commands to the background.
    pub leave: Arc<Notify>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        *lock(&self.session.turn) = None;
        self.session.ended.notify_waiters();
    }
}

/// What a session is made of; the rest starts empty.
pub struct Parts {
    pub id: String,
    pub cwd: PathBuf,
    pub root: PathBuf,
    pub client: Client,
    pub abilities: Abilities,
    pub resolved: ResolvedConfig,
    pub store: Arc<dyn SessionStore>,
    pub records: Option<Records>,
    pub host: HostSession,
    pub settings: Settings,
    pub conversation: Conversation,
}

impl Session {
    pub fn new(parts: Parts) -> Arc<Self> {
        let planning = parts.settings.mode == Mode::Plan;
        parts.host.planning.store(planning, Ordering::SeqCst);
        let file = parts.records.as_ref().and_then(|all| all.mail(&parts.id));
        let (notices, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let grants = Allowed::of(&parts.root);
        let session = Arc::new_cyclic(|session: &Weak<Self>| Self {
            hooks: hooks(&parts, session),
            mail: Mutex::new(Mailbox::open(file)),
            notices,
            following: Mutex::default(),
            watching: Mutex::default(),
            skills: skills(&parts.resolved),
            id: parts.id,
            cwd: parts.cwd,
            root: parts.root,
            client: parts.client,
            abilities: parts.abilities,
            resolved: parts.resolved,
            store: parts.store,
            records: parts.records,
            host: parts.host,
            settings: Mutex::new(parts.settings),
            conversation: Mutex::new(parts.conversation),
            context_tokens: std::sync::atomic::AtomicU64::new(0),
            grants,
            agent: tokio::sync::Mutex::default(),
            turn: Mutex::default(),
            ended: Notify::new(),
        });
        // Its own tools know it from here on; this is the only place.
        let _ = session.host.session.set(Arc::downgrade(&session));
        // Ends with the session, which holds the other end.
        let weak = Arc::downgrade(&session);
        tokio::spawn(async move {
            while let Some(notice) = heard.recv().await {
                let letter = Letter::of(&notice);
                if let Some((session, letter)) = weak.upgrade().zip(letter) {
                    session.mail_arrived(letter);
                }
            }
        });
        session
    }

    /// Goes on from `old`, the same session, which is closed: what "always"
    /// covers and the messages of other agents stay. Returns what is
    /// different now, for the person.
    pub fn take_over(&self, old: &Self) -> String {
        self.grants.take_over(&old.grants);
        *lock(&self.mail) = std::mem::take(&mut *lock(&old.mail));
        let loaded = |session: &Self| Loaded::new(&session.resolved, &session.skills);
        loaded(old).changes(&loaded(self))
    }

    /// Another agent wrote: the running turn reads it at its next step, else
    /// the client starts one for it.
    fn mail_arrived(&self, letter: Letter) {
        let letter = match self.channel() {
            Some(channel) => letter.answered_through(&channel.server),
            None => letter,
        };
        let text = letter.for_model();
        {
            let mut mail = lock(&self.mail);
            // In the file first: the channel does not send it again.
            mail.arrived(letter);
            if !mail.is_held() && self.steer(text.as_str()) {
                mail.given(1);
                return;
            }
        }
        self.tell_mail();
    }

    /// Tells the client which messages of other agents wait, also that none
    /// does any more.
    pub fn tell_mail(&self) {
        let (from, held) = {
            let mail = lock(&self.mail);
            let from = mail.waiting().iter().map(|letter| letter.from.clone());
            (from.collect::<Vec<_>>(), mail.is_held())
        };
        if self.abilities.mail {
            if self.channel().is_some() {
                let news = json!({ "sessionId": self.id, "from": from, "held": held });
                self.client.notify("_agentos/mail", &news);
            }
        } else if let Some(first) = from.first() {
            let title = format!("A message from {first} is waiting");
            self.tell(
                "info",
                &title,
                "The agent reads it with your next message.",
                false,
            );
        }
    }

    /// The server through which other agents write to this session.
    fn channel(&self) -> Option<&Channel> {
        self.resolved.extensions.channel()
    }

    /// The other agents, for the person at the client.
    pub async fn fleet(&self) -> Result<Value, RpcError> {
        let channel = self
            .channel()
            .ok_or_else(|| RpcError::invalid("no extension connects this agent to others"))?;
        let agent = self.agent().await?;
        let me = lock(&self.mail).address.clone();
        let agents = fleet::agents(&agent, &channel.server, me.as_deref()).await;
        let agents = agents.map_err(RpcError::internal)?;
        Ok(json!({ "sessionId": self.id, "me": me, "agents": agents }))
    }

    /// Sends news of the other agents by itself, or stops that.
    pub fn follow_fleet(self: &Arc<Self>, on: bool) {
        let mut following = lock(&self.following);
        if !on {
            *following = None;
        }
        let entry = self
            .channel()
            .and_then(|channel| self.resolved.mcp_servers.get(&channel.server));
        let Some(entry) = entry.filter(|_| on && following.is_none()) else {
            return;
        };
        let stop = CancellationToken::new();
        *following = Some(stop.clone().drop_guard());
        let (entry, weak) = (entry.clone(), Arc::downgrade(self));
        tokio::spawn(stop.run_until_cancelled_owned(async move {
            let look = || async {
                let Some(session) = weak.upgrade() else {
                    return false;
                };
                if let Ok(now) = session.fleet().await {
                    session.client.notify("_agentos/fleet", &now);
                }
                true
            };
            fleet::on_news(&entry, look).await;
        }));
    }

    /// Tells the client which other agents come and go, as long as this
    /// session is open. Nothing of it is for the model.
    pub async fn watch_agents(self: &Arc<Self>) {
        let entry = self
            .channel()
            .and_then(|channel| self.resolved.mcp_servers.get(&channel.server));
        let Some(entry) = entry.filter(|_| self.abilities.peers).cloned() else {
            return;
        };
        let Some(mut known) = self.other_agents().await else {
            return;
        };
        let stop = CancellationToken::new();
        *lock(&self.watching) = Some(stop.clone().drop_guard());
        let weak = Arc::downgrade(self);
        tokio::spawn(stop.run_until_cancelled_owned(async move {
            let news = Notify::new();
            let tell = async {
                loop {
                    news.notified().await;
                    tokio::time::sleep(fleet::CAME_BACK).await;
                    let Some(session) = weak.upgrade() else {
                        return;
                    };
                    let Some(now) = session.other_agents().await else {
                        continue;
                    };
                    if now != known {
                        let joined: Vec<_> = now.difference(&known).collect();
                        let left: Vec<_> = known.difference(&now).collect();
                        let moved = json!({
                            "sessionId": session.id, "joined": joined, "left": left,
                        });
                        session.client.notify("_agentos/peers", &moved);
                        known = now;
                    }
                }
            };
            tokio::select! {
                () = fleet::follow_sessions(&entry, &news) => {}
                () = tell => {}
            }
        }));
    }

    /// `None` when FleetOS does not answer.
    async fn other_agents(&self) -> Option<BTreeSet<String>> {
        let server = &self.channel()?.server;
        let agent = self.agent().await.ok()?;
        let me = lock(&self.mail).address.clone();
        fleet::names(&agent, server, me.as_deref()).await.ok()
    }

    /// Sends a message of the person to another agent.
    pub async fn write_to(&self, to: &str, text: &str) -> Result<Value, RpcError> {
        let channel = self
            .channel()
            .ok_or_else(|| RpcError::invalid("no extension connects this agent to others"))?;
        let agent = self.agent().await?;
        let sent = fleet::send(&agent, &channel.server, to, text).await;
        sent.map(|()| json!({})).map_err(RpcError::internal)
    }

    pub fn update(&self, update: &Value) {
        self.client.update(&self.id, update);
    }

    /// Tells the person something that is not an answer of the agent. An
    /// editor without notices gets it as a line of text when it matters.
    pub fn tell(&self, severity: &str, title: &str, description: &str, matters: bool) {
        let description = agentos_core::secrets::redact(description);
        if self.abilities.notices {
            self.update(&json!({
                "sessionUpdate": "notice", "severity": severity,
                "title": title, "description": description,
            }));
        } else if matters {
            self.say(&format!("{title}: {description}\n\n"));
        }
    }

    /// Shows what a hook has for the person.
    pub fn show_hook(&self, note: &HookNote) {
        if note.kind == HookNoteKind::Terminal {
            if self.abilities.terminal {
                let news = json!({ "sessionId": self.id, "sequence": note.text });
                self.client.notify("_agentos/terminal", &news);
            }
            return;
        }
        let (title, is_warning) = hooked::words(note);
        let severity = if is_warning { "warning" } else { "info" };
        self.tell(severity, &title, &note.text, true);
    }

    pub fn say(&self, text: &str) {
        self.update(&json!({
            "sessionUpdate": "agent_message_chunk",
            "messageId": uuid::Uuid::new_v4().to_string(),
            "content": super::content::text_block(text),
        }));
    }

    pub fn mode(&self) -> Mode {
        lock(&self.settings).mode
    }

    pub fn effort(&self) -> Option<Effort> {
        lock(&self.settings).effort
    }

    /// Modes and options for a response.
    pub fn setup_json(&self) -> Value {
        let settings = lock(&self.settings);
        json!({
            "modes": settings.modes_json(&self.resolved),
            "configOptions": settings.options_json(&self.resolved),
        })
    }

    pub fn options_json(&self) -> Value {
        lock(&self.settings).options_json(&self.resolved)
    }

    /// Changes an option and tells the editor about the other form of it.
    pub fn set(&self, id: &str, value: &str) -> Result<(), RpcError> {
        {
            let mut settings = lock(&self.settings);
            settings
                .set(id, value, &self.resolved)
                .map_err(RpcError::invalid)?;
            let planning = settings.mode == Mode::Plan;
            self.host.planning.store(planning, Ordering::SeqCst);
        }
        self.save();
        Ok(())
    }

    /// Tells the client the mode, after a change that it did not make.
    pub fn tell_mode(&self) {
        self.update(&json!({
            "sessionUpdate": "current_mode_update", "currentModeId": self.mode().id(),
        }));
        self.update(&json!({
            "sessionUpdate": "config_option_update", "configOptions": self.options_json(),
        }));
    }

    /// Writes the record, once there is a conversation.
    pub fn save(&self) {
        let Some(records) = &self.records else {
            return;
        };
        let conversation = lock(&self.conversation).clone();
        let (Some(id), Some(title)) = (conversation.id, conversation.title) else {
            return;
        };
        let settings = lock(&self.settings).clone();
        let record = Record {
            id: self.id.clone(),
            cwd: self.cwd.clone(),
            conversation: id,
            title,
            title_is_theirs: conversation.title_is_theirs,
            mode: settings.mode.id().into(),
            model: settings.model,
            effort: settings.effort.map(|effort| effort.as_str().to_owned()),
            system: self.host.system.clone(),
            updated_at_ms: now_ms(),
        };
        if let Err(error) = records.write(&record) {
            tracing::warn!(%error, "this session will not be listed");
        }
        let mail = lock(&self.mail);
        if mail.address.is_some() {
            mail.save();
        }
    }

    /// The stored conversation, made at the first prompt.
    pub async fn conversation(&self, prompt: &str) -> Result<SessionId, RpcError> {
        if let Some(id) = lock(&self.conversation).id {
            return Ok(id);
        }
        let title = title_of(prompt);
        let id = self
            .store
            .create_session(&title)
            .await
            .map_err(|error| RpcError::internal(format!("saving the conversation: {error}")))?;
        let new_title = {
            let mut conversation = lock(&self.conversation);
            conversation.id = Some(id);
            match conversation.title {
                Some(_) => None,
                None => {
                    conversation.title = Some(title.clone());
                    Some(title)
                }
            }
        };
        self.save();
        if let Some(title) = new_title {
            self.update(&json!({
                "sessionUpdate": "session_info_update",
                "title": title, "updatedAt": rfc3339(now_ms()),
            }));
        }
        Ok(id)
    }

    /// The agent for the chosen model. Connects the tool servers, which can
    /// take a while the first time.
    pub async fn agent(&self) -> Result<Agent, RpcError> {
        let model = lock(&self.settings).model.clone();
        let mut held = self.agent.lock().await;
        // The nicknames as they are now: `/config` changes them while this
        // session is open. A file that does not load changes nothing.
        let folder = Some(self.resolved.workspace.clone());
        let now = ResolvedConfig::resolve(folder, None, None, false, false);
        let now = now.as_ref().unwrap_or(&self.resolved);
        // The name of the start, until `/config` gives another one.
        let started_as = self.resolved.nickname.as_ref();
        let started_as = started_as.filter(|_| now.agent_name == self.resolved.agent_name);
        let built_with = BuiltWith {
            model: model.clone(),
            agent_name: started_as.unwrap_or(&now.agent_name).clone(),
            user_nickname: now.user_nickname.clone(),
        };
        if let Some((with, agent)) = &*held {
            if *with == built_with {
                return Ok(agent.clone());
            }
        }
        let resolved = ResolvedConfig {
            model,
            agent_name: built_with.agent_name.clone(),
            user_nickname: built_with.user_nickname.clone(),
            is_chat: true,
            ..self.resolved.clone()
        };
        let mut host = self.host.clone();
        if self.channel().is_some() {
            // Its name is free again only when the old connection is gone.
            if let Some((_, old)) = held.take() {
                stop_servers(&old).await;
            }
            host.servers.listener = Some(Listener {
                notices: self.notices.clone(),
                address: lock(&self.mail).address.clone(),
            });
        }
        let builder = crate::build_agent_builder(
            &resolved,
            &crate::model_fallback_of(&resolved),
            Some(self.store.clone()),
            // Each turn brings its own.
            Some(Arc::new(ApprovalChoice::DenyAll)),
            None,
            Some(&host),
            None,
        )
        .await
        .map_err(|error| RpcError::internal(format!("{error:#}")))?;
        // Only its owner has the editor open.
        let agent = builder
            .owner_runs(true)
            .build()
            .map_err(|error| RpcError::internal(format!("building the agent: {error}")))?;
        if let Some((_, old)) = held.replace((built_with, agent.clone())) {
            stop_servers(&old).await;
        }
        if let Some(channel) = self.channel() {
            if let Some(address) = fleet::address(&agent, &channel.server).await {
                // A connection made again keeps the name.
                if let Some(hub) = agent.mcp_hub() {
                    let env = channel.env_for(Some(&address));
                    hub.listen(&channel.server, env, self.notices.clone());
                }
                lock(&self.mail).address = Some(address);
                self.save();
            }
        }
        for problem in &resolved.extensions.warnings {
            self.tell("warning", "An extension is not used", problem, false);
        }
        for problem in &resolved.hooks.warnings {
            self.tell("warning", "Not every hook runs", problem, false);
        }
        for (name, health) in self.servers(&agent) {
            if let Err(problem) = health {
                let title = format!("The MCP server {name} is not connected");
                self.tell("warning", &title, &problem, false);
            }
        }
        Ok(agent)
    }

    /// Each tool server with its number of tools, or why it has none.
    pub fn servers(&self, agent: &Agent) -> Vec<(String, Result<usize, String>)> {
        let own = self.resolved.mcp_servers.keys();
        crate::chat_text::servers(agent, own.chain(self.host.servers.servers.keys()))
    }

    /// Searches the memory for the person at the client.
    pub async fn recall(&self, query: &str) -> Result<Value, RpcError> {
        let agent = self.agent().await?;
        let answer = crate::chat_text::recall(&agent, query).await;
        let answer = answer.map_err(RpcError::internal)?;
        Ok(json!({ "answer": answer }))
    }

    /// The tool servers for a client that manages them. `change` first
    /// connects one again (`true`) or switches it off.
    pub async fn manage_servers(&self, change: Option<(&str, bool)>) -> Result<Value, RpcError> {
        let agent = self.agent().await?;
        let hosted = &self.host.servers.servers;
        if let Some((name, on)) = change {
            let entry = hosted.get(name).or(self.resolved.mcp_servers.get(name));
            let entry = entry
                .ok_or_else(|| RpcError::invalid(format!("there is no MCP server {name:?}")))?;
            crate::chat_text::switch_server(&agent, name, entry, on).await;
        }
        let names = self.resolved.mcp_servers.keys().chain(hosted.keys());
        let servers = crate::chat_text::server_list(&agent, names).await;
        Ok(json!({ "servers": servers }))
    }

    /// Starts a sign-in to a tool server and returns the page for it. How it
    /// went comes as an `_agentos/servers` notification.
    pub async fn sign_in(self: &Arc<Self>, name: &str) -> Result<Value, RpcError> {
        let hosted = &self.host.servers.servers;
        let entry = hosted.get(name).or(self.resolved.mcp_servers.get(name));
        let entry = entry
            .ok_or_else(|| RpcError::invalid(format!("there is no MCP server {name:?}")))?
            .clone();
        let agent = self.agent().await?;
        let begun = crate::mcp_sign_in::start(name, &entry, agent.workspace()).await;
        let begun = begun.map_err(RpcError::internal)?;
        let url = begun.url.clone();
        let (session, name) = (self.clone(), name.to_owned());
        tokio::spawn(async move {
            let failed = begun.finish().await.err();
            let now = session.manage_servers(Some((&name, true))).await;
            let mut news = now.unwrap_or_default();
            news["sessionId"] = json!(session.id);
            news["failed"] = json!(failed.map(|why| format!("could not sign in to {name}: {why}")));
            session.client.notify("_agentos/servers", &news);
        });
        Ok(json!({ "url": url }))
    }

    /// Starts a turn; an error while another one runs.
    pub fn begin(self: &Arc<Self>) -> Result<Turn, RpcError> {
        let mut turn = lock(&self.turn);
        if turn.is_some() {
            return Err(RpcError::new(
                super::rpc::INVALID_REQUEST,
                "this session is still answering the last prompt",
            ));
        }
        let cancel = CancellationToken::new();
        let reach = Reach::default();
        *turn = Some((cancel.clone(), reach.clone()));
        Ok(Turn {
            session: self.clone(),
            cancel,
            reach,
        })
    }

    pub fn cancel(&self) {
        if let Some((cancel, reach)) = &*lock(&self.turn) {
            // What it has not read goes back to the person, so it must not
            // read it while it stops.
            reach.steer.close();
            cancel.cancel();
        }
    }

    /// Gives a message to the running turn. `false`: none reads it any more.
    pub fn steer(&self, message: impl Into<Steered>) -> bool {
        let turn = lock(&self.turn);
        turn.as_ref()
            .is_some_and(|(_, reach)| reach.steer.push(message))
    }

    /// [`Session::steer`] with what the person wrote.
    pub fn steer_said(&self, said: Prompt) -> bool {
        self.steer(for_running_turn(said.written, said.images, &self.skills))
    }

    /// The same, once their hooks have seen it.
    pub async fn steer_checked(&self, said: Prompt) -> bool {
        if let Some(hooks) = &self.hooks {
            if !hooks.steered(&said.written).await {
                return false;
            }
        }
        self.steer_said(said)
    }

    /// Moves the running commands to the background.
    pub fn leave_commands(&self) {
        if let Some((_, reach)) = &*lock(&self.turn) {
            reach.leave.notify_waiters();
        }
    }

    /// Cancels what runs, waits for its end and lets go of everything.
    /// `reason` is for the hooks.
    pub async fn close(&self, reason: &'static str) {
        *lock(&self.following) = None;
        self.cancel();
        loop {
            let ended = self.ended.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            if lock(&self.turn).is_none() {
                break;
            }
            ended.await;
        }
        if let Some(hooks) = &self.hooks {
            hooks.end(reason).await;
        }
        if let Some((_, agent)) = self.agent.lock().await.take() {
            stop_servers(&agent).await;
        }
    }

    pub fn commands_json(&self) -> Value {
        let mut commands = vec![
            json!({
                "name": "undo",
                "description": "Take back the file changes of the last run that changed files",
            }),
            json!({ "name": "mcp", "description": "Show the connected tool servers" }),
            json!({ "name": "context", "description": "Show what fills the context" }),
            json!({
                "name": "compact",
                "description": "Go on with a summary of the conversation",
            }),
        ];
        commands.extend(self.skills.iter().map(|(name, description)| {
            json!({
                "name": name, "description": description,
                "input": { "hint": "what to do with this skill" },
            })
        }));
        json!({ "sessionUpdate": "available_commands_update", "availableCommands": commands })
    }
}

/// The hooks of the session that is made of `parts`.
fn hooks(parts: &Parts, session: &Weak<Session>) -> Option<Arc<Hooked>> {
    let (moded, told) = (session.clone(), session.clone());
    let mode = move || {
        let mode = moded.upgrade().map(|session| session.mode());
        mode.unwrap_or(Mode::Default).for_hooks()
    };
    let tell = move |note| {
        if let Some(session) = told.upgrade() {
            session.show_hook(&note);
        }
    };
    Hooked::new(
        &parts.resolved,
        parts.id.clone(),
        parts.host.servers.servers.keys().cloned(),
        Box::new(mode),
        Box::new(tell),
    )
}

pub async fn stop_servers(agent: &Agent) {
    let Some(hub) = agent.mcp_hub() else {
        return;
    };
    let stopping = hub.clients().into_iter().map(|client| client.shutdown());
    let all = futures::future::join_all(stopping);
    let _ = tokio::time::timeout(Duration::from_secs(1), all).await;
}

/// The first line of a prompt, as a title.
fn title_of(prompt: &str) -> String {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("New session");
    let line = agentos_core::secrets::redact(line);
    match line.char_indices().nth(80) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line.into_owned(),
    }
}

fn skills(resolved: &ResolvedConfig) -> Vec<(String, String)> {
    let mut skills = crate::chat_text::skills(resolved);
    // The commands of this program come first.
    skills.retain(|(name, _)| !matches!(name.as_str(), "undo" | "mcp" | "context" | "compact"));
    skills
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_of_several_providers_come_in_groups() {
        let models = ["a/one".to_owned(), "a/two".into()];
        let flat = model_choices(&models, "a/one");
        assert_eq!(flat[1], json!({ "value": "a/two", "name": "two" }));
        // The current one is always there.
        let grouped = model_choices(&models, "b/x/y");
        assert_eq!(grouped[0]["group"], "b");
        assert_eq!(grouped[0]["options"][0]["name"], "x/y");
        assert_eq!(grouped[1]["options"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_title_is_one_short_line() {
        assert_eq!(title_of("\n  fix it \nplease"), "fix it");
        assert_eq!(title_of(&"é".repeat(200)).chars().count(), 81);
    }
}
