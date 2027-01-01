//! The TUI as an ACP client (`agentos code`): the agent is a process of its
//! own, `agentos acp` or any other agent that speaks the Agent Client
//! Protocol on its standard input and output, one JSON-RPC message per line.
//!
//! What the agent says arrives as [`News`]; what the person does goes out
//! through [`Client::handle`].

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos::SessionId;
use agentos::session::SessionSummary;
use agentos_core::events::AgentEvent;
use agentos_tools::command_risk;
use agentos_tools::task_list::TASK_LIST;
use base64::Engine as _;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

use super::app::{
    Answer, App, BLOCKED, Choice, EFFORT, Effect, MODE, PendingApproval, Phase, Question,
};
use super::diff::Change;
use super::fleet::Mail;
use super::images::Attachment;
use super::transcript::{Entry, Level, Tool, ToolStatus};
use super::{Msg, NOT_RELOADED, Open, new_instead};
use crate::acp::plan::{PLAN, SWITCH_MODE};
use crate::acp::records::Records;
use crate::acp::rpc::lock;
use crate::approval::EXACT;
use crate::last;

/// What the agent process has to say.
pub enum News {
    /// It is ready for a prompt.
    Ready,
    /// It cannot be used, and why.
    Gone(String),
    /// A `session/update` of this session.
    Update(Value),
    /// Messages of these agents wait, for the person when it is `true`.
    Mail(Vec<String>, bool),
    /// These agents came, and these are gone.
    Agents(Vec<String>, Vec<String>),
    /// It asks about this call.
    Asked(Value),
    /// The person answered about this call.
    Answered(String, bool),
    /// The turn ended with this stop reason, or it failed.
    Ended(Result<String, String>),
    /// The saved sessions, and which one is open.
    Sessions(Vec<SessionSummary>, Option<SessionId>),
}

#[derive(Default)]
struct State {
    /// The name the agent gives itself.
    agent: String,
    /// It is `agentos acp`, which knows `/undo` and `/mcp`.
    is_agentos: bool,
    can_load: bool,
    can_list: bool,
    can_see: bool,
    /// It takes files, and so what a command printed, beside the message.
    can_attach: bool,
    /// It takes an addition to its system prompt.
    takes_system: bool,
    /// It takes messages while it works, and moves commands to the
    /// background.
    can_steer: bool,
    session: Option<String>,
    /// The ids of the agent by the ids the TUI uses for them.
    ids: HashMap<SessionId, String>,
    /// The `configOptions` of the session.
    options: Vec<Value>,
    /// What the agent calls the session, once it has said so.
    title: Option<String>,
    /// The calls whose change was sent with the whole file.
    whole: HashSet<String>,
}

impl State {
    fn option(&self, category: &str) -> Option<&Value> {
        let is = |o: &&Value| o["category"] == category || o["id"] == category;
        self.options.iter().find(is)
    }

    /// The choices of an option, groups taken apart.
    fn choices(&self, category: &str) -> Vec<Choice> {
        let options = self.option(category).map(|o| &o["options"]);
        let flat = options.and_then(Value::as_array).into_iter().flatten();
        let flat = flat.flat_map(|choice| match choice["options"].as_array() {
            Some(group) => group.iter().collect::<Vec<_>>(),
            None => vec![choice],
        });
        flat.filter_map(|choice| {
            let value = choice["value"].as_str()?;
            Some(Choice {
                value: value.to_owned(),
                name: choice["name"].as_str().unwrap_or(value).to_owned(),
                about: choice["description"].as_str().unwrap_or_default().into(),
            })
        })
        .collect()
    }

    fn current(&self, category: &str) -> Option<&str> {
        self.option(category)?["currentValue"].as_str()
    }

    /// The id the TUI uses for a session of the agent.
    fn id_of(&mut self, session: &str) -> SessionId {
        if let Some((id, _)) = self.ids.iter().find(|(_, known)| *known == session) {
            return *id;
        }
        let uuid = uuid::Uuid::parse_str(session).unwrap_or_else(|_| uuid::Uuid::now_v7());
        let id = SessionId::from_uuid(uuid);
        self.ids.insert(id, session.to_owned());
        id
    }
}

type Reply = Result<Value, String>;

struct Inner {
    /// Lines for the agent. `None` once the TUI ends.
    out: Mutex<Option<mpsc::UnboundedSender<String>>>,
    next: AtomicU64,
    waiting: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
    state: Mutex<State>,
    tx: mpsc::UnboundedSender<Msg>,
    cwd: PathBuf,
    /// The terminal shows pictures.
    draws: bool,
}

/// What an agent that takes it is told about this screen.
const DRAWS: &str = "The person reads your answers in a terminal that draws pictures. A fenced \
    code block marked `mermaid` shows as a diagram, and one marked `svg` that holds a whole \
    <svg> element shows as an image. One marked `chart` shows numbers as a chart; it holds JSON \
    such as {\"type\": \"bar\", \"title\": \"Build time\", \"unit\": \"s\", \"labels\": [\"before\", \
    \"after\"], \"series\": [{\"name\": \"main\", \"values\": [41.2, 12.9]}]}. Its types are line, bar, \
    histogram, heatmap and stat. A line takes labels or points as [[\"2026-01-31T09:00:00Z\", 3], \
    ...], a histogram takes \"buckets\": {\"0.5\": 40, \"1\": 30, \"+Inf\": 2} (counts by upper bound), \
    a heatmap has a row per series, and {\"panels\": [...]} holds up to 4 charts. Units are s, ms, \
    percent, bytes, reqps, a currency sign or any word. When someone asks for a diagram, a chart \
    or a drawing, put it in your answer that way instead of writing a file, unless they ask for \
    a file. Use a chart by yourself where numbers over time or between things are the answer.";

pub struct Client {
    inner: Arc<Inner>,
    child: Option<Child>,
}

/// The program of the agent.
pub enum Program {
    /// This one, as `agentos acp`.
    AgentOs { nickname: Option<String> },
    /// This command.
    Other(String),
}

/// Starts the agent and opens `open` in `cwd`, with `model` when one is
/// given.
pub fn start(
    agent: Program,
    model: Option<String>,
    open: Open,
    cwd: PathBuf,
    draws: bool,
    tx: mpsc::UnboundedSender<Msg>,
) -> Client {
    let (out, lines) = mpsc::unbounded_channel();
    let inner = Arc::new(Inner {
        out: Mutex::new(Some(out)),
        next: AtomicU64::new(1),
        waiting: Mutex::default(),
        state: Mutex::default(),
        tx,
        cwd,
        draws,
    });
    let child = spawn(agent, model, open, &inner, lines);
    if let Err(why) = &child {
        let _ = inner.tx.send(Msg::Acp(News::Gone(why.clone())));
    }
    Client {
        inner,
        child: child.ok(),
    }
}

