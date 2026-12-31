//! An editor and a model for the tests.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::response::IntoResponse as _;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// One answer of the model.
pub enum Step {
    Text(String),
    Calls(Vec<(String, Value)>),
}

/// Gives the answers in order and keeps what it was asked.
#[derive(Default)]
pub struct Model {
    steps: Mutex<VecDeque<Step>>,
    asked: Mutex<Vec<Value>>,
}

impl Model {
    pub fn last_request(&self) -> String {
        self.asked.lock().unwrap().last().unwrap().to_string()
    }

    pub fn last_message(&self) -> String {
        let asked = self.asked.lock().unwrap();
        let messages = asked.last().unwrap()["messages"].as_array().unwrap();
        messages.last().unwrap().to_string()
    }

    pub fn all_requests(&self) -> String {
        json!(*self.asked.lock().unwrap()).to_string()
    }

    pub fn last_model(&self) -> String {
        let asked = self.asked.lock().unwrap();
        asked.last().unwrap()["model"].as_str().unwrap().to_owned()
    }
}

async fn answer(State(model): State<Arc<Model>>, body: String) -> axum::response::Response {
    model
        .asked
        .lock()
        .unwrap()
        .push(serde_json::from_str(&body).unwrap());
    let step = model.steps.lock().unwrap().pop_front();
    let mut events = Vec::new();
    let end = match step.unwrap_or(Step::Text("nothing left to say".into())) {
        Step::Text(text) => {
            for piece in text.split_inclusive(' ') {
                events.push(json!({ "choices": [{ "delta": { "content": piece } }] }));
            }
            "stop"
        }
        Step::Calls(calls) => {
            for (index, (name, input)) in calls.into_iter().enumerate() {
                let id = format!("call_{}", uuid::Uuid::new_v4().simple());
                events.push(json!({ "choices": [{ "delta": { "tool_calls": [{
                    "index": index, "id": id, "type": "function",
                    "function": { "name": name, "arguments": input.to_string() },
                }] } }] }));
            }
            "tool_calls"
        }
    };
    events.push(json!({ "choices": [{ "delta": {}, "finish_reason": end }] }));
    events.push(json!({ "usage": { "prompt_tokens": 11, "completion_tokens": 7 } }));
    let mut body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    ([("content-type", "text/event-stream")], body).into_response()
}

async fn models() -> axum::Json<Value> {
    axum::Json(json!({ "data": [{ "id": "first" }, { "id": "second" }] }))
}

/// A person's machine: a home, a project, a configuration and a model.
pub struct Home {
    dir: tempfile::TempDir,
    config: Value,
    pub model: Arc<Model>,
}

