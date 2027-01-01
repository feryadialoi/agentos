//! `agentos acp`: AgentOS as the agent inside a code editor, over the Agent
//! Client Protocol (version 1), one JSON-RPC message per line.

pub mod content;
pub mod describe;
pub(crate) mod fleet;
pub mod host;
pub mod mail;
pub mod plan;
pub(crate) mod records;
pub(crate) mod rpc;
mod session;
mod setup;
mod turn;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos::session::SessionStore;
use agentos::session::memory::MemoryStore;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use self::content::Prompt;
use self::host::{AskUser, EditorFiles, HostSession, SystemPrompt};
use self::records::{Record, Records, now_ms, rfc3339, same_folder};
use self::rpc::{AUTH_REQUIRED, Client, INVALID_REQUEST, RpcError, lock};
pub(crate) use self::session::stop_servers;
use self::session::{Abilities, Conversation, Parts, Session, Settings};
use self::setup::SignIn;
use crate::config_resolve::ResolvedConfig;

#[cfg(test)]
pub use self::content::ATTACHED;
pub use self::content::written;
pub use self::setup::run as setup;

const PARSE_ERROR: i64 = -32700;
const METHOD_NOT_FOUND: i64 = -32601;
/// How long a new session waits for the lists of models.
const MODELS_WAIT: Duration = Duration::from_millis(2500);
/// How long running turns get to end when the editor goes away.
const LAST_WAIT: Duration = Duration::from_secs(4);

struct Server {
    client: Client,
    /// The name of the agent that it was started with.
    nickname: Option<String>,
    /// `None` before `initialize`.
    abilities: Mutex<Option<Abilities>>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    records: Records,
    /// Open session stores by where they are.
    stores: tokio::sync::Mutex<HashMap<String, Arc<dyn SessionStore>>>,
    /// The models of each set of providers.
    models: Mutex<HashMap<String, Vec<String>>>,
    /// Requests of the editor without an answer yet.
    open: Mutex<HashMap<String, CancellationToken>>,
}

/// Serves the editor until it closes the connection. `nickname` names the
/// agent instead of the configuration.
pub async fn serve(nickname: Option<String>) -> anyhow::Result<()> {
    let (client, mut incoming) = Client::connect()?;
    agentos_core::secrets::register_process_env();
    let server = Arc::new(Server {
        client: client.clone(),
        nickname,
        abilities: Mutex::default(),
        sessions: Mutex::default(),
        records: Records::open(),
        stores: tokio::sync::Mutex::default(),
        models: Mutex::default(),
        open: Mutex::default(),
    });
    let stop = crate::shutdown_signal();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            line = incoming.recv() => match line {
                Some(line) => server.message(&line),
                None => break,
            },
            () = &mut stop => break,
            () = client.gone() => break,
        }
    }
    let sessions: Vec<_> = lock(&server.sessions).drain().map(|(_, s)| s).collect();
    let closing = sessions
        .iter()
        .map(|session| session.close("prompt_input_exit"));
    let closing = futures::future::join_all(closing);
    let _ = tokio::time::timeout(LAST_WAIT, closing).await;
    let _ = tokio::time::timeout(Duration::from_millis(500), client.flush()).await;
    // Nothing may hold up the end, such as a read that never returns.
    std::process::exit(0)
}

/// Whether a message answered inline or in a task of its own.
enum Done {
    Now(Result<Value, RpcError>),
    Later,
}