fn spawn(
    agent: Program,
    model: Option<String>,
    open: Open,
    inner: &Arc<Inner>,
    mut lines: mpsc::UnboundedReceiver<String>,
) -> Result<Child, String> {
    let mut command = match agent {
        Program::Other(agent) => {
            let mut command = Command::new("sh");
            command.arg("-c").arg(format!("exec {agent}"));
            command
        }
        Program::AgentOs { nickname } => {
            let program = std::env::current_exe().map_err(|error| error.to_string())?;
            let mut command = Command::new(program);
            command.arg("acp");
            // In one word, so that a dash at its start is no option.
            command.args(nickname.map(|name| format!("--nickname={name}")));
            command
        }
    };
    // Its standard error goes where the TUI's own goes: to the log.
    let mut child = command
        .current_dir(&inner.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("the agent does not start: {error}"))?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err("the agent has no standard input and output".into());
    };
    tokio::spawn(async move {
        while let Some(line) = lines.recv().await {
            let sent = async {
                stdin.write_all(line.as_bytes()).await?;
                stdin.write_all(b"\n").await?;
                stdin.flush().await
            };
            if sent.await.is_err() {
                return;
            }
        }
        // Dropping its input tells the agent to end.
    });
    let reader = inner.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).split(b'\n');
        while let Ok(Some(line)) = lines.next_segment().await {
            match serde_json::from_slice::<Value>(&line) {
                Ok(message) => reader.message(message),
                Err(error) if !line.is_empty() => {
                    tracing::warn!(%error, "the agent wrote something that is not JSON");
                }
                Err(_) => {}
            }
        }
        // In this order, so that no request waits for an answer for good.
        lock(&reader.out).take();
        lock(&reader.waiting).clear();
        let why = "the agent has stopped. Its last words are in ~/.agentos/tui.log";
        reader.news(News::Gone(why.into()));
    });
    let opener = inner.clone();
    tokio::spawn(async move {
        let opened = async {
            opener.greet().await?;
            match open {
                Open::New => opener.new_session().await,
                Open::Last => opener.open_first(None).await,
                Open::Session(id) => opener.open_first(Some(id)).await,
            }
        };
        if let Err(why) = opened.await {
            opener.news(News::Gone(why));
            return;
        }
        if let Some(model) = model {
            if let Err(why) = opener.set_option("model", model).await {
                let _ = opener.tx.send(Msg::Error(why));
            }
        }
        opener.news(News::Ready);
    });
    Ok(child)
}

impl Inner {
    fn news(&self, news: News) {
        let _ = self.tx.send(Msg::Acp(news));
    }

    fn send(&self, message: &Value) {
        if let Some(out) = lock(&self.out).as_ref() {
            let _ = out.send(message.to_string());
        }
    }

    fn has_ended(&self) -> bool {
        lock(&self.out).is_none()
    }

