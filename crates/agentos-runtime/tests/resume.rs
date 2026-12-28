//! A run that a restart cut off goes on from what it saved (ADR 0055).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use agentos_core::message::{ContentBlock, Message, Role};
use agentos_core::model::{ModelRequest, StopReason, Usage};
use agentos_core::permission::{
    ApprovalHandler, ApprovalOutcome, Decision, PermissionPolicy, PermissionRequest,
};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_core::run_journal::{Resumption, RunJournal, RunProgress, SavedResult};
use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use agentos_provider::{MockProvider, MockTurn};
use agentos_runtime::{AgentError, ExecutionConfig, Executor, RunResult, RunToolPolicy};
use agentos_session::SessionStore;
use agentos_tools::ToolRegistry;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// Answers from a script and keeps what it was sent.
struct Recording {
    script: MockProvider,
    requests: Mutex<Vec<ModelRequest>>,
}

#[async_trait::async_trait]
impl Provider for Recording {
    fn name(&self) -> &str {
        "recording"
    }
    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.requests
            .lock()
            .expect("requests")
            .push(request.clone());
        self.script.complete_stream(request).await
    }
}

/// Counts its runs by the `n` of their input. `pause` asks the run to pause
/// while the call works, `hang` never ends.
struct Act {
    name: &'static str,
    repeatable: bool,
    ran: Arc<Mutex<Vec<String>>>,
    pause: CancellationToken,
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
    async fn execute(&self, input: &Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let n = input["n"].as_str().unwrap_or("?");
        self.ran.lock().expect("ran").push(n.to_owned());
        if input.get("pause").is_some() {
            self.pause.cancel();
        }
        if input.get("hang").is_some() {
            std::future::pending::<()>().await;
        }
        Ok(ToolOutput::text(format!("ran {n}")))
    }
}

struct Policy(Decision);

#[async_trait::async_trait]
impl PermissionPolicy for Policy {
    async fn evaluate(&self, _request: &PermissionRequest) -> Decision {
        self.0
    }
}

/// Answers every card with `answer`, or never when there is none.
struct Person {
    answer: Option<bool>,
    asked: Mutex<Vec<PermissionRequest>>,
}

#[async_trait::async_trait]
impl ApprovalHandler for Person {
    async fn request_approval(&self, request: &PermissionRequest) -> bool {
        self.request_approval_outcome(request).await == ApprovalOutcome::Approved
    }
    async fn request_approval_outcome(&self, request: &PermissionRequest) -> ApprovalOutcome {
        self.asked.lock().expect("asked").push(request.clone());
        match self.answer {
            Some(true) => ApprovalOutcome::Approved,
            Some(false) => ApprovalOutcome::Denied,
            None => std::future::pending().await,
        }
    }
}

/// Keeps what a run saved, in the form a restart would find it.
#[derive(Debug, Default)]
struct Saved {
    began: Mutex<Option<usize>>,
    progress: Mutex<RunProgress>,
    calls: Mutex<HashMap<String, Option<SavedResult>>>,
}

#[async_trait::async_trait]
impl RunJournal for Saved {
    async fn began(&self, position: usize) -> Result<(), String> {
        *self.began.lock().expect("began") = Some(position);
        Ok(())
    }
    async fn answered(&self, progress: &RunProgress) -> Result<(), String> {
        *self.progress.lock().expect("progress") = *progress;
        Ok(())
    }
    async fn started(&self, call: &String, _tool: &str) -> Result<(), String> {
        self.calls.lock().expect("calls").insert(call.clone(), None);
        Ok(())
    }
    async fn finished(&self, call: &String, content: &str, is_error: bool) -> Result<(), String> {
        let result = SavedResult {
            content: content.to_owned(),
            is_error,
        };
        self.calls
            .lock()
            .expect("calls")
            .insert(call.clone(), Some(result));
        Ok(())
    }
}

impl Saved {
    fn resumption(&self) -> Resumption {
        Resumption {
            began: *self.began.lock().expect("began"),
            progress: *self.progress.lock().expect("progress"),
            calls: self.calls.lock().expect("calls").clone(),
            started_at: SystemTime::now(),
        }
    }
}

