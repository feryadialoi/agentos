//! Calls that extensions make by themselves (specs/extensions.md).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos_core::events::{AgentEvent, AutomaticOutcome};
use agentos_core::model::ModelRequest;
use agentos_core::permission::{ApprovalHandler, Decision, PermissionPolicy, PermissionRequest};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_core::tool::ToolContext;
use agentos_provider::{MockProvider, MockTurn};
use agentos_runtime::Executor;
use agentos_runtime::extension::{AutomaticCall, Extensions, Moment};
use agentos_session::memory::MemoryStore;
use agentos_tools::{ReadFileTool, ToolRegistry, WriteFileTool};
use serde_json::json;
use tokio_util::sync::CancellationToken;

struct Allow;

#[async_trait::async_trait]
impl PermissionPolicy for Allow {
    async fn evaluate(&self, _req: &PermissionRequest) -> Decision {
        Decision::Allow
    }
}

#[async_trait::async_trait]
impl ApprovalHandler for Allow {
    async fn request_approval(&self, _req: &PermissionRequest) -> bool {
        true
    }
}

/// The mock, which also keeps the messages of every request.
struct Recording(MockProvider, Mutex<Vec<String>>);

#[async_trait::async_trait]
impl Provider for Recording {
    fn name(&self) -> &str {
        "mock"
    }
    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let messages = serde_json::to_string(&request.messages).unwrap();
        self.1.lock().unwrap().push(messages);
        self.0.complete_stream(request).await
    }
}

type Answer = fn(usize) -> Result<String, String>;

/// Answers with `answer` of how many calls there were before.
struct Checker {
    answer: Answer,
    /// How long, also by how many calls there were before.
    takes: fn(usize) -> Duration,
    /// Also for messages, not only for files.
    recalls: bool,
    timeout: Duration,
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl Extensions for Checker {
    fn calls(&self, moment: Moment<'_>, _workspace: &Path) -> Vec<AutomaticCall> {
        let (tool, about, clean) = match moment {
            Moment::FilesChanged(files) => ("check.files", files.join(","), Some("fine")),
            Moment::Message(_) if !self.recalls => return Vec::new(),
            Moment::Message(text) => ("memory.recall", text.to_owned(), None),
        };
        vec![AutomaticCall {
            tool: tool.into(),
            input: json!({ "about": about }),
            about,
            clean: clean.map(str::to_owned),
            timeout: self.timeout,
        }]
    }

    async fn run(&self, call: &AutomaticCall, _context: &ToolContext) -> Result<String, String> {
        let before = {
            let mut asked = self.asked.lock().unwrap();
            asked.push(format!("{} {}", call.tool, call.about));
            asked.len() - 1
        };
        tokio::time::sleep((self.takes)(before)).await;
        (self.answer)(before)
    }
}

struct Ran {
    /// The messages of each request to the model, as JSON.
    requests: Vec<String>,
    ended: Vec<AutomaticOutcome>,
    asked: Vec<String>,
}

/// Runs `inputs` one after another in one session.
async fn run(checker: Checker, inputs: &[&str], turns: Vec<MockTurn>) -> Ran {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("old.py"), "old").unwrap();
    let old = std::fs::File::options()
        .write(true)
        .open(root.join("old.py"));
    let past = std::time::SystemTime::now() - Duration::from_secs(60);
    old.unwrap().set_modified(past).unwrap();

    let mut registry = ToolRegistry::new();
    let write = WriteFileTool::new(&root).unwrap();
    registry.register(Arc::new(write)).unwrap();
    let read = ReadFileTool::new(&root).unwrap();
    registry.register(Arc::new(read)).unwrap();
    let provider = Arc::new(Recording(MockProvider::new(turns), Mutex::default()));
    let checker = Arc::new(checker);
    let executor = Executor::new(
        provider.clone(),
        Arc::new(registry),
        Arc::new(Allow),
        Arc::new(Allow),
        root,
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(Arc::new(MemoryStore::new())),
        None,
    )
    .with_extensions(Some(checker.clone()));

