//! Runs go on after a restart of the server (ADR 0055). Every server here
//! has its own runtime, so that a test can end it without any goodbye.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos::auto_mode::Mode;
use agentos::prelude::*;
use agentos::session::SessionStore;
use agentos::session::sqlite::SqliteSessionStore;
use agentos_core::message::{ContentBlock, Role};
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, StopReason, Usage};
use agentos_core::permission::{Decision as Rule, PermissionPolicy, PermissionRequest};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_server::api::RunStatus;
use agentos_server::broker::Decision;
use agentos_server::events::ExecutionEvent;
use agentos_server::persist::{ExecutionRow, ExecutionStore};
use agentos_server::state::ServerConfig;
use agentos_server::supervisor::Submission;
use agentos_server::{ServerSettings, ServerState};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

#[path = "durable_resume/discord.rs"]
mod discord;

/// What the model answers, by how often it answered in the conversation.
#[derive(Clone)]
enum Answer {
    Text(&'static str),
    Calls(Vec<(&'static str, Value)>),
}

/// Knows nothing but the request, as a real model after a restart.
struct Model {
    answers: Vec<Answer>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

#[async_trait::async_trait]
impl Provider for Model {
    fn name(&self) -> &str {
        "mock"
    }
    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let turn = request
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .count();
        self.requests.lock().expect("requests").push(request);
        let (content, stop_reason) = match self.answers.get(turn) {
            Some(Answer::Text(text)) => (
                vec![ContentBlock::Text {
                    text: (*text).into(),
                }],
                StopReason::EndTurn,
            ),
            Some(Answer::Calls(calls)) => (
                calls
                    .iter()
                    .enumerate()
                    .map(|(i, (name, input))| ContentBlock::ToolUse {
                        id: format!("call-{turn}-{i}"),
                        name: (*name).into(),
                        input: input.clone(),
                    })
                    .collect(),
                StopReason::ToolUse,
            ),
            None => return Err(ProviderError::Protocol("no answer left".into())),
        };
        let response = ModelResponse {
            content,
            stop_reason,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            },
        };
        Ok(Box::pin(futures::stream::iter([Ok(
            ProviderEvent::Completed(Box::new(response)),
        )])))
    }
}

/// Writes the `n` of each run of it as a line to a file, as an outside
/// action that a crash cannot undo. With `hold` it then waits for the test,
/// with `until` for a file of that name.
struct Act {
    name: &'static str,
    repeatable: bool,
    log: PathBuf,
    open: CancellationToken,
    /// Every call waits, also one without `hold`.
    hold_all: bool,
}

#[async_trait::async_trait]
impl Tool for Act {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "acts"
    }
    fn input_schema(&self) -> &Value {
        static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| json!({"type": "object"}))
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ExternalProcess
    }
    fn repeatable(&self) -> bool {
        self.repeatable
    }
    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        use std::io::Write;
        let n = input["n"].as_str().unwrap_or("?");
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .and_then(|mut file| writeln!(file, "{n}"))
            .expect("log");
        if let Some(file) = input["until"].as_str() {
            let file = self.log.with_file_name(file);
            while !file.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        if self.hold_all || input.get("hold").is_some() {
            tokio::select! {
                _ = self.open.cancelled() => {}
                _ = ctx.cancellation.cancelled() => return Err(ToolError::Cancelled),
            }
        }
        Ok(ToolOutput::text(format!("ran {n}")))
    }
}

/// What outlives a restart: the database, what the tools did, and the
/// model with the requests it saw.
struct World {
    root: PathBuf,
    /// Deletes `root` at the end, unless it is somebody else's.
    _dir: Option<tempfile::TempDir>,
    answers: Vec<Answer>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
    settings: ServerSettings,
    auto: Mode,
    /// What the policy says to every call, also while a server runs.
    rule: Arc<Mutex<Rule>>,
    hold_all: bool,
}

/// Every call gets the same answer.
struct Always(Arc<Mutex<Rule>>);