impl Server {
    fn message(self: &Arc<Self>, line: &[u8]) {
        let message: Value = match serde_json::from_slice(line) {
            Ok(message) => message,
            Err(error) => {
                let error = RpcError::new(PARSE_ERROR, format!("not JSON: {error}"));
                return self.client.respond(&Value::Null, Err(error));
            }
        };
        let id = message
            .get("id")
            .filter(|id| id.is_string() || id.is_number() || id.is_null());
        let Some(method) = message.get("method") else {
            if id.is_some() && (message.get("result").or(message.get("error"))).is_some() {
                return self.client.answered(&message);
            }
            let error = RpcError::new(INVALID_REQUEST, "this is not a JSON-RPC message");
            return self.client.respond(id.unwrap_or(&Value::Null), Err(error));
        };
        let params = message.get("params").cloned().unwrap_or(json!({}));
        let (Some(method), true, true) = (
            method.as_str(),
            params.is_object(),
            message["jsonrpc"] == "2.0" && message.get("id").is_none() == id.is_none(),
        ) else {
            let error = RpcError::new(INVALID_REQUEST, "this is not a JSON-RPC request");
            return self.client.respond(id.unwrap_or(&Value::Null), Err(error));
        };
        match id {
            None => self.notification(method, &params),
            Some(id) => {
                if let Done::Now(result) = self.request(id, method, params) {
                    self.client.respond(id, result);
                }
            }
        }
    }

    fn notification(&self, method: &str, params: &Value) {
        match method {
            "session/cancel" => {
                if let Some(session) = params["sessionId"].as_str().and_then(|id| self.live(id)) {
                    session.cancel();
                }
            }
            "$/cancel_request" => {
                if let Some(open) = lock(&self.open).get(&params["requestId"].to_string()) {
                    open.cancel();
                }
            }
            _ => {}
        }
    }