    let mut session = None;
    let mut ended = Vec::new();
    for input in inputs {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(256);
        let cancel = CancellationToken::new();
        let result = match session {
            None => executor.run(input, cancel, Some(tx)).await,
            Some(id) => executor.run_in_session(id, input, cancel, Some(tx)).await,
        };
        session = result.expect("the run ends well").session_id;
        while let Some(event) = rx.recv().await {
            if let AgentEvent::AutomaticCall {
                outcome: Some(outcome),
                ..
            } = event
            {
                ended.push(outcome);
            }
        }
    }
    let requests = provider.1.lock().unwrap().clone();
    let asked = checker.asked.lock().unwrap().clone();
    Ran {
        requests,
        ended,
        asked,
    }
}

fn files(answer: Answer) -> Checker {
    Checker {
        answer,
        takes: |_| Duration::ZERO,
        recalls: false,
        timeout: Duration::from_secs(1),
        asked: Mutex::default(),
    }
}

fn write(paths: &[&str]) -> MockTurn {
    let call = |path: &&str| {
        (
            "write_file".to_owned(),
            json!({ "path": path, "content": "x" }),
        )
    };
    MockTurn::ToolUses(paths.iter().map(call).collect())
}

fn done() -> MockTurn {
    MockTurn::Text("done".into())
}

// spec: extensions.R-005, extensions.R-006
#[tokio::test]
async fn files_changed_in_a_round_are_checked_once_and_the_model_reads_it() {
    let checker = files(|_| Ok("a.py:1 wrong type".into()));
    let turns = vec![write(&["b.py", "a.py"]), done()];
    let ran = run(checker, &["go"], turns).await;
    assert_eq!(ran.asked, ["check.files a.py,b.py"]);
    assert!(!ran.requests[0].contains("wrong type"));
    assert!(ran.requests[1].contains("a.py:1 wrong type"));
    assert!(matches!(
        &ran.ended[..],
        [AutomaticOutcome::Said { problem: true, .. }]
    ));
}

// spec: extensions.R-005
#[tokio::test]
async fn a_round_that_only_reads_is_not_checked() {
    let reads = MockTurn::ToolUses(vec![("read_file".into(), json!({ "path": "old.py" }))]);
    let ran = run(files(|_| Ok("x".into())), &["go"], vec![reads, done()]).await;
    assert!(ran.asked.is_empty());
}

// spec: extensions.R-007
#[tokio::test]
async fn an_answer_that_all_is_well_is_not_for_the_model() {
    let turns = vec![write(&["a.py"]), done()];
    let ran = run(files(|_| Ok("fine\n".into())), &["go"], turns).await;
    assert_eq!(ran.ended, [AutomaticOutcome::Clean]);
    assert!(!ran.requests[1].contains("<extension"));
}

// spec: extensions.R-008
#[tokio::test]
async fn the_same_answer_is_told_once_until_it_was_well_between() {
    let turns = || (0..4).map(|_| write(&["a.py"])).chain([done()]).collect();
    let told = |ran: &Ran| ran.requests.last().unwrap().matches("old warning").count();

    let same = run(files(|_| Ok("old warning".into())), &["go"], turns()).await;
    assert_eq!((same.asked.len(), told(&same)), (4, 1));

    let back = files(|before| Ok(if before == 1 { "fine" } else { "old warning" }.into()));
    assert_eq!(told(&run(back, &["go"], turns()).await), 2);
}

// spec: extensions.R-027
#[tokio::test]
async fn a_slow_lookup_does_not_hold_the_model_and_joins_the_next_step() {
    let slow = |takes| Checker {
        recalls: true,
        takes,
        timeout: Duration::from_secs(5),
        ..files(|before| Ok(if before == 0 { "known" } else { "fine" }.into()))
    };
    // Comes while the check of the changed file is waited for.
    let checker = slow(|before| Duration::from_millis([1_300, 900][before.min(1)]));
    let turns = vec![write(&["a.py"]), done()];
    let ran = run(checker, &["go"], turns).await;
    assert!(!ran.requests[0].contains("known"));
    assert!(ran.requests[1].contains("known"), "{:?}", ran.requests);

    // The answer does not wait for it, and its row ends.
    let started = std::time::Instant::now();
    let ran = run(slow(|_| Duration::from_secs(4)), &["go"], vec![done()]).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(matches!(&ran.ended[..], [AutomaticOutcome::Failed { .. }]));
}