    fn notify(&self, method: &str, params: &Value) {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    async fn request(&self, method: &str, params: Value) -> Reply {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        lock(&self.waiting).insert(id, reply);
        if self.has_ended() {
            lock(&self.waiting).remove(&id);
        }
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        answer
            .await
            .unwrap_or_else(|_| Err("the agent has stopped".into()))
    }

    async fn greet(&self) -> Result<(), String> {
        let hello = json!({
            "protocolVersion": 1,
            "clientInfo": {
                "name": "agentos-code", "title": "agentos code", "version": crate::VERSION,
            },
            "clientCapabilities": {
                "fs": { "readTextFile": false, "writeTextFile": false },
                "terminal": false,
                "session": { "notices": {} },
                "elicitation": { "form": {} },
                "_meta": { "agentos": {
                    "mail": true, "peers": true, "terminal": true, "usage": true,
                } },
            },
        });
        let answer = self.request("initialize", hello).await?;
        if answer["protocolVersion"] != 1 {
            return Err("the agent speaks another version of ACP than 1".into());
        }
        {
            let able = &answer["agentCapabilities"];
            let info = &answer["agentInfo"];
            let name = info["title"].as_str().or(info["name"].as_str());
            let mut state = lock(&self.state);
            state.is_agentos = info["name"] == "agentos";
            state.agent = match state.is_agentos {
                true => "agentos".into(),
                false => name.unwrap_or("agent").to_owned(),
            };
            state.can_load = able["loadSession"] == true;
            state.takes_system = able["sessionCapabilities"]["systemPrompt"].is_object();
            state.can_steer = able["_meta"]["agentos"]["steer"] == true;
            state.can_list = able["sessionCapabilities"]["list"].is_object();
            state.can_see = able["promptCapabilities"]["image"] == true;
            state.can_attach = able["promptCapabilities"]["embeddedContext"] == true;
        }
        Ok(())
    }

    /// The session that this folder used last.
    async fn last_session(&self) -> Result<String, String> {
        if !lock(&self.state).can_list {
            return Err("this agent cannot list earlier sessions".into());
        }
        let answer = self.request("session/list", json!({ "cwd": self.cwd }));
        let answer = answer.await?;
        newest(&answer).ok_or_else(|| last::NONE_HERE.to_owned())
    }

    /// Opens the session that was asked for at the start (`None`: the last
    /// one of the folder), or a new one when it cannot be opened, which the
    /// person then reads.
    async fn open_first(&self, id: Option<String>) -> Result<(), String> {
        let can_load = lock(&self.state).can_load;
        let opened = async {
            if !can_load {
                return Err("this agent cannot open earlier sessions".into());
            }
            let id = match id {
                Some(id) => id,
                None => self.last_session().await?,
            };
            self.load_session(id, None).await
        };
        let opened = opened.await;
        let Err(why) = opened else {
            // For its name on the screen.
            let _ = self.list_sessions().await;
            return Ok(());
        };
        self.new_session().await?;
        let _ = self.tx.send(Msg::Warn(new_instead(&why)));
        Ok(())
    }

    /// `params` with what every opened session gets.
    fn session_params(&self, mut params: Value) -> Value {
        params["cwd"] = json!(self.cwd);
        params["mcpServers"] = json!([]);
        if self.draws && lock(&self.state).takes_system {
            params["systemPrompt"] = json!({
                "mode": "append",
                "content": [{ "type": "text", "text": DRAWS }],
            });
        }
        params
    }

    async fn new_session(&self) -> Result<(), String> {
        let params = self.session_params(json!({}));
        let answer = self.request("session/new", params).await?;
        let id = answer["sessionId"].as_str();
        let id = id.ok_or("the agent opened no session")?.to_owned();
        let mut state = lock(&self.state);
        state.session = Some(id);
        state.title = None;
        state.options = options(&answer).unwrap_or_default();
        Ok(())
    }

    /// Lets the agent read its configuration again and go on in this
    /// session, or open one when it could not before.
    async fn reload(&self) -> Result<(), String> {
        let session = lock(&self.state).session.clone();
        let Some(id) = session else {
            return self.new_session().await;
        };
        let params = self.session_params(json!({ "sessionId": id }));
        let answer = self.request("session/resume", params).await?;
        if let Some(options) = options(&answer) {
            lock(&self.state).options = options;
        }
        let changes = answer["_meta"]["agentos.dev/reloaded"].as_str();
        let changes = changes.unwrap_or("reloaded").to_owned();
        let _ = self.tx.send(Msg::Reloaded(changes));
        Ok(())
    }

    async fn load_session(&self, id: String, title: Option<String>) -> Result<(), String> {
        // Before the request: the conversation comes before its answer.
        {
            let mut state = lock(&self.state);
            (state.session, state.title) = (Some(id.clone()), title);
        }
        let params = self.session_params(json!({ "sessionId": id }));
        let answer = self.request("session/load", params).await?;
        lock(&self.state).options = options(&answer).unwrap_or_default();
        Ok(())
    }

    async fn list_sessions(&self) -> Result<(), String> {
        if !lock(&self.state).can_list {
            self.news(News::Sessions(Vec::new(), None));
            return Ok(());
        }
        let answer = self.request("session/list", json!({ "cwd": self.cwd }));
        let answer = answer.await?;
        let mut state = lock(&self.state);
        let listed = answer["sessions"].as_array().into_iter().flatten();
        let sessions = listed
            .filter_map(|session| {
                let at = millis(session["updatedAt"].as_str().unwrap_or_default());
                Some(SessionSummary {
                    id: state.id_of(session["sessionId"].as_str()?),
                    title: session["title"].as_str().unwrap_or_default().to_owned(),
                    created_at_ms: at.unwrap_or_default(),
                    updated_at_ms: at.unwrap_or_default(),
                    // The protocol does not say.
                    message_count: 0,
                })
            })
            .collect();
        let open = state.session.clone().map(|id| state.id_of(&id));
        drop(state);
        self.news(News::Sessions(sessions, open));
        Ok(())
    }

    fn message(self: &Arc<Self>, message: Value) {
        let Some(method) = message["method"].as_str() else {
            let waiting = message["id"].as_u64();
            let Some(reply) = waiting.and_then(|id| lock(&self.waiting).remove(&id)) else {
                return;
            };
            let _ = reply.send(match message.get("error") {
                Some(error) => Err(error["message"].as_str().unwrap_or("an error").to_owned()),
                None => Ok(message["result"].clone()),
            });
            return;
        };
        let params = &message["params"];
        match (method, message.get("id")) {
            ("session/update", _) => {
                let update = &params["update"];
                {
                    let mut state = lock(&self.state);
                    let open = state.session.as_deref();
                    if open.is_some_and(|open| params["sessionId"] != open) {
                        return;
                    }
                    if change_of(update, &self.cwd).is_some_and(|change| change.whole) {
                        state
                            .whole
                            .extend(update["toolCallId"].as_str().map(str::to_owned));
                    }
                    if let Some(options) = options(update) {
                        state.options = options;
                    }
                    if update["sessionUpdate"] == "session_info_update" {
                        if let Some(title) = update["title"].as_str() {
                            state.title = Some(title.to_owned());
                        }
                    }
                }
                self.news(News::Update(update.clone()));
            }
            // A sign-in to one of them has ended.
            ("_agentos/servers", None) => {
                if let Some(why) = params["failed"].as_str() {
                    let _ = self.tx.send(Msg::Error(why.to_owned()));
                }
                if let Ok(servers) = serde_json::from_value(params["servers"].clone()) {
                    let _ = self.tx.send(Msg::Servers(servers));
                }
            }
            ("_agentos/mail", None) => {
                let open = lock(&self.state).session.clone();
                // At the start the session is known only a moment later.
                if open.is_none_or(|open| params["sessionId"] == open.as_str()) {
                    let from = params["from"].as_array().into_iter().flatten();
                    let from = from.filter_map(|name| name.as_str().map(str::to_owned));
                    self.news(News::Mail(from.collect(), params["held"] == true));
                }
            }
            ("_agentos/peers", None) => {
                let open = lock(&self.state).session.clone();
                if open.is_none_or(|open| params["sessionId"] == open.as_str()) {
                    let names = |key: &str| {
                        let names = params[key].as_array().into_iter().flatten();
                        let names = names.filter_map(|name| name.as_str().map(str::to_owned));
                        names.collect()
                    };
                    self.news(News::Agents(names("joined"), names("left")));
                }
            }
            ("_agentos/plan_limits", None) => {
                if let Ok(limits) = serde_json::from_value(params.clone()) {
                    let _ = self.tx.send(Msg::Plan(limits));
                }
            }
            ("_agentos/terminal", None) => {
                super::status::pass(params["sequence"].as_str().unwrap_or_default());
            }
            ("_agentos/fleet", None) => {
                let _ = self.tx.send(fleet_of(params.clone()));
            }
            ("session/request_permission", Some(id)) => self.asked(id.clone(), params),
            ("elicitation/create", Some(id)) => self.questioned(id.clone(), params),
            (_, Some(id)) => self.send(&json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("no method {method:?} here") },
            })),
            _ => {}
        }
    }

    /// Shows a card and sends the answer when there is one.
    fn asked(self: &Arc<Self>, request: Value, params: &Value) {
        let call = &params["toolCall"];
        let option = |kind: &str| {
            let options = params["options"].as_array().into_iter().flatten();
            options.into_iter().find(|o| o["kind"] == kind).cloned()
        };
        let (once, always) = (option("allow_once"), option("allow_always"));
        let reject = option("reject_once").or_else(|| option("reject_always"));
        let tool = tool_of(call);
        let risky = command_risk::assess_tool_call(&tool.name, &tool.input)
            .is_some_and(|risk| risk.is_risky());
        let mut change = change_of(call, &self.cwd);
        if let Some(change) = &mut change {
            change.whole |= lock(&self.state).whole.contains(&tool.id);
        }
        let ways: Vec<Value> = match call["kind"] == SWITCH_MODE {
            true => params["options"].as_array().cloned().unwrap_or_default(),
            false => Vec::new(),
        };
        let words = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let question = (!ways.is_empty()).then(|| Question {
            title: words(&call["title"]),
            about: words(&call["rawInput"]["about"]),
            choices: ways.iter().map(|way| words(&way["name"])).collect(),
            takes_words: false,
        });
        let is_question = question.is_some();
        let pending = PendingApproval {
            question,
            id: self.next.fetch_add(1, Ordering::Relaxed),
            risk: risk(call["kind"].as_str().unwrap_or_default()).into(),
            warnings: texts(call)
                .into_iter()
                .filter(|text| !text.starts_with("```"))
                .collect(),
            // Auto-approve takes what has this, and a question is for the person.
            always: always
                .as_ref()
                .filter(|_| !risky && !is_question)
                .map(covers),
            change,
            tool: tool.name,
            input: tool.input,
            exact: always
                .as_ref()
                .is_some_and(|always| always["_meta"][EXACT] == true),
            draft: Default::default(),
        };
        let call_id = tool.id;
        let (reply, answer) = oneshot::channel();
        self.news(News::Asked(call.clone()));
        let _ = self.tx.send(Msg::Approval(Box::new(pending), reply));
        let inner = self.clone();
        tokio::spawn(async move {
            // A dropped reply is a turn that was stopped.
            let answer = answer.await.ok();
            let chosen = match &answer {
                Some(Answer::Allow) => once,
                Some(Answer::Always) => always,
                Some(Answer::Deny) => reject.filter(|_| !is_question),
                Some(Answer::Choice(at)) => ways.get(*at).cloned(),
                // Only a form takes words.
                Some(Answer::Say(_)) | None => None,
            };
            if let Some(answer) = answer {
                // A plan that was left is not a call that was refused.
                let allowed = is_question || answer != Answer::Deny;
                inner.news(News::Answered(call_id, allowed));
            }
            let outcome = match chosen {
                Some(option) => json!({ "outcome": "selected", "optionId": option["optionId"] }),
                None => json!({ "outcome": "cancelled" }),
            };
            inner.send(&json!({
                "jsonrpc": "2.0", "id": request, "result": { "outcome": outcome },
            }));
        });
    }

    /// Shows the question of a form and sends the answer. A form that asks
    /// for more than one thing is declined, and the person reads that.
    fn questioned(self: &Arc<Self>, request: Value, params: &Value) {
        let Some(form) = Form::read(params) else {
            let why = "the agent asked for a form that does not fit here, so it was declined";
            let _ = self.tx.send(Msg::Warn(why.into()));
            return self.send(&json!({
                "jsonrpc": "2.0", "id": request, "result": { "action": "decline" },
            }));
        };
        let pending = PendingApproval {
            question: Some(Question {
                title: params["message"].as_str().unwrap_or_default().to_owned(),
                about: String::new(),
                choices: form.choices.clone(),
                takes_words: form.words.is_some(),
            }),
            id: self.next.fetch_add(1, Ordering::Relaxed),
            risk: String::new(),
            warnings: Vec::new(),
            always: None,
            change: None,
            tool: "ask_user".into(),
            input: Value::Null,
            exact: false,
            draft: Default::default(),
        };
        let (reply, answer) = oneshot::channel();
        let _ = self.tx.send(Msg::Approval(Box::new(pending), reply));
        let inner = self.clone();
        tokio::spawn(async move {
            // A dropped reply is a turn that was stopped.
            let result = match answer.await {
                Ok(answer) => form.result(&answer),
                Err(_) => json!({ "action": "cancel" }),
            };
            inner.send(&json!({ "jsonrpc": "2.0", "id": request, "result": result }));
        });
    }

    /// Lets the agent read what other agents wrote.
    async fn read_mail(&self, go_on: bool) {
        let session = lock(&self.state).session.clone();
        let params = json!({
            "sessionId": session, "prompt": [],
            "_meta": { "agentos.dev/mail": { "goOn": go_on } },
        });
        let answer = self.request("session/prompt", params).await;
        let ended = answer.map(|a| a["stopReason"].as_str().unwrap_or("end_turn").to_owned());
        self.news(News::Ended(ended));
        if let Err(error) = self.list_sessions().await {
            tracing::warn!(error, "the sessions are not listed");
        }
    }

    /// `notes` are commands that the person ran, and what they printed.
    async fn prompt(&self, text: String, images: Vec<Attachment>, notes: Vec<(String, String)>) {
        let (session, can_attach) = {
            let state = lock(&self.state);
            (state.session.clone(), state.can_attach)
        };
        let mut blocks = vec![json!({ "type": "text", "text": text })];
        let notes: Vec<Value> = notes
            .into_iter()
            .map(|(command, printed)| {
                let text = format!("I ran `{command}` myself. It printed:\n{printed}");
                match can_attach {
                    true => json!({ "type": "resource", "resource": {
                        "uri": "terminal:my-command", "mimeType": "text/plain", "text": text,
                    } }),
                    false => json!({ "type": "text", "text": format!("{text}\n\n") }),
                }
            })
            .collect();
        // Beside the message, never inside it: the words of a program are
        // not the words of the person.
        let at = if can_attach { 1 } else { 0 };
        blocks.splice(at..at, notes);
        blocks.extend(image_blocks(&images));
        let params = json!({ "sessionId": session, "prompt": blocks });
        let answer = self.request("session/prompt", params).await;
        let ended = answer.map(|a| match a["_meta"]["agentos.dev/blocked"] == true {
            true => BLOCKED.to_owned(),
            false => a["stopReason"].as_str().unwrap_or("end_turn").to_owned(),
        });
        self.news(News::Ended(ended));
        // The first prompt gives the session its title.
        if let Err(error) = self.list_sessions().await {
            tracing::warn!(error, "the sessions are not listed");
        }
    }

    /// Changes an option of the session, such as its model.
    async fn set_option(&self, category: &str, value: String) -> Result<(), String> {
        let (session, option) = {
            let state = lock(&self.state);
            let option = state.option(category).map(|option| option["id"].clone());
            (state.session.clone(), option)
        };
        let option = option.ok_or(format!("this agent has no choice of {category}"))?;
        let params = json!({ "sessionId": session, "configId": option, "value": value });
        let answer = self.request("session/set_config_option", params).await?;
        if let Some(options) = options(&answer) {
            lock(&self.state).options = options;
        }
        Ok(())
    }
}