struct World {
    store: Arc<dyn SessionStore>,
    session: agentos_core::ids::SessionId,
    provider: Arc<Recording>,
    person: Arc<Person>,
    ran: Arc<Mutex<Vec<String>>>,
    pause: CancellationToken,
    saved: Arc<Saved>,
    executor: Executor,
    _dir: tempfile::TempDir,
}

struct Setup {
    turns: Vec<MockTurn>,
    decision: Decision,
    answer: Option<bool>,
    config: ExecutionConfig,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            turns: vec![MockTurn::Text("done".into())],
            decision: Decision::Allow,
            answer: Some(true),
            config: ExecutionConfig::default(),
        }
    }
}

impl World {
    async fn new(setup: Setup) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let ran = Arc::<Mutex<Vec<String>>>::default();
        let pause = CancellationToken::new();
        let mut registry = ToolRegistry::new();
        for (name, repeatable) in [("act", false), ("look", true)] {
            registry
                .register(Arc::new(Act {
                    name,
                    repeatable,
                    ran: ran.clone(),
                    pause: pause.clone(),
                }))
                .expect("register");
        }
        registry
            .register(Arc::new(agentos_tools::task_list::TaskListTool::new()))
            .expect("register");
        let store: Arc<dyn SessionStore> = Arc::new(agentos_session::memory::MemoryStore::new());
        let session = store.create_session("resume").await.expect("session");
        let provider = Arc::new(Recording {
            script: MockProvider::new(setup.turns),
            requests: Mutex::default(),
        });
        let person = Arc::new(Person {
            answer: setup.answer,
            asked: Mutex::default(),
        });
        let executor = Executor::new(
            provider.clone(),
            Arc::new(registry),
            Arc::new(Policy(setup.decision)),
            person.clone(),
            std::fs::canonicalize(dir.path()).expect("canonicalize"),
            None,
            "mock/test-model".into(),
            setup.config,
            Some(store.clone()),
            None,
        );
        Self {
            store,
            session,
            provider,
            person,
            ran,
            pause,
            saved: Arc::default(),
            executor,
            _dir: dir,
        }
    }

    async fn stored(&self, message: Message) {
        self.store
            .append_message(self.session, &message)
            .await
            .expect("append");
    }

    fn policy(&self) -> RunToolPolicy {
        RunToolPolicy::default().with_journal(self.saved.clone())
    }

    async fn resume(&self, saved: Resumption) -> Result<RunResult, AgentError> {
        self.resume_with(saved, self.policy()).await
    }

    async fn resume_with(
        &self,
        saved: Resumption,
        policy: RunToolPolicy,
    ) -> Result<RunResult, AgentError> {
        self.executor
            .resume_in_session(
                self.session,
                "go",
                Vec::new(),
                saved,
                CancellationToken::new(),
                None,
                None,
                policy,
            )
            .await
    }

    async fn run(
        &self,
        cancel: CancellationToken,
        policy: RunToolPolicy,
    ) -> Result<RunResult, AgentError> {
        self.executor
            .run_in_session_with_images_and_policy(
                self.session,
                "go",
                Vec::new(),
                cancel,
                None,
                None,
                policy,
            )
            .await
    }

    async fn messages(&self) -> Vec<Message> {
        self.store
            .load_messages(self.session)
            .await
            .expect("messages")
    }

    fn ran(&self) -> Vec<String> {
        self.ran.lock().expect("ran").clone()
    }

    fn asked(&self) -> Vec<PermissionRequest> {
        self.person.asked.lock().expect("asked").clone()
    }

    /// The messages of the model request number `index`, as text.
    fn sent(&self, index: usize) -> String {
        let requests = self.provider.requests.lock().expect("requests");
        serde_json::to_string(&requests[index].messages).expect("json")
    }

    fn requests(&self) -> usize {
        self.provider.requests.lock().expect("requests").len()
    }
}

fn call(id: &str, tool: &str, input: Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: tool.into(),
        input,
    }
}

fn result(id: &str, content: &str) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id.into(),
        content: content.into(),
        is_error: false,
    }
}