    /// Handles a request. What must happen in the order of the messages
    /// happens here; the rest goes on in a task.
    fn request(self: &Arc<Self>, id: &Value, method: &str, params: Value) -> Done {
        if method == "initialize" {
            return Done::Now(self.initialize(&params));
        }
        let Some(abilities) = lock(&self.abilities).clone() else {
            return Done::Now(Err(RpcError::new(
                INVALID_REQUEST,
                "the first request must be initialize",
            )));
        };
        match method {
            "session/set_mode" => {
                let done = self.live_of(&params).and_then(|session| {
                    session.set("mode", text(&params, "modeId")?)?;
                    // The same setting is also an option.
                    session.update(&json!({
                        "sessionUpdate": "config_option_update",
                        "configOptions": session.options_json(),
                    }));
                    Ok(json!({}))
                });
                return Done::Now(done);
            }
            "session/set_config_option" => {
                let done = self.live_of(&params).and_then(|session| {
                    let option = text(&params, "configId")?;
                    session.set(option, text(&params, "value")?)?;
                    if option == "mode" {
                        session.update(&json!({
                            "sessionUpdate": "current_mode_update",
                            "currentModeId": session.mode().id(),
                        }));
                    }
                    Ok(json!({ "configOptions": session.options_json() }))
                });
                return Done::Now(done);
            }
            // Not in the protocol: `_meta` of the capabilities names them.
            "_agentos/steer" => {
                let session = match self.live_of(&params) {
                    Ok(session) => session,
                    Err(error) => return Done::Now(Err(error)),
                };
                lock(&session.mail).go_on();
                // Hooks take time, so that goes on in a task.
                if session.hooks.is_none() {
                    let said = said_meanwhile(&params, &session.cwd);
                    let taken = said.map(|said| json!({ "taken": session.steer_said(said) }));
                    return Done::Now(taken);
                }
            }
            "_agentos/background" => {
                let done = self.live_of(&params).map(|session| {
                    session.leave_commands();
                    json!({})
                });
                return Done::Now(done);
            }
            _ => {}
        }

        let started = match method {
            "session/prompt" => {
                // The turn begins now, so that a cancel right behind it
                // finds it.
                let begun = self.live_of(&params).and_then(|session| {
                    // Only for the messages of other agents: the person
                    // said nothing, or at most that the agents may go on.
                    let mail = &params["_meta"]["agentos.dev/mail"];
                    if mail.is_object() {
                        let mut waits = lock(&session.mail);
                        if mail["goOn"] == true {
                            waits.go_on();
                        }
                        if waits.waiting().is_empty() || waits.is_held() {
                            return Err(RpcError::invalid("no message is to be read now"));
                        }
                        drop(waits);
                        return Ok((session.begin()?, session, Prompt::default()));
                    }
                    let blocks = params["prompt"]
                        .as_array()
                        .ok_or_else(|| RpcError::invalid("prompt is not a list"))?;
                    let prompt = Prompt::read(blocks, &session.cwd)?;
                    lock(&session.mail).go_on();
                    Ok((session.begin()?, session, prompt))
                });
                match begun {
                    Ok(begun) => Some(begun),
                    Err(error) => return Done::Now(Err(error)),
                }
            }
            "session/new" | "session/load" | "session/resume" | "session/list"
            | "session/close" | "session/delete" | "session/set_title" | "session/options"
            | "authenticate" | "auth/status" | "_agentos/servers" | "_agentos/memory"
            | "_agentos/fleet" | "_agentos/gate" | "_agentos/hooks" | "_agentos/steer" => None,
            _ => {
                return Done::Now(Err(RpcError::new(
                    METHOD_NOT_FOUND,
                    format!("there is no method {method:?}"),
                )));
            }
        };

        let cancel = CancellationToken::new();
        let key = id.to_string();
        lock(&self.open).insert(key.clone(), cancel.clone());
        let (server, id, method) = (self.clone(), id.clone(), method.to_owned());
        tokio::spawn(async move {
            let result = match started {
                Some((turn, session, prompt)) => {
                    let stop = turn.cancel.clone();
                    let run = turn::run(&session, turn, prompt);
                    tokio::pin!(run);
                    tokio::select! {
                        result = &mut run => result,
                        () = cancel.cancelled() => {
                            stop.cancel();
                            run.await
                        }
                    }
                }
                None => tokio::select! {
                    result = server.later(&abilities, &method, &params) => result,
                    () = cancel.cancelled() => Err(RpcError::cancelled()),
                },
            };
            lock(&server.open).remove(&key);
            let (opened, source) = match (&result, method.as_str()) {
                (Ok(result), "session/new") => (result["sessionId"].as_str(), "startup"),
                (Ok(_), "session/load" | "session/resume") => {
                    (params["sessionId"].as_str(), "resume")
                }
                _ => (None, ""),
            };
            let opened = opened.and_then(|id| server.live(id));
            // Before the first prompt can come, which waits for them.
            if let Some(hooks) = opened.as_ref().and_then(|session| session.hooks.as_ref()) {
                hooks.start(source);
            }
            server.client.respond(&id, result);
            // An editor knows the session only from the answer on.
            if let Some(session) = opened {
                server.opened(session).await;
            }
        });
        Done::Later
    }