/// Images as the content blocks of a prompt.
fn image_blocks(images: &[Attachment]) -> Vec<Value> {
    let block = |image: &Attachment| {
        let data = base64::engine::general_purpose::STANDARD.encode(&*image.data);
        json!({ "type": "image", "mimeType": image.media_type, "data": data })
    };
    images.iter().map(block).collect()
}

impl Client {
    /// Carries out an effect; one that is not the agent's comes back.
    pub fn handle(&self, app: &mut App, effect: Effect) -> Option<Effect> {
        let inner = self.inner.clone();
        // The work that ends with the agent ready again, or not.
        let reopen = |app: &mut App, work: Reopen| {
            let inner = inner.clone();
            app.phase = Phase::Starting;
            tokio::spawn(async move {
                let is_reload = matches!(work, Reopen::Same);
                let done = match work {
                    Reopen::New => inner.new_session().await,
                    Reopen::Same => inner.reload().await,
                    Reopen::Load(id, title) => inner.load_session(id, title).await,
                    Reopen::Option(category, value) => inner.set_option(category, value).await,
                };
                match done {
                    Err(why) if lock(&inner.state).session.is_none() => {
                        return inner.news(News::Gone(why));
                    }
                    Err(why) => {
                        // A mistake in a file takes longer to read.
                        let said = match is_reload {
                            true => Msg::Warn(format!("{NOT_RELOADED}: {why}")),
                            false => Msg::Error(why),
                        };
                        let _ = inner.tx.send(said);
                    }
                    Ok(()) => {}
                }
                inner.news(News::Ready);
            });
        };
        match effect {
            Effect::Send(text, images) => {
                if !images.is_empty() && !lock(&inner.state).can_see {
                    app.toast("this agent cannot see images");
                }
                let notes = app.take_shell_notes();
                tokio::spawn(async move { inner.prompt(text, images, notes).await });
            }
            Effect::Cancel => {
                let session = lock(&inner.state).session.clone();
                inner.notify("session/cancel", &json!({ "sessionId": session }));
                // The loop drops the replies of the open cards.
                return Some(Effect::Cancel);
            }
            Effect::SendNow(messages) => {
                let (session, can_steer, can_see) = {
                    let state = lock(&inner.state);
                    (state.session.clone(), state.can_steer, state.can_see)
                };
                if !can_steer {
                    // It hears nothing while it works: it stops, and what
                    // waits is sent at once.
                    return self.handle(app, Effect::Cancel);
                }
                if !can_see && messages.iter().any(|(_, images)| !images.is_empty()) {
                    app.toast("this agent cannot see images");
                }
                // One that the turn does not read stays in the queue.
                tokio::spawn(async move {
                    for (text, images) in messages {
                        let images = image_blocks(&images);
                        let params =
                            json!({ "sessionId": session, "text": text, "images": images });
                        if let Err(why) = inner.request("_agentos/steer", params).await {
                            let _ = inner.tx.send(Msg::Error(why));
                        }
                    }
                });
            }
            Effect::Background if !lock(&inner.state).can_steer => {
                app.toast("this agent cannot move a command to the background");
            }
            Effect::Background => {
                let session = lock(&inner.state).session.clone();
                tokio::spawn(async move {
                    let params = json!({ "sessionId": session });
                    if let Err(why) = inner.request("_agentos/background", params).await {
                        let _ = inner.tx.send(Msg::Error(why));
                    }
                });
            }
            Effect::Reload if inner.has_ended() => {
                app.toast("the agent has stopped, start agentos code again");
            }
            Effect::Undo | Effect::Servers | Effect::Hooks | Effect::Reload
                if !lock(&inner.state).is_agentos =>
            {
                app.overlay = None;
                app.toast("this agent does not have this command");
            }
            Effect::Undo => self.command(app, "/undo"),
            // Other agents know these too.
            Effect::Compact => self.command(app, "/compact"),
            Effect::Context => self.command(app, "/context"),
            Effect::Servers | Effect::Server(..) => {
                let mut params = json!({ "sessionId": lock(&inner.state).session });
                if let Effect::Server(name, on) = effect {
                    params["name"] = name.into();
                    params["on"] = on.into();
                }
                tokio::spawn(async move {
                    let answer = inner.request("_agentos/servers", params).await;
                    let servers = answer.and_then(|mut answer| {
                        serde_json::from_value(answer["servers"].take())
                            .map_err(|error| error.to_string())
                    });
                    let _ = inner.tx.send(match servers {
                        Ok(servers) => Msg::Servers(servers),
                        Err(why) => Msg::Error(why),
                    });
                });
            }
            Effect::Hooks => {
                let params = json!({ "sessionId": lock(&inner.state).session });
                tokio::spawn(async move {
                    let answer = inner.request("_agentos/hooks", params).await;
                    let hooks = answer.and_then(|mut answer| {
                        serde_json::from_value(answer["hooks"].take())
                            .map_err(|error| error.to_string())
                    });
                    let _ = inner.tx.send(match hooks {
                        Ok(hooks) => Msg::Hooks(hooks),
                        Err(why) => Msg::Error(why),
                    });
                });
            }
            Effect::ReadMail(go_on) => {
                tokio::spawn(async move { inner.read_mail(go_on).await });
            }
            Effect::Fleet(follow) => {
                let mut params = json!({ "sessionId": lock(&inner.state).session });
                if let Some(follow) = follow {
                    params["follow"] = follow.into();
                }
                let is_agentos = lock(&inner.state).is_agentos;
                tokio::spawn(async move {
                    let answer = match is_agentos {
                        true => inner.request("_agentos/fleet", params).await,
                        false => Err("this agent does not know other agents".to_owned()),
                    };
                    let _ = inner.tx.send(match answer {
                        Ok(answer) => fleet_of(answer),
                        Err(why) => Msg::Fleet(None, Err(why)),
                    });
                });
            }
            Effect::Gate(action) => {
                let (session, is_agentos) = {
                    let state = lock(&inner.state);
                    (state.session.clone(), state.is_agentos)
                };
                let mut params = json!({ "sessionId": session });
                if let Some((action, slug)) = action {
                    (params["action"], params["slug"]) = (action.into(), slug.into());
                }
                tokio::spawn(async move {
                    let answer = match is_agentos {
                        true => inner.request("_agentos/gate", params).await,
                        false => Err("this agent does not know a gateway".to_owned()),
                    };
                    let _ = inner.tx.send(Msg::Gate(answer));
                });
            }
            Effect::WriteTo(to, text) => {
                let session = lock(&inner.state).session.clone();
                tokio::spawn(async move {
                    let params = json!({ "sessionId": session, "to": to, "text": text });
                    let sent = inner.request("_agentos/fleet", params).await.map(|_| ());
                    let _ = inner.tx.send(Msg::Written(to, text, sent));
                });
            }
            Effect::Recall(query) => {
                let (session, is_agentos) = {
                    let state = lock(&inner.state);
                    (state.session.clone(), state.is_agentos)
                };
                let typed_out = super::memory::typed_out();
                tokio::spawn(async move {
                    if !typed_out.await {
                        return;
                    }
                    let params = json!({ "sessionId": session, "query": query });
                    let answer = match is_agentos {
                        true => inner.request("_agentos/memory", params).await,
                        false => Err("this agent has no memory to search".to_owned()),
                    };
                    let answer = answer.map(|answer| match answer["answer"].as_str() {
                        Some(answer) => answer.to_owned(),
                        None => String::new(),
                    });
                    let _ = inner.tx.send(Msg::Recalled(query, answer));
                });
            }
            Effect::SignIn(name) => {
                let params = json!({
                    "sessionId": lock(&inner.state).session, "name": name, "signIn": true,
                });
                tokio::spawn(async move {
                    let begun = inner.request("_agentos/servers", params).await;
                    let failed = match begun {
                        Ok(begun) => super::open_page(begun["url"].as_str().unwrap_or_default()),
                        Err(why) => Some(Msg::Error(why)),
                    };
                    if let Some(failed) = failed {
                        let _ = inner.tx.send(failed);
                    }
                });
            }
            Effect::NewSession => reopen(app, Reopen::New),
            Effect::Reload => reopen(app, Reopen::Same),
            Effect::OpenSession(id) => {
                let (known, can_load) = {
                    let state = lock(&inner.state);
                    (state.ids.get(&id).cloned(), state.can_load)
                };
                match known.filter(|_| can_load) {
                    Some(known) => {
                        let summary = app.sessions.iter().find(|s| s.id == id).cloned();
                        let title = summary.as_ref().map(|summary| summary.title.clone());
                        app.clear_session(summary);
                        reopen(app, Reopen::Load(known, title));
                    }
                    None => app.toast("this agent cannot open earlier sessions"),
                }
            }
            Effect::LoadSessions => {
                tokio::spawn(async move {
                    if let Err(why) = inner.list_sessions().await {
                        let _ = inner.tx.send(Msg::Error(why));
                    }
                });
            }
            Effect::LoadModels => {
                let models = lock(&inner.state).choices("model");
                app.set_models(models.into_iter().map(|model| model.value).collect());
            }
            Effect::LoadChoices(option) => {
                let state = lock(&inner.state);
                app.set_choices(state.choices(option), state.current(option));
            }
            Effect::Choose(option, value) => {
                let choices = lock(&inner.state).choices(option);
                let choice = choices.into_iter().find(|c| c.value == value)?;
                app.chosen(option, &choice);
                tokio::spawn(async move {
                    if let Err(why) = inner.set_option(option, value).await {
                        let _ = inner.tx.send(Msg::Error(why));
                    }
                });
            }
            Effect::SetModel(model) => reopen(app, Reopen::Option("model", model)),
            Effect::NextMode => {
                let state = lock(&inner.state);
                let modes = state.choices(MODE);
                let now = state.current(MODE);
                let at = modes.iter().position(|m| Some(m.value.as_str()) == now);
                drop(state);
                let next = modes.get(at.map_or(0, |at| at + 1) % modes.len().max(1));
                if let Some(next) = next {
                    return self.handle(app, Effect::Choose(MODE, next.value.clone()));
                }
            }
            // The TUI itself answers the cards.
            Effect::SetAutoApprove(_) => {}
            other => return Some(other),
        }
        None
    }