fn saved_result(content: &str) -> Option<SavedResult> {
    Some(SavedResult {
        content: content.into(),
        is_error: false,
    })
}

/// A run cut off after `turns` answers, with these calls started.
fn cut_off<const N: usize>(turns: u32, calls: [(&str, Option<SavedResult>); N]) -> Resumption {
    Resumption {
        began: Some(0),
        progress: RunProgress {
            turns,
            usage: Usage {
                input_tokens: 100,
                output_tokens: 10,
                ..Usage::default()
            },
            stop_reason: Some(StopReason::ToolUse),
        },
        calls: calls.map(|(id, result)| (id.to_owned(), result)).into(),
        started_at: SystemTime::now(),
    }
}

/// The result of call `id` as stored in the conversation.
fn result_of(messages: &[Message], id: &str) -> (String, bool) {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } if tool_use_id == id => Some((content.clone(), *is_error)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result for {id}"))
}

// spec: durable-execution.R-007
// spec: durable-execution.R-008
// spec: durable-execution.R-009
// spec: durable-execution.R-011
#[tokio::test]
async fn each_call_of_a_cut_off_answer_goes_on_as_far_as_it_had_come() {
    let world = World::new(Setup::default()).await;
    world.stored(Message::user_text("go")).await;
    world
        .stored(Message::assistant(vec![
            call("a", "act", json!({"n": "ended"})),
            call("b", "look", json!({"n": "repeatable"})),
            call("c", "act", json!({"n": "unknown"})),
            call("d", "act", json!({"n": "not started"})),
        ]))
        .await;

    let outcome = world
        .resume(cut_off(
            1,
            [("a", saved_result("as saved")), ("b", None), ("c", None)],
        ))
        .await
        .expect("goes on");

    assert_eq!(outcome.text(), "done");
    let mut ran = world.ran();
    ran.sort();
    assert_eq!(ran, ["not started", "repeatable"]);
    let messages = world.messages().await;
    assert_eq!(messages.len(), 4, "prompt, calls, results, answer");
    assert_eq!(result_of(&messages, "a"), ("as saved".into(), false));
    assert_eq!(result_of(&messages, "b"), ("ran repeatable".into(), false));
    let (told, is_error) = result_of(&messages, "c");
    assert!(is_error);
    assert!(told.contains("may have partly run"), "{told}");
    assert!(told.contains("Check"), "{told}");
    assert_eq!(result_of(&messages, "d"), ("ran not started".into(), false));
}

// spec: durable-execution.R-011
#[tokio::test]
async fn a_call_that_had_not_started_is_checked_for_permission() {
    let world = World::new(Setup {
        decision: Decision::Deny,
        ..Setup::default()
    })
    .await;
    world.stored(Message::user_text("go")).await;
    world
        .stored(Message::assistant(vec![call(
            "a",
            "act",
            json!({"n": "x"}),
        )]))
        .await;
    world.resume(cut_off(1, [])).await.expect("goes on");
    assert!(world.ran().is_empty());
    let (told, _) = result_of(&world.messages().await, "a");
    assert!(told.contains("denied by permission policy"), "{told}");
}

/// Cut off after the results were stored: the next thing is a model request.
#[tokio::test]
async fn a_run_cut_off_between_steps_asks_the_model_again() {
    let world = World::new(Setup::default()).await;
    world.stored(Message::user_text("an older turn")).await;
    world
        .stored(Message::assistant(vec![ContentBlock::Text {
            text: "older answer".into(),
        }]))
        .await;
    world.stored(Message::user_text("go")).await;
    world
        .stored(Message::assistant(vec![call(
            "a",
            "act",
            json!({"n": "x"}),
        )]))
        .await;
    world
        .stored(Message::tool_results(vec![result("a", "ran x")]))
        .await;
    let mut saved = cut_off(1, [("a", saved_result("ran x"))]);
    saved.began = Some(2);
    let outcome = world.resume(saved).await.expect("goes on");
    assert_eq!(outcome.text(), "done");
    assert_eq!(outcome.turns, 2);
    assert_eq!(outcome.tool_calls, 1);
    assert!(world.ran().is_empty());
    assert_eq!(
        world.messages().await.len(),
        6,
        "the prompt is not repeated"
    );
}