#[async_trait::async_trait]
impl PermissionPolicy for Always {
    async fn evaluate(&self, _request: &PermissionRequest) -> Rule {
        *self.0.lock().expect("rule")
    }
}

struct Server {
    runtime: Runtime,
    state: Arc<ServerState>,
    /// Lets the calls with `hold` end.
    open: CancellationToken,
}

impl World {
    fn new(answers: Vec<Answer>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let world = Self::at(dir.path(), answers);
        Self {
            _dir: Some(dir),
            ..world
        }
    }

    fn at(root: &Path, answers: Vec<Answer>) -> Self {
        let mut settings = ServerSettings::default();
        settings.execution.resume_after_restart = true;
        settings.execution.shutdown_grace = Duration::from_millis(300);
        Self {
            root: root.to_path_buf(),
            _dir: None,
            answers,
            requests: Arc::default(),
            settings,
            auto: Mode::Ask,
            rule: Arc::new(Mutex::new(Rule::Allow)),
            hold_all: false,
        }
    }

    fn set_rule(&self, rule: Rule) {
        *self.rule.lock().expect("rule") = rule;
    }

    fn start(&self) -> Server {
        let runtime = runtime();
        let open = CancellationToken::new();
        let state = runtime.block_on(async {
            let store = SqliteSessionStore::open(&self.root.join("db.sqlite3")).await;
            self.server(store.expect("sessions"), &open).await
        });
        Server {
            runtime,
            state,
            open,
        }
    }

    async fn server(
        &self,
        sessions: SqliteSessionStore,
        open: &CancellationToken,
    ) -> Arc<ServerState> {
        let sessions: Arc<dyn SessionStore> = Arc::new(sessions);
        let act = |name, repeatable| {
            Arc::new(Act {
                name,
                repeatable,
                log: self.log(),
                open: open.clone(),
                hold_all: self.hold_all,
            })
        };
        let agent = Agent::builder()
            .name("durable")
            .workspace(&self.root)
            .model("mock/model")
            .with_provider(Arc::new(Model {
                answers: self.answers.clone(),
                requests: self.requests.clone(),
            }))
            .with_session_store(sessions.clone())
            .with_policy(Arc::new(Always(self.rule.clone())))
            .with_tool(act("act", false))
            .with_tool(act("look", true))
            .build()
            .expect("agent");
        let config = ServerConfig::new(
            agent,
            sessions,
            self.root.join("db.sqlite3"),
            self.settings.clone(),
            Vec::new(),
        )
        .with_auto_mode(self.auto, None);
        ServerState::start(config).await.expect("server")
    }

    fn log(&self) -> PathBuf {
        self.root.join("ran.log")
    }

    /// What the tools did, in order.
    fn ran(&self) -> Vec<String> {
        ran(&self.log())
    }

    /// The text of every tool result the model saw last.
    fn last_results(&self) -> Vec<String> {
        let requests = self.requests.lock().expect("requests");
        let last = requests.last().expect("a request");
        last.messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }

    fn requests(&self) -> usize {
        self.requests.lock().expect("requests").len()
    }
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
}

