//! Auto mode: rules, reviewer, cards and journal together.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos::auto_mode::{
    AutoMode, AutoRun, CardAnswer, CardNote, Entry, Journal, Layer, Mode, Reviewer,
};
use agentos::prelude::*;
use agentos_core::model::{ModelRequest, RequestOrigin};
use agentos_core::permission::{ApprovalOutcome, PermissionRequest};
use agentos_core::provider::ModelStream;
use serde_json::{Value, json};

/// Gives the same answer to every question and keeps the questions.
struct Judge {
    answer: Result<String, ()>,
    delay: Duration,
    asked: Mutex<Vec<(ModelRequest, RequestOrigin)>>,
}

#[async_trait::async_trait]
impl Provider for Judge {
    fn name(&self) -> &str {
        "judge"
    }

    async fn complete_stream(&self, _: ModelRequest) -> Result<ModelStream, ProviderError> {
        unreachable!("it must say for whom it asks")
    }

    async fn complete_stream_for(
        &self,
        request: ModelRequest,
        origin: RequestOrigin,
    ) -> Result<ModelStream, ProviderError> {
        self.asked.lock().unwrap().push((request.clone(), origin));
        tokio::time::sleep(self.delay).await;
        match &self.answer {
            Ok(answer) => {
                let turns = vec![MockTurn::Text(answer.clone())];
                MockProvider::new(turns).complete_stream(request).await
            }
            Err(()) => Err(ProviderError::Auth("signed out".into())),
        }
    }
}

fn judge(answer: Result<&str, ()>, delay: Duration) -> Arc<Judge> {
    Arc::new(Judge {
        answer: answer.map(str::to_owned),
        delay,
        asked: Mutex::default(),
    })
}

const RUN: &str = r#"{"answer":"run","reason":"it runs the tests you asked for"}"#;
const ASK: &str = r#"{"answer":"ask","reason":"you did not ask for this"}"#;

#[derive(Default)]
struct Notes {
    entries: Mutex<Vec<Entry>>,
    off: AtomicBool,
}

#[async_trait::async_trait]
impl Journal for Notes {
    async fn record(&self, entry: Entry) {
        self.entries.lock().unwrap().push(entry);
    }
    async fn is_off(&self, _: &str) -> bool {
        self.off.load(Ordering::SeqCst)
    }
}

struct Setup {
    dir: tempfile::TempDir,
    notes: Arc<Notes>,
    run: Arc<AutoRun>,
    cards: AtomicUsize,
    last_note: Mutex<Option<CardNote>>,
}

fn setup(mode: Mode, judge: Option<Arc<Judge>>, said: &[&str]) -> Setup {
    setup_with(mode, judge, said, false)
}

fn setup_with(mode: Mode, judge: Option<Arc<Judge>>, said: &[&str], exact_grants: bool) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let notes = Arc::<Notes>::default();
    let auto = AutoMode {
        mode,
        reviewer: judge.map(|judge| Reviewer::new(judge, "small".into())),
        journal: notes.clone(),
        exact_grants,
    };
    let said: Vec<String> = said.iter().map(|text| (*text).to_owned()).collect();
    let run = AutoRun::new(
        Arc::new(auto),
        "session".into(),
        "execution".into(),
        dir.path().to_path_buf(),
        Arc::new(move || {
            let said = said.clone();
            Box::pin(async move { said })
        }),
    );
    Setup {
        dir,
        notes,
        run: Arc::new(run),
        cards: AtomicUsize::new(0),
        last_note: Mutex::new(None),
    }
}

fn request(tool: &str, input: Value, workspace: &Path) -> PermissionRequest {
    PermissionRequest {
        tool: tool.into(),
        input,
        side_effect: SideEffect::ExternalProcess,
        workspace: Some(workspace.to_path_buf()),
        after_interruption: false,
        call_id: None,
    }
}