/// Cut off between storing the final answer and ending the run.
#[tokio::test]
async fn a_run_that_had_already_answered_only_ends() {
    let world = World::new(Setup::default()).await;
    world.stored(Message::user_text("go")).await;
    world
        .stored(Message::assistant(vec![ContentBlock::Text {
            text: "the answer".into(),
        }]))
        .await;
    let mut saved = cut_off(1, []);
    saved.progress.stop_reason = Some(StopReason::EndTurn);
    let outcome = world.resume(saved).await.expect("ends");
    assert_eq!(outcome.text(), "the answer");
    assert_eq!(outcome.turns, 1);
    assert_eq!(outcome.usage.input_tokens, 100);
    assert_eq!(world.requests(), 0);
    assert_eq!(world.messages().await.len(), 2);
}

/// The last call of an answer cut by the output limit has incomplete
/// arguments, also after a restart.
#[tokio::test]
async fn a_call_with_cut_off_arguments_still_does_not_run() {
    let world = World::new(Setup::default()).await;
    world.stored(Message::user_text("go")).await;
    world
        .stored(Message::assistant(vec![call(
            "a",
            "act",
            json!({"n": "ha"}),
        )]))
        .await;
    let mut saved = cut_off(1, []);
    saved.progress.stop_reason = Some(StopReason::MaxTokens);
    world.resume(saved).await.expect("goes on");
    assert!(world.ran().is_empty());
    let (told, _) = result_of(&world.messages().await, "a");
    assert!(told.contains("output token limit"), "{told}");
}

#[tokio::test]
async fn a_run_cut_off_before_it_began_starts_normally() {
    for began in [None, Some(0)] {
        let world = World::new(Setup::default()).await;
        let saved = Resumption {
            began,
            progress: RunProgress::default(),
            calls: HashMap::new(),
            started_at: SystemTime::now(),
        };
        let outcome = world.resume(saved).await.expect("runs");
        assert_eq!(outcome.text(), "done");
        assert_eq!(world.messages().await.len(), 2);
    }
}

/// Starting from the beginning would repeat what the run already did.
#[tokio::test]
async fn a_run_whose_conversation_is_gone_fails_instead_of_starting_over() {
    let world = World::new(Setup::default()).await;
    let error = world
        .resume(cut_off(1, [("a", None)]))
        .await
        .expect_err("cannot go on");
    assert!(error.to_string().contains("cannot go on"), "{error}");
    assert_eq!(world.requests(), 0);
    assert!(world.messages().await.is_empty());
}

// spec: durable-execution.R-012
#[tokio::test]
async fn turns_and_tokens_used_before_the_restart_still_count() {
    let stored = |world: World| async move {
        world.stored(Message::user_text("go")).await;
        world
            .stored(Message::assistant(vec![call(
                "a",
                "act",
                json!({"n": "x"}),
            )]))
            .await;
        world
            .stored(Message::tool_results(vec![result("a", "ran x")]))
            .await;
        world
    };
    let saved = || cut_off(3, [("a", saved_result("ran x"))]);

    let config = ExecutionConfig {
        max_turns: 3,
        ..ExecutionConfig::default()
    };
    let world = World::new(Setup {
        config,
        ..Setup::default()
    })
    .await;
    let world = stored(world).await;
    let error = world.resume(saved()).await.expect_err("turn limit");
    assert!(matches!(error, AgentError::MaxTurns(3)), "{error:?}");

    let world = stored(World::new(Setup::default()).await).await;
    let policy = world.policy().with_token_budget(110);
    let error = world
        .resume_with(saved(), policy)
        .await
        .expect_err("token limit");
    assert!(
        matches!(
            error,
            AgentError::TokenBudget {
                used: 110,
                limit: 110
            }
        ),
        "{error:?}"
    );
    assert_eq!(world.requests(), 0);
}