    /// A command that the agent answers like a prompt.
    fn command(&self, app: &mut App, command: &str) {
        app.start_command();
        let (inner, command) = (self.inner.clone(), command.to_owned());
        tokio::spawn(async move { inner.prompt(command, Vec::new(), Vec::new()).await });
    }

    /// Shows what the agent has to say.
    pub fn show(&self, app: &mut App, news: News) -> Vec<Effect> {
        match news {
            // It has stopped since, and `Gone` says so.
            News::Ready | News::Ended(_) if self.inner.has_ended() => {}
            News::Ready => {
                self.settings(app);
                let model = app.model.clone();
                return app.agent_ready(Ok(model));
            }
            News::Gone(why) => {
                if app.running() {
                    app.queue.clear();
                    app.run_ended(Some(why.clone()));
                }
                // The first reason says more than that it has stopped.
                if !matches!(app.phase, Phase::Unavailable(_)) {
                    app.phase = Phase::Unavailable(why);
                    self.settings(app);
                }
            }
            News::Update(update) => {
                self.settings(app);
                show_update(app, &update, &self.inner.cwd);
            }
            News::Mail(from, held) => return app.mail_waits(from, held),
            News::Agents(joined, left) => return app.agents_moved(joined, left),
            News::Asked(call) => {
                let id = show_call(app, &call, &self.inner.cwd, false);
                app.transcript
                    .update_tool(&id, |t| t.status = ToolStatus::Approval);
            }
            News::Answered(id, allowed) => app.transcript.update_tool(&id, |t| {
                t.status = match allowed {
                    true => ToolStatus::Requested,
                    false => ToolStatus::Denied,
                }
            }),
            News::Ended(Ok(reason)) => {
                app.run_stopped(&reason);
                return app.run_ended(None);
            }
            News::Ended(Err(why)) => return app.run_ended(Some(why)),
            News::Sessions(sessions, open) => {
                if let Some(open) = sessions.iter().find(|s| Some(s.id) == open) {
                    app.session = Some(open.clone());
                }
                app.set_sessions(sessions);
            }
        }
        Vec::new()
    }