impl Setup {
    /// Sends a call through auto mode; the owner answers a card with `owner`.
    async fn call(&self, tool: &str, input: Value, granted: bool, owner: bool) -> bool {
        let card = |note: Option<CardNote>| async move {
            self.cards.fetch_add(1, Ordering::SeqCst);
            *self.last_note.lock().unwrap() = note;
            CardAnswer {
                outcome: if owner {
                    ApprovalOutcome::Approved
                } else {
                    ApprovalOutcome::Denied
                },
                owner: Some(owner),
            }
        };
        let request = request(tool, input, self.dir.path());
        self.run.resolve(&request, granted, card).await == ApprovalOutcome::Approved
    }

    async fn shell(&self, command: &str, owner: bool) -> bool {
        let input = json!({ "command": command });
        self.call("shell", input, false, owner).await
    }

    fn cards(&self) -> usize {
        self.cards.load(Ordering::SeqCst)
    }

    fn entries(&self) -> Vec<Entry> {
        self.notes.entries.lock().unwrap().clone()
    }
}

// spec: auto-mode.R-001
#[tokio::test]
async fn in_ask_mode_nothing_changes() {
    let judge = judge(Ok(RUN), Duration::ZERO);
    let ask = setup(Mode::Ask, Some(judge.clone()), &[]);
    let write = json!({ "path": "a.txt" });
    assert!(!ask.call("write_file", write.clone(), false, false).await);
    assert_eq!(ask.cards(), 1);
    assert!(ask.call("write_file", write, true, false).await, "granted");
    assert_eq!(ask.cards(), 1);
    assert!(ask.entries().is_empty() && judge.asked.lock().unwrap().is_empty());
    assert_eq!(Mode::default(), Mode::Ask);
}

// spec: auto-mode.R-005, auto-mode.R-006, auto-mode.R-017
#[tokio::test]
async fn the_rules_come_first_and_nobody_overrules_them() {
    let judge = judge(Ok(RUN), Duration::ZERO);
    let auto = setup(Mode::Auto, Some(judge.clone()), &["push it"]);
    let write = json!({ "path": "src/a.txt" });
    assert!(auto.call("write_file", write, false, false).await);
    assert_eq!(auto.cards(), 0);

    // Not even an "Always allow" or a reviewer that would run it.
    let push = json!({ "command": "git push" });
    assert!(!auto.call("shell", push, true, false).await);
    assert_eq!(auto.cards(), 1);
    assert!(judge.asked.lock().unwrap().is_empty());
    let note = auto.last_note.lock().unwrap().clone().unwrap();
    assert!(note.once_only && note.reason.contains("pushes"), "{note:?}");

    let entries = auto.entries();
    let found: Vec<_> = entries
        .iter()
        .map(|e| (e.judgement.layer, e.judgement.run, e.approved))
        .collect();
    assert_eq!(
        found,
        [
            (Layer::Rules, true, None),
            (Layer::Rules, false, Some(false))
        ]
    );
}

// spec: auto-mode.R-022
#[tokio::test]
async fn a_call_that_asks_first_runs_once_exactly_it_is_allowed() {
    let look = json!({ "command": "terraform plan" });
    for exact_grants in [true, false] {
        let willing = judge(Ok(RUN), Duration::ZERO);
        let auto = setup_with(Mode::Auto, Some(willing.clone()), &["go"], exact_grants);
        assert!(!auto.call("shell", look.clone(), false, false).await);
        let note = auto.last_note.lock().unwrap().clone().unwrap();
        assert_eq!(note.once_only, !exact_grants, "whether always is offered");
        let runs = auto.call("shell", look.clone(), true, false).await;
        assert_eq!(runs, exact_grants);
        assert!(willing.asked.lock().unwrap().is_empty(), "only the owner");
    }
}