    async fn later(
        self: &Arc<Self>,
        abilities: &Abilities,
        method: &str,
        params: &Value,
    ) -> Result<Value, RpcError> {
        match method {
            "session/new" => self.new_session(abilities, params).await,
            "session/load" => self.reopen(abilities, params, true).await,
            "session/resume" => self.reopen(abilities, params, false).await,
            "session/list" => {
                let cwd = params["cwd"].as_str();
                if cwd.is_some_and(|cwd| !Path::new(cwd).is_absolute()) {
                    return Err(RpcError::invalid("cwd must be an absolute path"));
                }
                self.records.list(cwd, params["cursor"].as_str())
            }
            "session/close" => {
                let session = lock(&self.sessions).remove(text(params, "sessionId")?);
                if let Some(session) = session {
                    session.close("other").await;
                }
                Ok(json!({}))
            }
            "session/delete" => self.delete(text(params, "sessionId")?).await,
            "session/set_title" => self.set_title(params),
            "session/options" => self.options(abilities, params).await,
            "authenticate" => {
                let method = text(params, "methodId")?;
                if !matches!(method, "config" | "setup") {
                    return Err(RpcError::invalid(format!("there is no sign-in {method:?}")));
                }
                match sign_in().await {
                    SignIn::Missing(why) => Err(RpcError::new(AUTH_REQUIRED, why)),
                    _ => Ok(json!({})),
                }
            }
            "auth/status" => Ok(sign_in().await.status()),
            "_agentos/steer" => {
                let session = self.live_of(params)?;
                let said = said_meanwhile(params, &session.cwd)?;
                let taken = session.steer_checked(said).await;
                Ok(json!({ "taken": taken }))
            }
            "_agentos/hooks" => Ok(json!({ "hooks": self.live_of(params)?.resolved.hooks.list() })),
            "_agentos/memory" => {
                let query = text(params, "query")?;
                self.live_of(params)?.recall(query).await
            }
            "_agentos/fleet" if params["to"].is_string() => {
                let (to, said) = (text(params, "to")?, text(params, "text")?);
                self.live_of(params)?.write_to(to, said).await
            }
            "_agentos/fleet" => {
                let session = self.live_of(params)?;
                if let Some(on) = params["follow"].as_bool() {
                    session.follow_fleet(on);
                }
                session.fleet().await
            }
            "_agentos/gate" => {
                let session = self.live_of(params)?;
                let action = params["action"].as_str().zip(params["slug"].as_str());
                let seen = crate::gate::look(&session.resolved, action).await;
                seen.map_err(RpcError::internal)
            }
            "_agentos/servers" if params["signIn"] == true => {
                let name = text(params, "name")?;
                self.live_of(params)?.sign_in(name).await
            }
            "_agentos/servers" => {
                let change = params["name"].as_str().zip(params["on"].as_bool());
                self.live_of(params)?.manage_servers(change).await
            }
            _ => Err(RpcError::internal("unhandled method")),
        }
    }