impl Home {
    pub async fn new(steps: impl IntoIterator<Item = Step>) -> Self {
        let model = Arc::new(Model {
            steps: Mutex::new(steps.into_iter().collect()),
            ..Model::default()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new()
            .route("/v1/models", axum::routing::get(models))
            .fallback(axum::routing::post(answer))
            .with_state(model.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let config = json!({
            "model": "test/first",
            "providers": { "test": {
                "type": "openai-compatible", "baseURL": format!("http://{address}/v1"),
                "apiKey": "a-key-for-the-test",
            } },
        });
        let home = Self {
            dir: tempfile::tempdir().unwrap(),
            config,
            model,
        };
        home.folder("project");
        home.write_config(&home.config);
        home
    }

    pub fn folder(&self, name: &str) -> PathBuf {
        let folder = self.dir.path().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    pub fn project(&self) -> PathBuf {
        self.dir.path().join("project")
    }

    /// Adds `more` to the configuration.
    pub fn configure(&self, more: Value) {
        let mut config = self.config.clone();
        for (key, value) in more.as_object().unwrap() {
            config[key] = value.clone();
        }
        self.write_config(&config);
    }

    pub fn write_config(&self, config: &Value) {
        let path = self.dir.path().join("agentos.jsonc");
        std::fs::write(path, config.to_string()).unwrap();
    }

    /// `program` on this machine.
    pub fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env("HOME", self.dir.path())
            // Not the programs that the developer has installed.
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.folder("bin").display()),
            )
            .env("AGENTOS_USER_CONFIG", self.dir.path().join("agentos.jsonc"))
            .env("RUST_LOG", "off")
            .env_remove("AGENTOS_DATABASE_URL")
            .env_remove("AGENTOS_SESSION_DB")
            .env_remove("AGENTOS_MODEL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    pub fn editor(&self) -> Editor {
        let mut process = self
            .command(env!("CARGO_BIN_EXE_agentos"))
            .arg("acp")
            // As an editor does: not in the folder of a project.
            .current_dir(self.folder("elsewhere"))
            .spawn()
            .unwrap();
        Editor {
            input: process.stdin.take(),
            output: BufReader::new(process.stdout.take().unwrap()).lines(),
            process,
            schema: Schema::load(),
            answers: Box::new(|_, _| None),
            next_id: 0,
            methods: HashMap::new(),
            early: HashMap::new(),
            updates: Vec::new(),
            asked: Vec::new(),
            taken_back: Vec::new(),
            news: Vec::new(),
        }
    }
}

/// What a capable editor says it can do.
pub fn abilities() -> Value {
    json!({
        "auth": { "terminal": true },
        "elicitation": { "form": {} },
        "plan": {},
        "session": { "notices": {}, "compaction": {} },
    })
}

type Answers = Box<dyn FnMut(&str, &Value) -> Option<Result<Value, Value>> + Send>;

pub struct Editor {
    process: Child,
    input: Option<ChildStdin>,
    output: Lines<BufReader<ChildStdout>>,
    schema: Schema,
    /// Answers the requests of the agent; `None` leaves one open.
    pub answers: Answers,
    next_id: u64,
    methods: HashMap<u64, String>,
    early: HashMap<u64, Result<Value, Value>>,
    updates: Vec<Value>,
    asked: Vec<(Value, String, Value)>,
    taken_back: Vec<Value>,
    /// Notifications that only AgentOS sends.
    pub news: Vec<(String, Value)>,
}

impl Editor {
    /// The first news of this kind that was not read yet.
    pub async fn until_news(&mut self, method: &str) -> Value {
        loop {
            if let Some(at) = self.news.iter().position(|(kind, _)| kind == method) {
                return self.news.remove(at).1;
            }
            self.turn().await;
        }
    }

    pub async fn send_line(&mut self, line: &str) {
        let input = self.input.as_mut().unwrap();
        input
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        input.flush().await.unwrap();
    }

    /// The next message of the agent, as it is.
    pub async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(30), self.output.next_line());
        let line = line.await.expect("the agent says nothing").unwrap();
        let line = line.expect("the agent is gone");
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("not a message: {line:?}"))
    }

    /// Reads one message and does what an editor does with it.
    async fn turn(&mut self) {
        let message = self.next().await;
        assert_eq!(message["jsonrpc"], "2.0");
        let Some(method) = message["method"].as_str() else {
            let id = message["id"]
                .as_u64()
                .unwrap_or_else(|| panic!("{message}"));
            let method = self.methods.remove(&id).expect("an answer to a request");
            let result = match message.get("error") {
                Some(error) => Err(error.clone()),
                None => {
                    self.schema.check(&method, "Response", &message["result"]);
                    Ok(message["result"].clone())
                }
            };
            self.early.insert(id, result);
            return;
        };
        let params = &message["params"];
        let Some(id) = message.get("id") else {
            self.schema.check(method, "Notification", params);
            match method {
                "session/update" => self.updates.push(params["update"].clone()),
                "$/cancel_request" => self.taken_back.push(params["requestId"].clone()),
                // Every turn ends with one that says that nothing waits.
                "_agentos/mail" if params["from"] == json!([]) => {}
                "_agentos/mail" | "_agentos/fleet" | "_agentos/peers" | "_agentos/terminal" => {
                    self.news.push((method.to_owned(), params.clone()));
                }
                other => panic!("an unexpected notification {other}"),
            }
            return;
        };
        self.schema.check(method, "Request", params);
        self.asked
            .push((id.clone(), method.to_owned(), params.clone()));
        let answer = match (self.answers)(method, params) {
            Some(Ok(result)) => {
                self.schema.check(method, "Response", &result);
                json!({ "jsonrpc": "2.0", "id": id, "result": result })
            }
            Some(Err(error)) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
            None => return,
        };
        self.send_line(&answer.to_string()).await;
    }

    /// Sends a request and returns its number.
    async fn start(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.methods.insert(id, method.to_owned());
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.send_line(&request.to_string()).await;
        id
    }

    pub async fn response(&mut self, id: u64) -> Result<Value, Value> {
        loop {
            if let Some(response) = self.early.remove(&id) {
                return response;
            }
            self.turn().await;
        }
    }

    pub async fn try_request(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.start(method, params).await;
        self.response(id).await
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Value {
        self.schema.check(method, "Request", &params);
        let result = self.try_request(method, params).await;
        result.unwrap_or_else(|error| panic!("{method}: {error}"))
    }

    pub async fn notify(&mut self, method: &str, params: Value) {
        self.schema.check(method, "Notification", &params);
        let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.send_line(&message.to_string()).await;
    }

    pub async fn hello(&mut self, abilities: Value) -> Value {
        let params = json!({ "protocolVersion": 1, "clientCapabilities": abilities });
        self.request("initialize", params).await
    }

    pub async fn new_session(&mut self, folder: &Path) -> String {
        let params = json!({ "cwd": folder, "mcpServers": [] });
        let made = self.request("session/new", params).await;
        made["sessionId"].as_str().unwrap().to_owned()
    }

    pub async fn load(&mut self, session: &str, folder: &Path) -> Value {
        let params = json!({ "sessionId": session, "cwd": folder, "mcpServers": [] });
        self.request("session/load", params).await
    }

    /// A turn for what other agents wrote.
    pub async fn read_mail(&mut self, session: &str, go_on: bool) -> Result<Value, Value> {
        let params = json!({
            "sessionId": session, "prompt": [],
            "_meta": { "agentos.dev/mail": { "goOn": go_on } },
        });
        self.schema.check("session/prompt", "Request", &params);
        self.try_request("session/prompt", params).await
    }

    pub async fn start_prompt(&mut self, session: &str, text: &str) -> u64 {
        let prompt = json!([{ "type": "text", "text": text }]);
        let params = json!({ "sessionId": session, "prompt": prompt });
        self.schema.check("session/prompt", "Request", &params);
        self.start("session/prompt", params).await
    }

    pub async fn prompt(&mut self, session: &str, text: &str) -> Value {
        let id = self.start_prompt(session, text).await;
        self.response(id)
            .await
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Reads on until an update fits.
    pub async fn until(&mut self, fits: impl Fn(&Value) -> bool) {
        while !self.updates.iter().any(&fits) {
            self.turn().await;
        }
    }

    pub async fn until_asked(&mut self, method: &str) {
        let before = self.asked.len();
        while !self.asked[before..]
            .iter()
            .any(|(_, asked, _)| asked == method)
        {
            self.turn().await;
        }
    }

    /// Whether the agent cancelled the last request of this method.
    pub fn took_back(&self, method: &str) -> bool {
        let last = self
            .asked
            .iter()
            .rev()
            .find(|(_, asked, _)| asked == method);
        last.is_some_and(|(id, ..)| self.taken_back.contains(id))
    }

    /// The updates so far, once.
    pub fn take(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.updates)
    }

    /// The parameters of the requests of this method so far, once.
    pub fn asked(&mut self, method: &str) -> Vec<Value> {
        let (these, others) = std::mem::take(&mut self.asked)
            .into_iter()
            .partition(|(_, asked, _)| asked == method);
        self.asked = others;
        let these: Vec<(Value, String, Value)> = these;
        these.into_iter().map(|(.., params)| params).collect()
    }

    /// Goes away, as an editor that is closed.
    pub async fn close(mut self) -> std::process::ExitStatus {
        self.input = None;
        // Everything it still says must be a message, too.
        while let Ok(Some(line)) = self.output.next_line().await {
            let _: Value = serde_json::from_str(&line).expect("a message");
        }
        self.process.wait().await.unwrap()
    }
}