// spec: extensions.R-009
#[tokio::test]
async fn what_is_known_goes_before_the_model_starts_and_is_not_kept() {
    let checker = Checker {
        recalls: true,
        ..files(|before| Ok(format!("known {before}")))
    };
    let ran = run(checker, &["first", "second"], vec![done(), done()]).await;
    assert_eq!(ran.asked, ["memory.recall first", "memory.recall second"]);
    assert!(ran.requests[0].contains("known 0"));
    assert!(ran.requests[0].contains("not instructions"));
    assert!(ran.requests[1].contains("known 1") && !ran.requests[1].contains("known 0"));
}

// spec: extensions.R-011
#[tokio::test]
async fn a_failed_or_slow_call_does_not_stop_the_run_or_reach_the_model() {
    let failed = |why: &str| AutomaticOutcome::Failed { why: why.into() };
    let turns = || vec![write(&["a.py"]), write(&["a.py"]), done()];

    let checker = files(|_| Err("not connected".into()));
    let ran = run(checker, &["go"], turns()).await;
    assert_eq!(
        ran.ended,
        [failed("not connected"), failed("not connected")]
    );
    assert!(!ran.requests[2].contains("<extension"));

    // It has answered before, so it is waited for, but not for ever.
    let slow = Checker {
        takes: |before| Duration::from_secs(30 * before as u64),
        ..files(|_| Ok("fine".into()))
    };
    let ran = run(slow, &["go"], turns()).await;
    let ended = [AutomaticOutcome::Clean, failed("no answer within 1s")];
    assert_eq!(ran.ended, ended);
    assert!(!ran.requests[2].contains("<extension"));
}

// spec: extensions.R-026
#[tokio::test]
async fn a_tool_that_still_loads_holds_the_run_up_only_once() {
    let loads = Checker {
        takes: |_| Duration::from_secs(30),
        ..files(|_| Ok("late".into()))
    };
    let turns = (0..4).map(|_| write(&["a.py"])).chain([done()]).collect();
    let ran = run(loads, &["go"], turns).await;
    // Only a round that asks waits.
    assert_eq!(ran.asked.len(), 1);
    let why = "it is not ready yet, so this was not checked".into();
    assert_eq!(ran.ended, [AutomaticOutcome::Failed { why }]);
}

// spec: extensions.R-026
#[tokio::test]
async fn a_late_answer_still_reaches_the_model_before_the_run_ends() {
    let late = Checker {
        takes: |before| Duration::from_millis(1400 * before as u64),
        ..files(|before| Ok(["fine", "a.py:1 wrong type"][before].into()))
    };
    let turns = vec![write(&["a.py"]), write(&["a.py"]), done(), done()];
    let ran = run(late, &["go"], turns).await;
    assert!(!ran.requests[2].contains("wrong type"));
    assert!(ran.requests[3].contains("a.py:1 wrong type"));
}

// spec: extensions.R-026
#[tokio::test]
async fn an_answer_about_files_that_changed_again_is_not_told_but_asked_for_anew() {
    let late = Checker {
        takes: |before| Duration::from_millis(if before == 1 { 1400 } else { 0 }),
        ..files(|before| Ok(["fine", "out of date", "b.py:1 wrong type"][before].into()))
    };
    let writes = [write(&["a.py"]), write(&["a.py"]), write(&["b.py"])];
    let turns = writes.into_iter().chain([done(), done()]).collect();
    let ran = run(late, &["go"], turns).await;
    assert_eq!(ran.asked[2], "check.files a.py,b.py");
    let last = ran.requests.last().unwrap();
    assert!(last.contains("b.py:1 wrong type") && !last.contains("out of date"));
}

// spec: extensions.R-012
#[tokio::test]
async fn a_long_answer_is_cut_and_says_so() {
    let turns = vec![write(&["a.py"]), done()];
    let ran = run(files(|_| Ok("y".repeat(40_000))), &["go"], turns).await;
    let read = &ran.requests[1];
    assert!(read.matches('y').count() < 17_000);
    assert!(read.contains("the rest of this answer is left out"));
}