    fn initialize(&self, params: &Value) -> Result<Value, RpcError> {
        if !params["protocolVersion"].is_u64() {
            return Err(RpcError::invalid("protocolVersion is not a number"));
        }
        let abilities = Abilities::read(&params["clientCapabilities"]);
        let mut methods = vec![json!({
            "id": "config",
            "name": "AgentOS configuration",
            "description": "Uses the provider and model in agentos.jsonc",
        })];
        if abilities.terminal_auth {
            methods.push(json!({
                "id": "setup",
                "type": "terminal",
                "name": "Set up AgentOS",
                "description": "Choose where the answers come from",
                "args": ["--setup"],
            }));
        }
        if lock(&self.abilities).is_none() {
            let client = abilities.usage.then(|| self.client.clone());
            crate::usage::follow_limits(move |limits| {
                if let Some(client) = &client {
                    client.notify("_agentos/plan_limits", &json!(limits));
                }
            });
        }
        *lock(&self.abilities) = Some(abilities);
        Ok(json!({
            // An editor that wants another version decides whether it goes on.
            "protocolVersion": 1,
            "agentInfo": { "name": "agentos", "title": "AgentOS", "version": crate::VERSION },
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": { "image": true, "audio": false, "embeddedContext": true },
                "mcpCapabilities": { "http": true, "sse": false },
                "sessionCapabilities": {
                    "list": {}, "delete": {}, "title": {}, "options": {},
                    "resume": {}, "close": {},
                    "systemPrompt": { "mode": { "override": {} } },
                },
                "auth": { "status": {} },
                "_meta": { "agentos": {
                    "steer": true, "background": true, "servers": true, "mail": true,
                } },
            },
            "authMethods": methods,
        }))
    }

    fn live(&self, id: &str) -> Option<Arc<Session>> {
        lock(&self.sessions).get(id).cloned()
    }

    fn live_of(&self, params: &Value) -> Result<Arc<Session>, RpcError> {
        let id = text(params, "sessionId")?;
        self.live(id).ok_or_else(|| RpcError::unknown_session(id))
    }

    async fn new_session(
        self: &Arc<Self>,
        abilities: &Abilities,
        params: &Value,
    ) -> Result<Value, RpcError> {
        if !params["mcpServers"].is_array() {
            return Err(RpcError::invalid("mcpServers is not a list"));
        }
        let (cwd, mut resolved) = resolve(params)?;
        resolved.nickname = self.nickname.clone();
        let models = self.models(&resolved).await;
        let mut settings = Settings::new(&resolved, models.unwrap_or_default(), abilities);
        first_options(&mut settings, params, &resolved)?;
        let (store, kept) = self.store(&resolved).await;
        let id = uuid::Uuid::new_v4().to_string();
        let host = self.host(abilities, &id, params, None, &cwd, &resolved)?;
        let session = Session::new(Parts {
            id: id.clone(),
            root: resolved.workspace.clone(),
            cwd,
            client: self.client.clone(),
            abilities: abilities.clone(),
            resolved,
            store,
            records: kept.then(|| self.records.clone()),
            host,
            settings,
            conversation: Conversation::default(),
        });
        let mut answer = session.setup_json();
        answer["sessionId"] = json!(id);
        lock(&self.sessions).insert(id, session);
        Ok(answer)
    }

    /// `session/load` and `session/resume`: goes on with a session, of this
    /// process or an earlier one.
    async fn reopen(
        self: &Arc<Self>,
        abilities: &Abilities,
        params: &Value,
        show: bool,
    ) -> Result<Value, RpcError> {
        let id = text(params, "sessionId")?;
        if show && !params["mcpServers"].is_array() {
            return Err(RpcError::invalid("mcpServers is not a list"));
        }
        let (cwd, mut resolved) = resolve(params)?;
        resolved.nickname = self.nickname.clone();
        let live = self.live(id);
        let record = self.records.read(id);
        if live.is_none() && record.is_none() {
            return Err(RpcError::unknown_session(id));
        }
        let was_in = live.as_ref().map(|session| &session.cwd);
        let was_in = was_in.or(record.as_ref().map(|record| &record.cwd));
        // A folder that is gone was moved, with the conversations in it.
        if was_in.is_some_and(|old| old.is_dir() && !same_folder(old, &cwd)) {
            return Err(RpcError::invalid("this session belongs to another folder"));
        }
        let system = match SystemPrompt::read(&params["systemPrompt"])? {
            Some(system) => Some(system),
            None => match &live {
                Some(session) => session.host.system.clone(),
                None => record.as_ref().and_then(|record| record.system.clone()),
            },
        };
        let models = self.models(&resolved).await;
        let mut settings = Settings::new(&resolved, models.unwrap_or_default(), abilities);
        let host = self.host(abilities, id, params, system, &cwd, &resolved)?;

        let (conversation, store, kept) = match &live {
            Some(session) => {
                lock(&self.sessions).remove(id);
                session.close("resume").await;
                settings.keep_open(&lock(&session.settings), &resolved);
                let conversation = lock(&session.conversation).clone();
                (
                    conversation,
                    session.store.clone(),
                    session.records.is_some(),
                )
            }
            None => {
                let record = record.ok_or_else(|| RpcError::unknown_session(id))?;
                settings.restore(&record, &resolved);
                let (store, kept) = self.store(&resolved).await;
                if !kept {
                    return Err(RpcError::internal(
                        "the saved conversations of this folder cannot be opened",
                    ));
                }
                let conversation = Conversation {
                    id: Some(record.conversation),
                    title: Some(record.title),
                    title_is_theirs: record.title_is_theirs,
                };
                (conversation, store, kept)
            }
        };
        first_options(&mut settings, params, &resolved)?;
        let messages = match conversation.id {
            Some(id) if show => store.load_messages(id).await.map_err(|error| {
                RpcError::internal(format!("reading the conversation: {error}"))
            })?,
            _ => Vec::new(),
        };
        let title = conversation.title.clone();
        let session = Session::new(Parts {
            id: id.to_owned(),
            root: resolved.workspace.clone(),
            cwd,
            client: self.client.clone(),
            abilities: abilities.clone(),
            resolved,
            store,
            records: kept.then(|| self.records.clone()),
            host,
            settings,
            conversation,
        });
        for update in content::replay(&messages, &session.cwd, abilities.plan_updates) {
            session.update(&update);
        }
        if let Some(title) = title {
            session.update(&json!({ "sessionUpdate": "session_info_update", "title": title }));
        }
        let mut answer = session.setup_json();
        if let Some(old) = live {
            let changes = session.take_over(&old);
            answer["_meta"] = json!({ "agentos.dev/reloaded": changes });
        }
        lock(&self.sessions).insert(id.to_owned(), session);
        Ok(answer)
    }

    /// Goes on with a session that the editor just learned about.
    async fn opened(self: &Arc<Self>, session: Arc<Session>) {
        session.update(&session.commands_json());
        if session.records.is_none() {
            session.tell(
                "warning",
                "This conversation is not saved",
                "The session store of this folder is off or cannot be opened, so the \
                 conversation is gone when the editor closes it.",
                true,
            );
        }
        // Connects the tool servers while the person is still typing. A
        // problem comes back with the first prompt.
        if let Err(error) = session.agent().await {
            tracing::warn!(%error, "the agent is not ready");
        }
        // Those that came before the last process ended.
        session.tell_mail();
        session.watch_agents().await;
    }

    fn host(
        &self,
        abilities: &Abilities,
        id: &str,
        params: &Value,
        system: Option<SystemPrompt>,
        cwd: &Path,
        resolved: &ResolvedConfig,
    ) -> Result<HostSession, RpcError> {
        let system = match system {
            Some(system) => Some(system),
            None => SystemPrompt::read(&params["systemPrompt"])?,
        };
        let files = (abilities.reads_files || abilities.writes_files).then(|| {
            Arc::new(EditorFiles {
                client: self.client.clone(),
                session: id.to_owned(),
                reads: abilities.reads_files,
                writes: abilities.writes_files,
                root: resolved.workspace.clone(),
                cwd: cwd.to_path_buf(),
            }) as Arc<dyn agentos_tools::host::HostFiles>
        });
        let session = plan::Mine::default();
        let mut tools = plan::tools(&session);
        if abilities.forms {
            tools.push(Arc::new(AskUser::new(self.client.clone(), id.to_owned())));
        }
        Ok(HostSession {
            servers: host::servers(&params["mcpServers"], &resolved.workspace)?,
            files,
            tools,
            system,
            planning: Arc::new(AtomicBool::new(false)),
            session,
        })
    }

    /// The session store of the configuration, and whether it keeps what is
    /// in it.
    async fn store(&self, resolved: &ResolvedConfig) -> (Arc<dyn SessionStore>, bool) {
        let place = match &resolved.session_database_url {
            Some(url) => url.clone(),
            None => resolved.session_db.display().to_string(),
        };
        let mut stores = self.stores.lock().await;
        if let Some(store) = stores.get(&place).filter(|_| resolved.sessions_enabled) {
            return (store.clone(), true);
        }
        match crate::open_session_store(resolved).await {
            Some(store) => {
                stores.insert(place, store.clone());
                (store, true)
            }
            None => (Arc::new(MemoryStore::new()), false),
        }
    }

    async fn delete(&self, id: &str) -> Result<Value, RpcError> {
        let live = lock(&self.sessions).remove(id);
        if let Some(session) = live {
            session.close("other").await;
        }
        let Some(record) = self.records.read(id) else {
            return Ok(json!({}));
        };
        // A folder that is gone took its conversations along.
        if record.cwd.is_dir() {
            self.delete_conversation(&record).await?;
        }
        self.records.remove(id);
        Ok(json!({}))
    }

    async fn delete_conversation(&self, record: &Record) -> Result<(), RpcError> {
        let (_, resolved) = folder(&json!({ "cwd": record.cwd }))?;
        let (store, kept) = self.store(&resolved).await;
        if !kept {
            return Err(RpcError::internal(
                "the saved conversations of this folder cannot be opened",
            ));
        }
        match store.delete_session(record.conversation).await {
            Ok(()) | Err(agentos::session::SessionError::NotFound(_)) => Ok(()),
            Err(error) => Err(RpcError::internal(format!("deleting: {error}"))),
        }
    }

    fn set_title(&self, params: &Value) -> Result<Value, RpcError> {
        let id = text(params, "sessionId")?;
        let title = text(params, "title")?.trim();
        if title.is_empty() {
            return Err(RpcError::invalid("the title is empty"));
        }
        if let Some(session) = self.live(id) {
            {
                let mut conversation = lock(&session.conversation);
                conversation.title = Some(title.to_owned());
                conversation.title_is_theirs = true;
            }
            session.save();
        } else {
            let mut record = self
                .records
                .read(id)
                .ok_or_else(|| RpcError::unknown_session(id))?;
            title.clone_into(&mut record.title);
            record.title_is_theirs = true;
            self.records
                .write(&record)
                .map_err(|error| RpcError::internal(format!("saving the title: {error}")))?;
        }
        self.client.update(
            id,
            &json!({
                "sessionUpdate": "session_info_update",
                "title": title, "updatedAt": rfc3339(now_ms()),
            }),
        );
        Ok(json!({ "title": title }))
    }

    /// `session/options`: what a session here would offer.
    async fn options(
        self: &Arc<Self>,
        abilities: &Abilities,
        params: &Value,
    ) -> Result<Value, RpcError> {
        let id = params["sessionId"].as_str();
        if let Some(session) = id.and_then(|id| self.live(id)) {
            return Ok(session.setup_json());
        }
        let record = match id {
            Some(id) => {
                let record = self.records.read(id);
                Some(record.ok_or_else(|| RpcError::unknown_session(id))?)
            }
            None => None,
        };
        let (_, resolved) = resolve(params)?;
        let models = self.models(&resolved).await;
        let mut settings = Settings::new(&resolved, models.unwrap_or_default(), abilities);
        if let Some(record) = &record {
            settings.restore(record, &resolved);
        }
        Ok(json!({
            "modes": settings.modes_json(&resolved),
            "configOptions": settings.options_json(&resolved),
        }))
    }

    /// The models of the configured providers; `None` when they take too
    /// long, and then the sessions get them later.
    async fn models(self: &Arc<Self>, resolved: &ResolvedConfig) -> Option<Vec<String>> {
        let key = providers_key(resolved);
        if let Some(models) = lock(&self.models).get(&key) {
            return Some(models.clone());
        }
        let providers = crate::construct_provider_instances(resolved).unwrap_or_default();
        let server = self.clone();
        let listing = tokio::spawn(async move {
            let lists = providers.into_iter().map(|(name, provider)| async move {
                let models = provider.list_models().await;
                models
                    .map_err(|error| tracing::debug!(name, %error, "models not listed"))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|model| format!("{name}/{model}"))
                    .collect::<Vec<_>>()
            });
            let models = futures::future::join_all(lists).await.concat();
            // An empty list is not kept: the service may be back next time.
            if !models.is_empty() {
                server.models_arrived(&key, &models);
                lock(&server.models).insert(key, models.clone());
            }
            models
        });
        tokio::time::timeout(MODELS_WAIT, listing).await.ok()?.ok()
    }

    fn models_arrived(&self, key: &str, models: &[String]) {
        let sessions: Vec<_> = lock(&self.sessions).values().cloned().collect();
        for session in sessions {
            if providers_key(&session.resolved) != key || !lock(&session.settings).models.is_empty()
            {
                continue;
            }
            lock(&session.settings).models = models.to_vec();
            session.update(&json!({
                "sessionUpdate": "config_option_update",
                "configOptions": session.options_json(),
            }));
        }
    }
}