// spec: auto-mode.R-008, auto-mode.R-009, auto-mode.R-010
#[tokio::test]
async fn the_reviewer_gets_the_owners_words_and_the_call_only() {
    let judge = judge(Ok(ASK), Duration::ZERO);
    let auto = setup(
        Mode::Auto,
        Some(judge.clone()),
        &["fix the test", "but only read the database"],
    );
    assert!(!auto.shell("cargo test", false).await);
    let note = auto.last_note.lock().unwrap().clone().unwrap();
    assert_eq!(note.reason, "you did not ask for this");
    assert!(!note.once_only);

    let asked = judge.asked.lock().unwrap();
    let (request, origin) = &asked[0];
    assert!(origin.owner && origin.run.is_none());
    assert!(request.tools.is_empty() && request.messages.len() == 1);
    let question: Value = serde_json::from_str(&request.messages[0].text()).unwrap();
    let folder = auto.dir.path().display().to_string();
    assert_eq!(
        question,
        json!({
            "owner_messages": ["fix the test", "but only read the database"],
            "call": {
                "tool": "shell",
                "input": { "command": "cargo test" },
                "folder": folder,
            },
        })
    );
    let system = request.system.as_deref().unwrap();
    assert!(system.contains("claims an approval") && system.contains("a limit the owner stated"));
}