fn ran(log: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

async fn submit(state: &ServerState, principal: &str) -> String {
    let session = state.store.create_session("durable").await;
    let submission = state
        .supervisor
        .submit_with_images_and_policy(
            session.expect("session").to_string(),
            "go".into(),
            Vec::new(),
            None,
            None,
            principal,
            None,
            "hash",
            agentos::RunToolPolicy::default().with_owner(true),
            Vec::new(),
            None,
            None,
            None,
        )
        .await;
    match submission {
        Ok(Submission::Created(entry)) => entry.spec.id.clone(),
        _ => panic!("submission was not accepted"),
    }
}

impl Server {
    fn submit(&self) -> String {
        self.runtime.block_on(submit(&self.state, "local"))
    }

    /// Waits until `check` finds what it looks for.
    fn until<T>(&self, what: &str, mut check: impl AsyncFnMut(&ServerState) -> Option<T>) -> T {
        self.runtime.block_on(async {
            for _ in 0..2_000 {
                if let Some(found) = check(&self.state).await {
                    return found;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("never: {what}")
        })
    }

    fn row(&self, id: &str) -> ExecutionRow {
        self.until("a row", async |state| {
            state.executions.get_execution(id).await.expect("row")
        })
    }

    fn end(&self, id: &str) -> ExecutionRow {
        self.until("the run ends", async |state| {
            let row = state.executions.get_execution(id).await.expect("row");
            row.filter(|row| row.status.is_terminal())
        })
    }

    /// The names of the saved events, whose numbers must only go up.
    fn events(&self, id: &str) -> Vec<ExecutionEvent> {
        self.runtime.block_on(async {
            let events = self.state.executions.load_events(id, 0).await;
            let events = events.expect("events");
            assert!(events.windows(2).all(|pair| pair[0].seq < pair[1].seq));
            events
                .iter()
                .map(|event| {
                    let envelope: agentos_server::events::EventEnvelope =
                        serde_json::from_str(&event.event).expect("envelope");
                    envelope.data.event
                })
                .collect()
        })
    }

    /// The card that waits for an answer.
    fn card(&self, id: &str) -> String {
        self.until("a card", async |state| {
            state.broker.pending_permission_ids(id).await.pop()
        })
    }

    fn decide(&self, id: &str, card: &str, decision: Decision) {
        self.runtime
            .block_on(self.state.broker.decide(id, card, decision))
            .expect("decided");
    }

    /// Ends the server at once, as `kill -9` does.
    fn kill(self) {
        drop(self.state);
        self.runtime.shutdown_timeout(Duration::from_secs(10));
    }

    /// Stops it as a deploy does.
    fn stop(self) {
        self.runtime.block_on(self.state.shutdown());
        self.kill();
    }
}

fn call(name: &'static str, n: &str) -> (&'static str, Value) {
    (name, json!({ "n": n }))
}

fn held(name: &'static str, n: &str) -> (&'static str, Value) {
    (name, json!({ "n": n, "hold": true }))
}

fn count(events: &[ExecutionEvent], is: fn(&ExecutionEvent) -> bool) -> usize {
    events.iter().filter(|event| is(event)).count()
}

fn is_resumed(event: &ExecutionEvent) -> bool {
    matches!(event, ExecutionEvent::ExecutionResumed { .. })
}

// spec: durable-execution.R-007
// spec: durable-execution.R-009
// spec: durable-execution.R-012
#[test]
fn a_killed_run_goes_on_from_its_last_saved_step() {
    let world = World::new(vec![
        Answer::Calls(vec![call("act", "a")]),
        Answer::Calls(vec![call("act", "b"), held("act", "c"), held("look", "d")]),
        Answer::Text("done"),
    ]);
    let server = world.start();
    let id = server.submit();
    server.until("b has a saved result and c and d run", async |state| {
        let steps = state.executions.run_steps(&id).await.expect("steps");
        let saved = steps.iter().filter(|step| step.result.is_some()).count();
        (saved == 2 && world.ran().len() == 4).then_some(())
    });
    let started = server.row(&id).started_ms;
    server.kill();

    let server = world.start();
    server.open.cancel();
    let row = server.end(&id);

    assert_eq!(row.status, RunStatus::Completed, "{row:?}");
    let mut ran = world.ran();
    ran.sort();
    assert_eq!(ran, ["a", "b", "c", "d", "d"], "only `look` ran again");
    let results = world.last_results();
    assert_eq!(results[..2], ["ran a", "ran b"]);
    assert!(results[2].contains("may have partly run"), "{results:?}");
    assert_eq!(results[3], "ran d");
    assert_eq!(world.requests(), 3, "no answer was asked for twice");
    assert_eq!((row.turns, row.input_tokens), (Some(3), Some(30)));
    assert_eq!(row.started_ms, started);

    let events = server.events(&id);
    assert_eq!(count(&events, is_resumed), 1);
    assert!(matches!(
        events.last(),
        Some(ExecutionEvent::ExecutionCompleted { .. })
    ));
    let steps = server.runtime.block_on(async {
        let store = &server.state.executions;
        assert!(store.run_record(&id).await.expect("record").is_none());
        store.run_steps(&id).await.expect("steps")
    });
    assert!(steps.is_empty(), "nothing is left after the end");
}

// spec: durable-execution.R-001
// spec: durable-execution.R-016
#[test]
fn some_runs_do_not_go_on() {
    let answers = vec![
        Answer::Calls(vec![held("act", "a")]),
        Answer::Text("never asked for"),
    ];
    for case in ["switched off", "discord", "cancelled", "nothing saved"] {
        let mut world = World::new(answers.clone());
        let server = world.start();
        let principal = if case == "discord" {
            "gateway:42"
        } else {
            "local"
        };
        let id = server.runtime.block_on(submit(&server.state, principal));
        server.until("the call runs", async |_| {
            (world.ran().len() == 1).then_some(())
        });
        match case {
            "switched off" => world.settings.execution.resume_after_restart = false,
            "cancelled" => {
                let marked = server.state.executions.mark_cancelling(&id);
                server.runtime.block_on(marked).expect("cancelling");
            }
            "nothing saved" => {
                let pool = server.state.store.sqlite_pool_handle().expect("pool");
                let delete = sqlx::query("DELETE FROM run_records").execute(&pool);
                server.runtime.block_on(delete).expect("delete");
            }
            _ => {}
        }
        server.kill();

        let server = world.start();
        let row = server.end(&id);

        assert_eq!(row.status, RunStatus::Failed, "{case}");
        let class = row.error_class.as_deref();
        assert_eq!(class, Some("interrupted_by_restart"), "{case}");
        assert_eq!((world.requests(), world.ran().len()), (1, 1), "{case}");
    }
}

// spec: durable-execution.R-014
#[test]
fn the_third_crash_in_a_row_ends_the_run() {
    let world = World::new(vec![Answer::Calls(vec![held("look", "a")])]);
    let mut server = world.start();
    let id = server.submit();
    for crash in 1..=3 {
        server.until("the call runs", async |_| {
            (world.ran().len() == crash).then_some(())
        });
        server.kill();
        server = world.start();
    }
    let row = server.end(&id);
    assert_eq!(row.error_class.as_deref(), Some("interrupted_by_restart"));
    assert_eq!(world.ran().len(), 3);
}

// spec: durable-execution.R-014
#[test]
fn a_new_step_starts_the_crash_count_again() {
    let mut answers: Vec<_> = (0..5)
        .map(|n| Answer::Calls(vec![held("act", &n.to_string())]))
        .collect();
    answers.push(Answer::Text("done"));
    let world = World::new(answers);
    let mut server = world.start();
    let id = server.submit();
    for crash in 1..=5 {
        server.until("the next call runs", async |_| {
            (world.ran().len() == crash).then_some(())
        });
        server.kill();
        server = world.start();
    }
    assert_eq!(server.end(&id).status, RunStatus::Completed);
}

// spec: durable-execution.R-015
#[test]
fn planned_stops_are_not_counted_as_crashes() {
    let world = World::new(vec![
        Answer::Calls(vec![held("look", "a")]),
        Answer::Text("done"),
    ]);
    let mut server = world.start();
    let id = server.submit();
    for stop in 1..=10 {
        server.until("the call runs", async |_| {
            (world.ran().len() == stop).then_some(())
        });
        server.stop();
        server = world.start();
    }
    server.open.cancel();
    assert_eq!(server.end(&id).status, RunStatus::Completed);
    assert_eq!(count(&server.events(&id), is_resumed), 10);
}

// spec: durable-execution.R-021
#[test]
fn a_planned_stop_finishes_the_step_and_starts_no_new_one() {
    let mut world = World::new(vec![
        Answer::Calls(vec![held("act", "a")]),
        Answer::Text("done"),
    ]);
    world.settings.execution.shutdown_grace = Duration::from_secs(20);
    let server = world.start();
    let id = server.submit();
    server.until("the call runs", async |_| {
        (world.ran().len() == 1).then_some(())
    });
    let open = server.open.clone();
    let began = std::time::Instant::now();
    server.runtime.spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        open.cancel();
    });
    server.stop();
    assert!(began.elapsed() < Duration::from_secs(10), "it did not wait");
    assert_eq!(world.requests(), 1);

    let server = world.start();
    assert_eq!(server.end(&id).status, RunStatus::Completed);
    assert_eq!(world.ran(), ["a"]);
    assert_eq!(world.last_results(), ["ran a"]);
}

// spec: durable-execution.R-022
// spec: durable-execution.R-027
#[test]
fn queued_runs_start_after_the_restart() {
    let mut world = World::new(vec![
        Answer::Calls(vec![held("look", "a")]),
        Answer::Text("done"),
    ]);
    world.settings.execution.max_concurrent_runs = 1;
    let server = world.start();
    let ids = [server.submit(), server.submit(), server.submit()];
    server.until("the first one runs", async |_| {
        (world.ran().len() == 1).then_some(())
    });
    server.stop();

    // What v0.1.32 finds, which knows only these.
    let runtime = runtime();
    runtime.block_on(async {
        let store = ExecutionStore::open(&world.root.join("db.sqlite3")).await;
        let store = store.expect("store");
        for id in &ids {
            let row = store.get_execution(id).await.expect("row").expect("row");
            assert!(row.status.is_active() && row.finished_ms.is_none());
        }
    });
    drop(runtime);

    let server = world.start();
    server.open.cancel();
    for (n, id) in ids.iter().enumerate() {
        assert_eq!(server.end(id).status, RunStatus::Completed);
        let resumed = count(&server.events(id), is_resumed);
        assert_eq!(resumed, usize::from(n == 0), "the others start as new");
    }
}

// spec: durable-execution.R-010
#[test]
fn an_uncertain_call_made_again_raises_a_card_whatever_allows_it() {
    let again = held("act", "push");
    let mut world = World::new(vec![
        Answer::Calls(vec![again.clone()]),
        Answer::Calls(vec![again.clone()]),
        Answer::Calls(vec![again.clone()]),
        Answer::Text("done"),
    ]);
    world.auto = Mode::Auto;
    let server = world.start();
    let id = server.submit();
    server.until("the call runs", async |_| {
        (world.ran().len() == 1).then_some(())
    });
    // "Always allow" for exactly this call.
    server.runtime.block_on(async {
        let session = server.state.executions.get_execution(&id).await;
        let session = session.expect("row").expect("row").session_id;
        let key = format!("{session}|act|{}", again.1);
        let granted = server
            .state
            .executions
            .insert_permission_grant(&session, &key);
        granted.await.expect("grant");
    });
    server.kill();

    let server = world.start();
    server.open.cancel();
    let card = server.card(&id);
    let note = server
        .runtime
        .block_on(server.state.broker.card_note(&card));
    let note = note.expect("the card says why");
    assert!(note.reason.contains("restarted") && note.once_only);
    // The card is there before its event, so that no answer comes too early.
    server.until("the event is saved", async |state| {
        let events = state.executions.load_events(&id, 0).await.expect("events");
        let last = &events.last()?.event;
        last.contains("permission.requested").then_some(())
    });
    let reasons: Vec<_> = server
        .events(&id)
        .into_iter()
        .filter_map(|event| match event {
            ExecutionEvent::PermissionRequested { reason, .. } => Some(reason),
            _ => None,
        })
        .collect();
    assert_eq!(reasons, [Some(note.reason)], "an API client can say it too");
    assert_eq!(world.ran().len(), 1);

    server.decide(&id, &card, Decision::AllowSession);
    assert_eq!(server.end(&id).status, RunStatus::Completed);
    assert_eq!(world.ran().len(), 3, "a person allowed it, so it is known");
}

// spec: durable-execution.R-021
#[test]
fn a_run_that_waits_for_a_card_stops_at_once_and_keeps_the_card() {
    let mut world = World::new(vec![
        Answer::Calls(vec![held("act", "push")]),
        Answer::Calls(vec![held("act", "push")]),
        Answer::Text("done"),
    ]);
    let server = world.start();
    let id = server.submit();
    server.until("the call runs", async |_| {
        (world.ran().len() == 1).then_some(())
    });
    server.kill();
    world.settings.execution.shutdown_grace = Duration::from_secs(20);
    let server = world.start();
    let old = server.card(&id);
    let began = std::time::Instant::now();
    server.stop();
    assert!(began.elapsed() < Duration::from_secs(10));

    let server = world.start();
    server.open.cancel();
    let new = server.card(&id);
    assert_eq!(old, new);
    server.decide(&id, &new, Decision::Deny);
    assert_eq!(server.end(&id).status, RunStatus::Completed);
    assert_eq!(world.ran(), ["push"]);
}

/// Someone who watches a run must notice that the server stops, or the stop
/// waits for them. The stream then ends without the `closed` that follows
/// the end of a run.
#[test]
fn a_watched_run_does_not_hold_up_a_planned_stop() {
    let world = World::new(vec![Answer::Calls(vec![held("look", "a")])]);
    let server = world.start();
    let id = server.submit();
    server.until("the call runs", async |_| {
        (world.ran().len() == 1).then_some(())
    });
    let state = server.state.clone();
    let row = server.row(&id);
    let watched = server.runtime.spawn(async move {
        use axum::response::IntoResponse;
        let stream = agentos_server::sse::SseSource {
            store: state.executions.clone(),
            entry: state.supervisor.registry.get(&row.id).await,
            record: row,
            after_seq: 0,
            new_api: true,
        };
        let response = stream.into_sse(Duration::from_secs(60)).into_response();
        axum::body::to_bytes(response.into_body(), usize::MAX).await
    });
    server.runtime.block_on(async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        server.state.shutdown().await;
        let body = tokio::time::timeout(Duration::from_secs(5), watched).await;
        let body = body.expect("the stream ends").expect("task").expect("body");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("execution.started"), "{text}");
        assert!(!text.contains("event: closed"), "{text}");
    });
}

