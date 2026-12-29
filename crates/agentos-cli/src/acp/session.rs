//! One session of the editor: its folder, settings, conversation and agent.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos::auto_mode;
use agentos::policies::ApprovalChoice;
use agentos::session::SessionStore;
use agentos::{Agent, SessionId, SteerQueue};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::host::HostSession;
use super::records::{Record, Records, now_ms, rfc3339};
use super::rpc::{Client, RpcError, lock};
use crate::config_resolve::ResolvedConfig;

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

    fn name_and_description(self) -> (&'static str, &'static str) {
        match self {
            Self::Default => ("Default", "Asks before changes and commands"),
            Self::AcceptEdits => (
                "Accept edits",
                "Changes ordinary project files without asking, asks before commands",
            ),
            Self::Plan => ("Plan", "Only reads and plans, changes nothing"),
            Self::Auto => (
                "Auto",
                "Runs clearly safe calls by itself, asks about the rest",
            ),
        }
    }

    fn available(resolved: &ResolvedConfig) -> Vec<Self> {
        let mut modes = vec![Self::Default, Self::AcceptEdits, Self::Plan];
        if resolved.auto_mode == auto_mode::Mode::Auto {
            modes.push(Self::Auto);
        }
        modes
    }

    fn first(resolved: &ResolvedConfig) -> Self {
        match resolved.auto_mode {
            auto_mode::Mode::Auto => Self::Auto,
            _ => Self::Default,
        }
    }

    fn find(id: &str, resolved: &ResolvedConfig) -> Option<Self> {
        Self::available(resolved)
            .into_iter()
            .find(|mode| mode.id() == id)
    }
}

/// The settings a person can change in the editor.
#[derive(Debug, Clone)]
pub struct Settings {
    pub mode: Mode,
    pub model: Option<String>,
    /// Every model known, as `provider/model`.
    pub models: Vec<String>,
}

impl Settings {
    pub fn new(resolved: &ResolvedConfig, models: Vec<String>) -> Self {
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
            mode: Mode::first(resolved),
            model,
            models,
        }
    }

    /// Takes over what was chosen before, where it still exists.
    pub fn restore(&mut self, record: &Record, resolved: &ResolvedConfig) {
        if let Some(mode) = Mode::find(&record.mode, resolved) {
            self.mode = mode;
        }
        if let Some(model) = &record.model {
            if usable(model, resolved) {
                self.model = Some(model.clone());
            }
        }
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
    /// What "Always allow" covers in this session.
    pub grants: Mutex<HashSet<String>>,
    /// Name and description of each skill.
    pub skills: Vec<(String, String)>,
    agent: tokio::sync::Mutex<Option<(BuiltWith, Agent)>>,
    turn: Mutex<Option<(CancellationToken, Reach)>>,
    ended: Notify,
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
        Arc::new(Self {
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
            grants: Mutex::default(),
            agent: tokio::sync::Mutex::default(),
            turn: Mutex::default(),
            ended: Notify::new(),
        })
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
            system: self.host.system.clone(),
            updated_at_ms: now_ms(),
        };
        if let Err(error) = records.write(&record) {
            tracing::warn!(%error, "this session will not be listed");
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
        let built_with = BuiltWith {
            model: model.clone(),
            agent_name: now.agent_name.clone(),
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
            ..self.resolved.clone()
        };
        let builder = crate::build_agent_builder(
            &resolved,
            &crate::model_fallback_of(&resolved),
            Some(self.store.clone()),
            // Each turn brings its own.
            Some(Arc::new(ApprovalChoice::DenyAll)),
            None,
            Some(&self.host),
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
        if let Some((cancel, _)) = &*lock(&self.turn) {
            cancel.cancel();
        }
    }

    /// Gives a message to the running turn. `false`: none reads it any more.
    pub fn steer(&self, text: &str) -> bool {
        let turn = lock(&self.turn);
        turn.as_ref()
            .is_some_and(|(_, reach)| reach.steer.push(text))
    }

    /// Moves the running commands to the background.
    pub fn leave_commands(&self) {
        if let Some((_, reach)) = &*lock(&self.turn) {
            reach.leave.notify_waiters();
        }
    }

    /// Cancels what runs, waits for its end and lets go of everything.
    pub async fn close(&self) {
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

async fn stop_servers(agent: &Agent) {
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
    skills.retain(|(name, _)| !matches!(name.as_str(), "undo" | "mcp"));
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