fn providers_key(resolved: &ResolvedConfig) -> String {
    format!("{:?}", resolved.providers)
}

fn text<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params[key]
        .as_str()
        .ok_or_else(|| RpcError::invalid(format!("{key} is missing or not text")))
}

/// Like [`folder`], for a session, which needs a model.
fn resolve(params: &Value) -> Result<(PathBuf, ResolvedConfig), RpcError> {
    let (cwd, resolved) = folder(params)?;
    match setup::missing(&resolved) {
        Some(why) => Err(RpcError::new(
            AUTH_REQUIRED,
            format!("Authentication required: {why}"),
        )),
        None => Ok((cwd, resolved)),
    }
}

/// The folder of a request and the configuration there.
fn folder(params: &Value) -> Result<(PathBuf, ResolvedConfig), RpcError> {
    let cwd = PathBuf::from(text(params, "cwd")?);
    if !cwd.is_absolute() {
        return Err(RpcError::invalid("cwd must be an absolute path"));
    }
    let more = &params["additionalDirectories"];
    if more.as_array().is_some_and(|more| !more.is_empty()) {
        return Err(RpcError::invalid(
            "additional folders are not supported; open them as sessions of their own",
        ));
    }
    let root = cwd
        .canonicalize()
        .ok()
        .filter(|root| root.is_dir())
        .ok_or_else(|| RpcError::invalid(format!("{} is not a folder", cwd.display())))?;
    let resolved = ResolvedConfig::resolve(Some(root.clone()), None, None, false, false)
        .map_err(RpcError::internal)?
        .with_extensions();
    let resolved = ResolvedConfig {
        workspace: root,
        ..resolved
    };
    // The keys of this configuration: no result may show them.
    for value in agentos::Config::secret_values(&resolved.workspace) {
        agentos_core::secrets::register_credential(&value);
    }
    Ok((cwd, resolved))
}