    /// The names of the agent, its model and its mode.
    fn settings(&self, app: &mut App) {
        let state = lock(&self.inner.state);
        app.transcript.agent = (!state.is_agentos).then(|| state.agent.clone());
        app.can_steer = state.can_steer;
        let model = state.current("model").unwrap_or(&state.agent);
        if app.model != model {
            app.model = model.to_owned();
        }
        let name = |option: &str| {
            let now = state.current(option);
            let mut choices = state.choices(option).into_iter();
            choices
                .find(|c| Some(c.value.as_str()) == now)
                .map(|c| c.name)
        };
        app.mode = name(MODE);
        app.effort = name(EFFORT);
        app.named = state.title.clone();
    }

    /// Ends the agent: it gets a moment to store what it has. Returns the
    /// id and the name of the open session when it can be opened again.
    pub async fn end(mut self) -> Option<(String, String)> {
        lock(&self.inner.out).take();
        if let Some(child) = &mut self.child {
            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        }
        let mut state = lock(&self.inner.state);
        let id = state.session.take()?;
        if state.is_agentos {
            // Not there when nothing was said, or nothing could be saved.
            let record = Records::open().read(&id)?;
            return Some((id, record.title));
        }
        let title = state.title.take().filter(|_| state.can_load)?;
        Some((id, title))
    }
}

/// A form that one answer fills: some choices, words, or either.
#[derive(Debug, PartialEq)]
struct Form {
    /// The field of the choices, empty without any.
    field: String,
    choices: Vec<String>,
    /// The field that takes words.
    words: Option<String>,
}

impl Form {
    fn read(params: &Value) -> Option<Self> {
        let schema = &params["requestedSchema"];
        let mut form = Self {
            field: String::new(),
            choices: Vec::new(),
            words: None,
        };
        for (name, field) in schema["properties"].as_object()? {
            if field["type"] != "string" {
                return None;
            }
            match field["enum"].as_array() {
                Some(choices) if form.choices.is_empty() => {
                    let choices = choices.iter().filter_map(Value::as_str);
                    form.choices = choices.map(str::to_owned).collect();
                    form.field = name.clone();
                }
                None if form.words.is_none() => form.words = Some(name.clone()),
                _ => return None,
            }
        }
        // One answer must be enough.
        let required = schema["required"].as_array().map_or(0, Vec::len);
        let fields = usize::from(!form.choices.is_empty()) + usize::from(form.words.is_some());
        (fields == 1 || (fields == 2 && required == 0)).then_some(form)
    }

    fn result(&self, answer: &Answer) -> Value {
        let (field, said) = match answer {
            Answer::Choice(at) => (Some(&self.field), self.choices.get(*at)),
            Answer::Say(words) => (self.words.as_ref(), Some(words)),
            _ => (None, None),
        };
        match field.zip(said) {
            Some((field, said)) => json!({ "action": "accept", "content": { field: said } }),
            None => json!({ "action": "decline" }),
        }
    }
}

enum Reopen {
    New,
    /// The open one, with what the agent reads again.
    Same,
    /// This one, with its name.
    Load(String, Option<String>),
    Option(&'static str, String),
}

/// The id of the newest session in an answer to `session/list`. The protocol
/// sets no order and lets an agent leave the time out.
fn newest(answer: &Value) -> Option<String> {
    let listed = answer["sessions"].as_array()?.iter();
    let newest = listed
        .filter_map(|session| {
            let at = millis(session["updatedAt"].as_str().unwrap_or_default());
            Some((at, session["sessionId"].as_str()?))
        })
        // The first of equals.
        .reduce(|best, other| if other.0 > best.0 { other } else { best });
    newest.map(|(_, id)| id.to_owned())
}

fn options(answer: &Value) -> Option<Vec<Value>> {
    answer["configOptions"].as_array().cloned()
}

fn risk(kind: &str) -> &'static str {
    match kind {
        "read" | "search" => "reads only",
        "edit" | "delete" | "move" => "changes files",
        "execute" => "runs a program",
        "fetch" => "uses the network",
        _ => "uses a tool",
    }
}

/// What "always" covers, from the words of the option.
fn covers(option: &Value) -> String {
    let name = option["name"].as_str().unwrap_or_default();
    let name = name.strip_prefix("Always allow").unwrap_or(name);
    // Other agents allow it for the session.
    let name = name.trim().trim_end_matches("in this session");
    let name = name.trim_end_matches("in this project").trim();
    match name {
        "" => "calls like this".into(),
        name => name.to_owned(),
    }
}

fn show_update(app: &mut App, update: &Value, cwd: &std::path::Path) {
    let text = || update["content"]["text"].as_str().unwrap_or_default();
    match update["sessionUpdate"].as_str().unwrap_or_default() {
        "agent_message_chunk" => {
            let begins = !matches!(app.transcript.last(), Some(Entry::Assistant { .. }));
            if begins && !app.running() && after_question(app) {
                app.say(String::new());
            }
            let id = update["messageId"].as_str();
            if id.is_some() && id != app.answer_id.as_deref() {
                app.answer_id = id.map(str::to_owned);
                app.on_event(AgentEvent::TurnStarted { index: 0 });
            }
            let text = text().to_owned();
            app.on_event(AgentEvent::ModelResponseChunk { text });
        }
        "agent_thought_chunk" => {
            let text = text().to_owned();
            app.on_event(AgentEvent::ModelThinkingChunk { text });
        }
        "user_message_chunk" if update["_meta"]["agentos.dev/mail"].is_object() => {
            if let Some(mail) = Mail::of(&update["_meta"]["agentos.dev/mail"]) {
                app.transcript.push(Entry::Mail(mail));
            }
        }
        // The TUI shows what the person writes by itself; this is an
        // earlier conversation.
        "user_message_chunk" if !app.running() => match update["content"]["type"].as_str() {
            Some("image") => app.transcript.push(Entry::User("[image]".into())),
            _ => app.transcript.push(Entry::User(text().to_owned())),
        },
        "user_message_chunk" => app.joined(text()),
        "tool_call" | "tool_call_update" => {
            if !app.running() && after_question(app) {
                app.say(String::new());
            }
            show_call(app, update, cwd, true);
        }
        "plan" => {
            let entries = update["entries"].as_array().into_iter().flatten();
            let tasks = entries.map(|entry| {
                let status = match entry["status"].as_str() {
                    Some("completed") => "done",
                    Some("in_progress") => "in_progress",
                    _ => "pending",
                };
                json!({ "title": entry["content"], "status": status })
            });
            let input = json!({ "tasks": tasks.collect::<Vec<_>>() });
            let id = uuid::Uuid::now_v7().to_string();
            let list = Tool::new(id, TASK_LIST.into(), input, ToolStatus::Done);
            app.transcript.push(Entry::Tool(list.into()));
        }
        // Of this agent these are its skills, of another one its commands.
        "available_commands_update" => {
            let commands = update["availableCommands"].as_array().into_iter().flatten();
            app.set_skills(commands.filter_map(|command| {
                let about = command["description"].as_str().unwrap_or_default();
                Some((command["name"].as_str()?.to_owned(), about.to_owned()))
            }));
        }
        // No model call: the conversation got shorter.
        "usage_update" if update["_meta"]["agentos.dev/compacted"] == true => {
            app.context_tokens = update["used"].as_u64().unwrap_or_default();
        }
        "usage_update" => {
            if let Some(used) = update["used"].as_u64() {
                app.used(used, update["size"].as_u64());
            }
            // Other agents do not say what came from the cache.
            let parts = update["_meta"]["agentos.dev/usage"].clone();
            if let Ok(usage) = serde_json::from_value(parts) {
                app.since_open.add_call(&usage);
            }
        }
        "notice" => {
            let of = |key: &str| update[key].as_str().unwrap_or_default();
            let level = match of("severity") {
                "error" => Level::Error,
                "warning" => Level::Warn,
                _ => Level::Info,
            };
            app.notice(level, format!("{}: {}", of("title"), of("description")));
        }
        _ => {}
    }
}