/// The run that is killed at every commit: reads, writes, calls side by
/// side, and a write that is made again after it was cut off.
fn kill_script() -> Vec<Answer> {
    vec![
        Answer::Calls(vec![call("look", "r1"), call("act", "w1")]),
        Answer::Calls(vec![
            call("act", "w2"),
            call("act", "w3"),
            call("look", "r2"),
        ]),
        Answer::Calls(vec![call("act", "w4")]),
        Answer::Calls(vec![call("act", "w1")]),
        Answer::Text("done"),
    ]
}

/// Opens the database so that commit number `last` kills this process. Only
/// commits made while `counting` says so have a number.
async fn killed_at(dir: &Path, last: usize, counting: fn() -> bool) -> SqliteSessionStore {
    static COMMITS: AtomicUsize = AtomicUsize::new(0);
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.join("db.sqlite3"))
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5));
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(4)
        .after_connect(move |connection, _| {
            Box::pin(async move {
                let mut handle = connection.lock_handle().await?;
                handle.set_commit_hook(move || {
                    if counting() && COMMITS.fetch_add(1, Ordering::SeqCst) + 1 == last {
                        // The commit in progress is lost, all others hold.
                        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
                    }
                    true
                });
                Ok(())
            })
        })
        .connect_with(options)
        .await
        .expect("pool");
    SqliteSessionStore::from_pool(pool).await.expect("sessions")
}