// spec: durable-execution.R-013
#[tokio::test]
async fn the_model_is_told_about_the_restart_and_the_history_is_not() {
    let world = World::new(Setup::default()).await;
    world.stored(Message::user_text("go")).await;
    world
        .stored(Message::assistant(vec![call(
            "a",
            "act",
            json!({"n": "x"}),
        )]))
        .await;
    world.resume(cut_off(1, [])).await.expect("goes on");
    let sent = world.sent(0);
    assert!(sent.contains("restarted"), "{sent}");
    assert!(sent.contains("background commands"), "{sent}");
    let stored = serde_json::to_string(&world.messages().await).expect("json");
    assert!(!stored.contains("restarted"), "{stored}");
}

// spec: durable-execution.R-013
#[tokio::test]
async fn the_task_list_is_kept() {
    let tool = agentos_tools::task_list::TaskListTool::new();
    let of_run = tool.for_run(agentos_core::ids::RunId::new()).remove(0);
    assert_eq!(of_run.after_compaction(), None);
    of_run.resumed(&json!({"tasks": [{"title": "write tests", "status": "in_progress"}]}));
    let kept = of_run.after_compaction().expect("a list");
    assert!(kept.contains("[>] write tests"), "{kept}");
}

fn same_call_again(decision: Decision, answer: bool) -> Setup {
    Setup {
        turns: vec![
            MockTurn::ToolUses(vec![("act".into(), json!({"n": "push"}))]),
            MockTurn::ToolUses(vec![("act".into(), json!({"n": "push"}))]),
            MockTurn::ToolUses(vec![("act".into(), json!({"n": "other"}))]),
            MockTurn::Text("done".into()),
        ],
        decision,
        answer: Some(answer),
        ..Setup::default()
    }
}

async fn cut_off_in_a_push(setup: Setup) -> World {
    let world = World::new(setup).await;
    world.stored(Message::user_text("go")).await;
    world
        .stored(Message::assistant(vec![call(
            "interrupted",
            "act",
            json!({"n": "push"}),
        )]))
        .await;
    world
        .resume(cut_off(1, [("interrupted", None)]))
        .await
        .expect("goes on");
    world
}

// spec: durable-execution.R-010
#[tokio::test]
async fn an_interrupted_call_made_again_needs_a_person_once() {
    // The rule allows the tool, so without the interruption nobody is asked.
    let world = cut_off_in_a_push(same_call_again(Decision::Allow, true)).await;
    let asked = world.asked();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].after_interruption);
    assert_eq!(world.ran(), ["push", "push", "other"]);

    // Refused: it stays uncertain, so the second try asks as well.
    let world = cut_off_in_a_push(same_call_again(Decision::Allow, false)).await;
    assert_eq!(world.asked().len(), 2);
    assert_eq!(world.ran(), ["other"]);

    // A rule that denies still denies, without a card.
    let world = cut_off_in_a_push(same_call_again(Decision::Deny, true)).await;
    assert!(world.asked().is_empty());
    assert!(world.ran().is_empty());
}

// spec: durable-execution.R-010
#[tokio::test]
async fn an_interrupted_call_is_remembered_across_a_second_restart() {
    let world = World::new(same_call_again(Decision::Allow, true)).await;
    world.stored(Message::user_text("go")).await;
    world
        .stored(Message::assistant(vec![call(
            "interrupted",
            "act",
            json!({"n": "push"}),
        )]))
        .await;
    // The first resumed run had told the model, then the next restart came.
    world
        .stored(Message::tool_results(vec![result("interrupted", "?")]))
        .await;
    world
        .resume(cut_off(1, [("interrupted", None)]))
        .await
        .expect("goes on");
    assert_eq!(world.asked().len(), 1);
}