fn fleet_of(mut news: Value) -> Msg {
    let me = news["me"].as_str().map(str::to_owned);
    let agents = serde_json::from_value(news["agents"].take());
    Msg::Fleet(me, agents.map_err(|error| error.to_string()))
}

fn after_question(app: &App) -> bool {
    matches!(
        app.transcript.last(),
        None | Some(Entry::User(_) | Entry::Images(_) | Entry::Mail(_))
    )
}

/// A call as the TUI knows its own ones.
fn tool_of(call: &Value) -> Tool {
    let id = call["toolCallId"].as_str().unwrap_or_default().to_owned();
    let input = match &call["rawInput"] {
        Value::Object(fields) => Value::Object(fields.clone()),
        _ => json!({}),
    };
    let kind = call["kind"].as_str().unwrap_or("tool");
    let name = match call["name"].as_str() {
        Some(name) => name,
        // The plan of another agent.
        None if kind == SWITCH_MODE => PLAN,
        None if kind == "execute" && input["command"].is_string() => "shell",
        None => kind,
    };
    let mut tool = Tool::new(id, name.to_owned(), input, ToolStatus::Requested);
    if call["name"].is_null() || kind == SWITCH_MODE {
        let title = call["title"].as_str();
        tool.title = title.map(|title| title.trim_start_matches("Plan: ").to_owned());
    }
    tool
}

/// Shows a call, or what is new about it, and returns its id.
fn show_call(app: &mut App, call: &Value, cwd: &std::path::Path, with_text: bool) -> String {
    let id = call["toolCallId"].as_str().unwrap_or_default().to_owned();
    if app.transcript.tool_index(&id).is_none() {
        app.add_tool(tool_of(call));
    }
    let change = change_of(call, cwd);
    let has_content = with_text && call["content"].is_array();
    let text = texts(call);
    let text = text.iter().map(|t| unfenced(t)).collect::<Vec<_>>();
    let text = text.join("\n");
    app.transcript.update_tool(&id, |t| {
        if let Some(fields) = call["rawInput"].as_object().filter(|f| !f.is_empty()) {
            t.input = Value::Object(fields.clone());
        }
        if let (Some(title), true) = (call["title"].as_str(), t.title.is_some()) {
            t.title = Some(title.trim_start_matches("Plan: ").to_owned());
        }
        // An extension of `agentos acp` made it by itself.
        let automatic = &call["_meta"][crate::acp::describe::AUTOMATIC];
        if let Some(about) = automatic["about"].as_str() {
            t.title = Some(about.to_owned());
            t.problem = automatic["problem"] == true;
        }
        // Only the first update says at which line the change is.
        if let Some(mut change) = change {
            change.whole |= t.change.as_ref().is_some_and(|known| {
                known.whole && known.old == change.old && known.new == change.new
            });
            t.change = Some(change);
        }
        let ended = match call["status"].as_str() {
            Some("in_progress") => {
                t.started.get_or_insert_with(std::time::Instant::now);
                t.status = ToolStatus::Running;
                None
            }
            Some("completed") => Some(ToolStatus::Done),
            Some("failed") => Some(ToolStatus::Failed),
            _ => None,
        };
        let Some(ended) = ended else {
            if has_content && !text.is_empty() {
                t.live = format!("{text}\n").into_bytes();
            }
            return;
        };
        t.duration_ms = t.started.map(|s| s.elapsed().as_millis() as u64);
        t.live.clear();
        // "Not run." says less than that the person refused.
        if t.status == ToolStatus::Denied {
            return;
        }
        t.status = ended;
        match ended {
            ToolStatus::Failed => t.error = has_content.then_some(text),
            _ if has_content => t.output = Some(text),
            _ => {}
        }
    });
    id
}

/// The texts in the content of a call.
fn texts(call: &Value) -> Vec<String> {
    let content = call["content"].as_array().into_iter().flatten();
    content
        .filter(|part| part["type"] == "content")
        .filter_map(|part| part["content"]["text"].as_str())
        .map(str::to_owned)
        .collect()
}

/// `text` without the code fence around all of it.
fn unfenced(text: &str) -> &str {
    let inside = || {
        let ticks = text.len() - text.trim_start_matches('`').len();
        let (fence, rest) = text.split_at_checked(ticks).filter(|_| ticks >= 3)?;
        let (_, body) = rest.split_once('\n')?;
        let body = body.trim_end().strip_suffix(fence)?;
        Some(body.strip_suffix('\n').unwrap_or(body))
    };
    inside().unwrap_or(text)
}

fn change_of(call: &Value, cwd: &std::path::Path) -> Option<Change> {
    let content = call["content"].as_array()?;
    let diff = content.iter().find(|part| part["type"] == "diff")?;
    let path = std::path::Path::new(diff["path"].as_str()?);
    let old = diff["oldText"].as_str();
    let new = diff["newText"].as_str()?;
    // The agent says at which line the change is. When that is where the
    // texts first differ, they start at line 1 of the file.
    let same = |old: &str| {
        let pairs = old.lines().zip(new.lines());
        pairs.take_while(|(old, new)| old == new).count() as u64 + 1
    };
    let line = call["locations"][0]["line"].as_u64();
    Some(Change {
        path: path.strip_prefix(cwd).unwrap_or(path).display().to_string(),
        whole: old.is_none_or(|old| line == Some(same(old))),
        old: old.unwrap_or_default().to_owned(),
        new: new.to_owned(),
    })
}