struct Schema {
    whole: Value,
    checks: HashMap<String, jsonschema::Validator>,
}

impl Schema {
    fn load() -> Self {
        Self {
            whole: serde_json::from_str(include_str!("schema-v1.json")).unwrap(),
            checks: HashMap::new(),
        }
    }

    fn check(&mut self, method: &str, kind: &str, value: &Value) {
        // The protocol leaves such names to extensions of an agent.
        if method.starts_with('_') {
            return;
        }
        let types = self.whole["$defs"].as_object().unwrap();
        let found = types
            .iter()
            .find(|(name, of)| of["x-method"] == method && name.ends_with(kind));
        let name = found
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| panic!("{method} has no {kind} in the schema"));
        self.check_type(&name, value);
        if method == "session/update" {
            self.check_type("SessionUpdate", &value["update"]);
        }
    }

    /// Also refuses fields that the type does not have: the schema itself
    /// lets a misspelled one pass.
    fn check_type(&mut self, name: &str, value: &Value) {
        let check = self.checks.entry(name.to_owned()).or_insert_with(|| {
            let schema = json!({
                "$schema": self.whole["$schema"],
                "$defs": self.whole["$defs"],
                "$ref": format!("#/$defs/{name}"),
                "unevaluatedProperties": false,
            });
            jsonschema::validator_for(&schema).unwrap()
        });
        let errors: Vec<String> = check.iter_errors(value).map(|e| e.to_string()).collect();
        assert!(errors.is_empty(), "not a {name}: {errors:?}\n{value:#}");
    }
}