/// What the person wrote while a turn runs: `text`, and `images` as content
/// blocks.
fn said_meanwhile(params: &Value, cwd: &Path) -> Result<Prompt, RpcError> {
    let mut blocks = vec![content::text_block(text(params, "text")?)];
    blocks.extend(params["images"].as_array().into_iter().flatten().cloned());
    Prompt::read(&blocks, cwd)
}

/// Applies the `configOptions` of a request. One that does not exist (any
/// more) is left out; the answer shows what is set.
fn first_options(
    settings: &mut Settings,
    params: &Value,
    resolved: &ResolvedConfig,
) -> Result<(), RpcError> {
    let options = match &params["configOptions"] {
        Value::Null => return Ok(()),
        options => options
            .as_array()
            .ok_or_else(|| RpcError::invalid("configOptions is not a list"))?,
    };
    let mut seen = HashSet::new();
    for option in options {
        if !seen.insert(text(option, "configId")?) {
            return Err(RpcError::invalid("configOptions has an option twice"));
        }
        let boolean = option["type"] == "boolean";
        if (boolean && !option["value"].is_boolean()) || (!boolean && !option["value"].is_string())
        {
            return Err(RpcError::invalid("an option has no valid value"));
        }
    }
    for option in options {
        if let (Some(id), Some(value)) = (option["configId"].as_str(), option["value"].as_str()) {
            let _ = settings.set(id, value, resolved);
        }
    }
    Ok(())
}

async fn sign_in() -> SignIn {
    let checked = tokio::task::spawn_blocking(|| {
        match ResolvedConfig::resolve(None, None, None, false, false) {
            Ok(resolved) => SignIn::check(&resolved),
            Err(error) => SignIn::Missing(error),
        }
    });
    checked
        .await
        .unwrap_or_else(|error| SignIn::Missing(error.to_string()))
}