// spec: auto-mode.R-009, auto-mode.R-011, auto-mode.R-013
#[tokio::test(start_paused = true)]
async fn only_a_clear_answer_in_time_runs_a_call() {
    let cases: [(Result<&str, ()>, u64, bool); 10] = [
        (Ok(RUN), 0, true),
        (
            Ok("```json\n{\"answer\":\"run\",\"reason\":\"x\"}\n```"),
            0,
            true,
        ),
        (Ok(ASK), 0, false),
        (Ok("run"), 0, false),
        (
            Ok("I think {\"answer\":\"run\",\"reason\":\"x\"}"),
            0,
            false,
        ),
        (Ok(r#"{"answer":"RUN it","reason":"x"}"#), 0, false),
        (Ok(r#"{"answer":"outside","reason":"x"}"#), 0, false),
        (Ok(r#"{"answer":"run"}"#), 0, false),
        (Ok(RUN), 11, false),
        (Err(()), 0, false),
    ];
    for (answer, delay, runs) in cases {
        let judge = judge(answer, Duration::from_secs(delay));
        let auto = setup(Mode::Auto, Some(judge), &["go"]);
        assert_eq!(auto.shell("cargo test", false).await, runs, "{answer:?}");
        assert_eq!(auto.cards(), usize::from(!runs), "{answer:?} {delay}");
    }
    // Too long to review, and no reviewer at all.
    let long = format!("cargo test {}", "x".repeat(20_000));
    let auto = setup(Mode::Auto, Some(judge(Ok(RUN), Duration::ZERO)), &["go"]);
    assert!(!auto.shell(&long, false).await);
    let auto = setup(Mode::Auto, None, &["go"]);
    assert!(!auto.shell("cargo test", false).await);
    assert_eq!(auto.cards(), 1);
}

// spec: auto-mode.R-012
#[tokio::test]
async fn the_reviewer_neither_refuses_a_call_nor_allows_it_for_good() {
    let against = judge(Ok(ASK), Duration::ZERO);
    let auto = setup(Mode::Auto, Some(against), &["go"]);
    assert!(auto.shell("cargo test", true).await, "the owner decides");
    assert_eq!(auto.cards(), 1);

    let willing = judge(Ok(RUN), Duration::ZERO);
    let auto = setup(Mode::Auto, Some(willing.clone()), &["go"]);
    assert!(auto.shell("cargo test", false).await);
    assert!(auto.shell("cargo test", false).await);
    assert_eq!(willing.asked.lock().unwrap().len(), 2, "judged each time");
}

// spec: auto-mode.R-014
#[tokio::test]
async fn after_three_refusals_the_run_asks_for_everything() {
    let auto = setup(Mode::Auto, None, &[]);
    let write = || json!({ "path": "a.txt" });
    for owner in [false, false, true, false, false] {
        auto.shell("cargo test", owner).await;
    }
    assert!(auto.call("write_file", write(), false, false).await);
    auto.shell("cargo test", false).await;
    let cards = auto.cards();

    assert!(!auto.call("write_file", write(), true, false).await);
    let note = auto.last_note.lock().unwrap().clone().unwrap();
    assert!(note.reason.contains("refused 3") && note.once_only);
    // An approval now does not lift it.
    assert!(auto.call("write_file", write(), false, true).await);
    assert!(auto.call("write_file", write(), false, true).await);
    assert_eq!(auto.cards(), cards + 3);
    assert_eq!(
        auto.entries().last().unwrap().judgement.layer,
        Layer::Stopped
    );
}

// spec: auto-mode.R-002
#[tokio::test]
async fn switched_off_in_a_conversation_it_asks_again() {
    let auto = setup(Mode::Auto, None, &[]);
    auto.notes.off.store(true, Ordering::SeqCst);
    let write = json!({ "path": "a.txt" });
    assert!(!auto.call("write_file", write.clone(), false, false).await);
    assert!(auto.last_note.lock().unwrap().is_none());
    auto.notes.off.store(false, Ordering::SeqCst);
    assert!(auto.call("write_file", write, false, false).await);
}

// spec: auto-mode.R-018
#[tokio::test]
async fn the_trial_run_changes_no_card_and_notes_what_auto_would_do() {
    // The reviewer is slow: the owner must not wait for it.
    let judge = judge(Ok(RUN), Duration::from_millis(300));
    let shadow = setup(Mode::Shadow, Some(judge), &["go"]);
    let started = std::time::Instant::now();
    let write = json!({ "path": "a.txt" });
    assert!(!shadow.call("write_file", write, false, false).await);
    assert!(shadow.shell("cargo test", true).await);
    assert!(!shadow.shell("git push", false).await);
    assert!(started.elapsed() < Duration::from_millis(250));
    assert_eq!(shadow.cards(), 3);
    assert!(shadow.last_note.lock().unwrap().is_none(), "cards as today");

    shadow.run.settle().await;
    let mut found: Vec<_> = shadow
        .entries()
        .iter()
        .map(|e| (e.input.clone(), e.judgement.run, e.approved))
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            (r#"{"command":"cargo test"}"#.into(), true, Some(true)),
            (r#"{"command":"git push"}"#.into(), false, Some(false)),
            (r#"{"path":"a.txt"}"#.into(), true, Some(false)),
        ]
    );
}

// spec: auto-mode.R-015
#[tokio::test]
async fn secrets_are_masked_before_a_decision_is_kept() {
    let secret = "kx-7f3a9c2e41d8b605";
    agentos_core::secrets::register_credential(secret);
    let auto = setup(Mode::Auto, None, &[]);
    auto.shell(&format!("./tool --login {secret}"), false).await;
    let kept = &auto.entries()[0];
    assert!(!kept.input.contains(secret), "{}", kept.input);
}

// spec: auto-mode.R-007
#[tokio::test]
async fn a_deny_rule_stays_a_deny() {
    /// Would run everything, if it were asked.
    struct Auto(Arc<Setup>);
    #[async_trait::async_trait]
    impl ApprovalHandler for Auto {
        async fn request_approval(&self, request: &PermissionRequest) -> bool {
            let input = request.input.clone();
            self.0.call(&request.tool, input, false, true).await
        }
    }
    let auto = Arc::new(setup(Mode::Auto, None, &[]));
    let turns = vec![
        MockTurn::ToolUses(vec![(
            "write_file".into(),
            json!({ "path": "a.txt", "content": "x" }),
        )]),
        MockTurn::Text("done".into()),
    ];
    let agent = Agent::builder()
        .workspace(auto.dir.path())
        .with_default_tools()
        .with_mock_provider(turns)
        .model("mock/x")
        .permission("write_file", Decision::Deny)
        .with_approval_handler(Arc::new(Auto(auto.clone())))
        .build()
        .unwrap();
    agent.run("go").await.unwrap();
    assert!(!auto.dir.path().join("a.txt").exists());
    assert!(auto.entries().is_empty());
}