// spec: durable-execution.R-021
#[tokio::test]
async fn a_paused_run_ends_its_step_and_starts_no_new_one() {
    let world = World::new(Setup {
        turns: vec![
            MockTurn::ToolUses(vec![
                ("act".into(), json!({"n": "first", "pause": true})),
                ("act".into(), json!({"n": "second"})),
            ]),
            MockTurn::Text("done".into()),
        ],
        config: ExecutionConfig {
            tool_concurrency: 1,
            ..ExecutionConfig::default()
        },
        ..Setup::default()
    })
    .await;
    let policy = || world.policy().with_pause(world.pause.clone());
    let error = world
        .run(CancellationToken::new(), policy())
        .await
        .expect_err("paused");
    assert!(matches!(error, AgentError::Paused), "{error:?}");
    assert_eq!(world.ran(), ["first"]);
    assert_eq!(world.requests(), 1);
    assert_eq!(world.messages().await.len(), 2, "prompt and calls");

    // It goes on where it stopped, and nothing runs twice.
    let outcome = world
        .resume(world.saved.resumption())
        .await
        .expect("goes on");
    assert_eq!(outcome.text(), "done");
    assert_eq!(world.ran(), ["first", "second"]);
}

// spec: durable-execution.R-021
#[tokio::test]
async fn a_call_cut_off_by_a_planned_stop_counts_as_unknown() {
    let world = World::new(Setup {
        turns: vec![
            MockTurn::ToolUses(vec![(
                "act".into(),
                json!({"n": "slow", "pause": true, "hang": true}),
            )]),
            MockTurn::Text("done".into()),
        ],
        ..Setup::default()
    })
    .await;
    let cancel = CancellationToken::new();
    let grace_is_over = {
        let (pause, cancel) = (world.pause.clone(), cancel.clone());
        async move {
            pause.cancelled().await;
            cancel.cancel();
        }
    };
    let policy = world.policy().with_pause(world.pause.clone());
    let (outcome, ()) = tokio::join!(world.run(cancel, policy), grace_is_over);
    assert!(matches!(outcome, Err(AgentError::Paused)), "{outcome:?}");
    assert_eq!(world.messages().await.len(), 2, "no result is stored");

    world
        .resume(world.saved.resumption())
        .await
        .expect("goes on");
    assert_eq!(world.ran(), ["slow"], "it does not run again");
    // The provider numbers its calls, so the id is read from the history.
    let messages = world.messages().await;
    let ContentBlock::ToolUse { id, .. } = &messages[1].content[0] else {
        panic!("a call");
    };
    assert!(result_of(&messages, id).0.contains("may have partly run"));
}

// spec: durable-execution.R-021
#[tokio::test]
async fn a_run_waiting_for_a_card_pauses_at_once() {
    let world = World::new(Setup {
        turns: vec![MockTurn::ToolUses(vec![(
            "act".into(),
            json!({"n": "ask"}),
        )])],
        decision: Decision::Ask,
        answer: None,
        ..Setup::default()
    })
    .await;
    let policy = world.policy().with_pause(world.pause.clone());
    let stop = async {
        while world.asked().is_empty() {
            tokio::task::yield_now().await;
        }
        world.pause.cancel();
    };
    let run = tokio::time::timeout(
        Duration::from_secs(5),
        world.run(CancellationToken::new(), policy),
    );
    let (outcome, ()) = tokio::join!(run, stop);
    let outcome = outcome.expect("does not wait for the card");
    assert!(matches!(outcome, Err(AgentError::Paused)), "{outcome:?}");
    let messages = world.messages().await;
    assert_eq!(messages.last().expect("message").role, Role::Assistant);
}

/// What the run saves is what it needs: a fresh run, cut off by nothing.
#[tokio::test]
async fn a_run_saves_where_it_began_and_what_it_used() {
    let world = World::new(Setup {
        turns: vec![
            MockTurn::ToolUses(vec![("act".into(), json!({"n": "x"}))]),
            MockTurn::Text("done".into()),
        ],
        ..Setup::default()
    })
    .await;
    world.stored(Message::user_text("older")).await;
    world
        .stored(Message::assistant(vec![ContentBlock::Text {
            text: "older".into(),
        }]))
        .await;
    let outcome = world
        .run(CancellationToken::new(), world.policy())
        .await
        .expect("runs");
    let saved = world.saved.resumption();
    assert_eq!(saved.began, Some(2));
    assert_eq!(saved.progress.turns, 2);
    assert_eq!(saved.progress.usage, outcome.usage);
    assert_eq!(saved.calls.len(), 1);
}