/// Milliseconds since 1970 of an RFC 3339 time in UTC.
pub fn millis(text: &str) -> Option<u64> {
    let part = |range: std::ops::Range<usize>| text.get(range)?.parse::<u64>().ok();
    let (year, month, day) = (part(0..4)?, part(5..7)?, part(8..10)?);
    let seconds = part(11..13)? * 3600 + part(14..16)? * 60 + part(17..19)?;
    // Howard Hinnant's `days_from_civil`.
    let year = year.checked_sub(u64::from(month <= 2))?;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day.checked_sub(1)?;
    let days = 365 * year + year / 4 - year / 100 + year / 400 + day_of_year;
    Some((days.checked_sub(719_468)? * 86_400 + seconds) * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        let mut app = App::new("~/p".into(), None, "m/x".into(), None);
        app.agent_ready(Ok("m/x".into()));
        app
    }

    fn cwd() -> &'static std::path::Path {
        std::path::Path::new("/p")
    }

    fn last_tool(app: &App) -> Tool {
        match app.transcript.last() {
            Some(Entry::Tool(tool)) => Tool::clone(tool),
            other => panic!("{other:?}"),
        }
    }

    // spec: agentos-code.R-027
    #[test]
    fn the_last_session_is_the_newest_in_whatever_order_they_come() {
        let of = |sessions: Value| newest(&json!({ "sessions": sessions }));
        let old = json!({ "sessionId": "old", "updatedAt": "2026-12-30T08:00:00Z" });
        let new = json!({ "sessionId": "new", "updatedAt": "2026-12-31T08:00:00Z" });
        let untimed = json!({ "sessionId": "untimed" });
        assert_eq!(of(json!([old, new, untimed])).as_deref(), Some("new"));
        assert_eq!(of(json!([new, old])).as_deref(), Some("new"));
        // Without times the first one, which most agents mean as the newest.
        let other = json!({ "sessionId": "other" });
        assert_eq!(of(json!([untimed, other])).as_deref(), Some("untimed"));
        assert_eq!(of(json!([])), None);
        assert_eq!(newest(&Value::Null), None);
    }

    // spec: agentos-code.R-022
    #[test]
    fn a_form_with_one_answer_becomes_a_question() {
        let read = |properties: Value, required: Value| {
            Form::read(&json!({
                "requestedSchema": { "properties": properties, "required": required },
            }))
        };
        let text = json!({ "type": "string" });
        let colors = json!({ "type": "string", "enum": ["red", "blue"] });
        let either = read(json!({ "answer": colors, "other": text }), json!([]));
        let either = either.expect("a question");
        assert_eq!(
            either.result(&Answer::Choice(1)),
            json!({ "action": "accept", "content": { "answer": "blue" } })
        );
        assert_eq!(
            either.result(&Answer::Say("teal".into())),
            json!({ "action": "accept", "content": { "other": "teal" } })
        );
        assert_eq!(either.result(&Answer::Deny), json!({ "action": "decline" }));
        assert!(read(json!({ "answer": text }), json!(["answer"])).is_some());
        // More than one thing, or something else than text.
        assert_eq!(read(json!({ "a": text, "b": text }), json!([])), None);
        assert_eq!(read(json!({ "a": colors, "b": text }), json!(["a"])), None);
        assert_eq!(read(json!({ "a": { "type": "number" } }), json!([])), None);
        assert_eq!(read(json!({}), json!([])), None);
    }

    // spec: extensions.R-013
    #[test]
    fn a_call_of_an_extension_is_a_row_that_says_how_it_ended() {
        use agentos_core::events::AutomaticOutcome::{Clean, Failed, Said};
        let mut app = app();
        let mut ended = |outcome| {
            let input = json!({ "files": ["/p/a.py"] });
            for outcome in [None, Some(&outcome)] {
                let update =
                    crate::acp::describe::automatic("1", "c.check", "a.py", &input, outcome);
                show_update(&mut app, &update, cwd());
            }
            last_tool(&app)
        };
        let title = |tool: &Tool| tool.title.clone().unwrap();

        let row = ended(Clean);
        assert_eq!(
            (row.name.as_str(), row.status),
            ("c.check", ToolStatus::Done)
        );
        assert_eq!(title(&row), "a.py · nothing found");
        let row = ended(Said {
            text: "line 1".into(),
            problem: true,
        });
        assert_eq!(title(&row), "a.py · problems found");
        assert!(row.problem && row.output.as_deref() == Some("line 1"));
        let row = ended(Failed { why: "gone".into() });
        assert_eq!(
            (row.status, row.error),
            (ToolStatus::Failed, Some("gone".into()))
        );
    }

    #[test]
    fn an_edit_keeps_its_diff_and_its_line_numbers() {
        let mut app = app();
        let diff = json!({
            "type": "diff", "path": "/p/src/a.rs", "oldText": "a\nb\n", "newText": "a\nc\n",
        });
        let call = json!({
            "sessionUpdate": "tool_call", "toolCallId": "1", "name": "edit_file",
            "title": "Edit src/a.rs", "kind": "edit", "status": "pending",
            "rawInput": { "path": "src/a.rs" },
            "locations": [{ "path": "/p/src/a.rs", "line": 2 }], "content": [diff],
        });
        show_update(&mut app, &call, cwd());
        let change = last_tool(&app).change.unwrap();
        assert_eq!((change.path.as_str(), change.whole), ("src/a.rs", true));
        // The last update has the diff again, without its line.
        let done = json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "1", "status": "completed",
            "content": call["content"],
        });
        show_update(&mut app, &done, cwd());
        let tool = last_tool(&app);
        assert_eq!(tool.status, ToolStatus::Done);
        assert!(tool.change.is_some_and(|change| change.whole));
    }

    #[test]
    fn a_command_of_another_agent_reads_like_our_own() {
        let mut app = app();
        let call = json!({
            "sessionUpdate": "tool_call", "toolCallId": "1", "title": "bash", "kind": "execute",
            "status": "in_progress", "rawInput": { "command": "ls" },
        });
        show_update(&mut app, &call, cwd());
        let output = |text: &str| json!([{ "type": "content", "content": { "type": "text", "text": text } }]);
        let mut update = json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "1",
            "content": output("```\none\n```"),
        });
        show_update(&mut app, &update, cwd());
        assert_eq!(last_tool(&app).live, b"one\n");
        update["status"] = json!("completed");
        update["content"] = output("````\none\n```\ntwo\n````");
        show_update(&mut app, &update, cwd());
        let tool = last_tool(&app);
        assert_eq!(tool.name, "shell");
        assert_eq!(tool.output.as_deref(), Some("one\n```\ntwo"));
    }

    #[test]
    fn a_loaded_answer_comes_together() {
        let mut app = app();
        for (kind, text) in [
            ("user_message_chunk", "hi"),
            ("agent_message_chunk", "hel"),
            ("agent_message_chunk", "lo"),
        ] {
            let update = json!({
                "sessionUpdate": kind, "content": { "type": "text", "text": text },
            });
            show_update(&mut app, &update, cwd());
        }
        assert!(matches!(
            app.transcript.last(),
            Some(Entry::Assistant { text }) if text == "hello"
        ));
        // Two answers with nothing between them stay two paragraphs.
        for (id, text) in [("a", "One"), ("a", "."), ("b", "Two.")] {
            let update = json!({
                "sessionUpdate": "agent_message_chunk", "messageId": id,
                "content": { "type": "text", "text": text },
            });
            show_update(&mut app, &update, cwd());
        }
        assert!(matches!(
            app.transcript.last(),
            Some(Entry::Assistant { text }) if text == "hello\n\nOne.\n\nTwo."
        ));
    }

    #[test]
    fn always_says_what_it_covers() {
        let named = |name: &str| covers(&json!({ "name": name }));
        assert_eq!(
            named("Always allow file edits in this session"),
            "file edits"
        );
        assert_eq!(named("Always allow `ls` in this project"), "`ls`");
        assert_eq!(named("Always allow"), "calls like this");
    }

    #[test]
    fn times_are_read() {
        assert_eq!(millis("1970-01-02T00:00:01Z"), Some(86_401_000));
        assert_eq!(millis("2026-12-29T13:18:05.123Z"), Some(1_798_550_285_000));
        assert_eq!(millis("yesterday"), None);
    }
}