const CHILD_DIR: &str = "DURABLE_KILLS_DIR";
const CHILD_COMMIT: &str = "DURABLE_KILLS_COMMIT";

/// The server that gets killed; does nothing when it is run as a test.
#[test]
fn killed_child() {
    let Ok(dir) = std::env::var(CHILD_DIR) else {
        return;
    };
    let last: usize = std::env::var(CHILD_COMMIT)
        .expect("commit")
        .parse()
        .expect("commit");
    static COUNTING: AtomicBool = AtomicBool::new(false);
    let dir = PathBuf::from(dir);
    let world = World::at(&dir, kill_script());
    let run = dir.join("run");
    // The first start counts from the moment the run is accepted: before it
    // nobody was promised anything.
    COUNTING.store(run.exists(), Ordering::SeqCst);

    runtime().block_on(async {
        let sessions = killed_at(&dir, last, || COUNTING.load(Ordering::SeqCst)).await;
        let state = world.server(sessions, &CancellationToken::new()).await;
        let id = match std::fs::read_to_string(&run) {
            Ok(id) => id,
            Err(_) => {
                let id = submit(&state, "local").await;
                std::fs::write(&run, &id).expect("run");
                COUNTING.store(true, Ordering::SeqCst);
                id
            }
        };
        loop {
            // The person says no to every repeat.
            for card in state.broker.pending_permission_ids(&id).await {
                let _ = state.broker.decide(&id, &card, Decision::Deny).await;
            }
            let row = state.executions.get_execution(&id).await.expect("row");
            if let Some(row) = row.filter(|row| row.status.is_terminal()) {
                std::fs::write(dir.join("end"), format!("{:?}", row.status)).expect("end");
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
}

/// Runs the child on `dir`; `false` when it was killed.
fn run_child(dir: &Path, commit: usize) -> bool {
    let output = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", "killed_child", "--nocapture"])
        .env(CHILD_DIR, dir)
        .env(CHILD_COMMIT, commit.to_string())
        .output()
        .expect("child");
    use std::os::unix::process::ExitStatusExt;
    let killed = output.status.signal() == Some(libc::SIGKILL);
    assert!(
        killed || output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    !killed
}

/// Runs `case` for commit 1, 2, 3 and so on, one per core at a time, until a
/// run ends before its commit. `case` returns its number of kills, or `None`
/// for that end. Returns all kills and the number of cases.
fn at_every_commit(case: impl Fn(usize) -> Option<usize> + Sync) -> (usize, usize) {
    let next = AtomicUsize::new(1);
    let over = AtomicBool::new(false);
    let (kills, cases) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 0..cores {
            scope.spawn(|| {
                while !over.load(Ordering::SeqCst) {
                    match case(next.fetch_add(1, Ordering::SeqCst)) {
                        None => over.store(true, Ordering::SeqCst),
                        Some(more) => {
                            kills.fetch_add(more, Ordering::SeqCst);
                            cases.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            });
        }
    });
    (kills.into_inner(), cases.into_inner())
}

/// SC-001 of specs/durable-execution.md: killed at every commit, and killed
/// again at an early commit of the run that goes on.
#[test]
fn killed_at_every_save_point_no_write_happens_twice() {
    let mut all_kills = 0;
    let mut ended = 0;
    for second in [usize::MAX, 3, 6, 9] {
        let (kills, cases) = at_every_commit(|commit| {
            let dir = tempfile::tempdir().expect("tempdir");
            if run_child(dir.path(), commit) {
                return None;
            }
            let mut kills = 1;
            if !run_child(dir.path(), second) {
                kills += 1;
                assert!(run_child(dir.path(), usize::MAX));
            }

            let case = format!("commit {commit}, then {second}");
            let end = std::fs::read_to_string(dir.path().join("end")).expect("end");
            assert_eq!(end, "Completed", "{case}");
            let ran = ran(&dir.path().join("ran.log"));
            for write in ["w2", "w3", "w4"] {
                let times = ran.iter().filter(|n| *n == write).count();
                assert!(times <= 1, "{case}: {write} ran {times} times");
            }
            // The script makes this one twice; a card stands before the
            // second when nobody knows what the first did.
            let times = ran.iter().filter(|n| *n == "w1").count();
            assert!(times <= 2, "{case}: w1 ran {times} times");
            Some(kills)
        });
        all_kills += kills;
        ended += cases;
    }
    println!("{all_kills} kills, {ended} runs ended, 0 writes made twice");
    assert!(all_kills >= 100, "only {all_kills} kills");
}
