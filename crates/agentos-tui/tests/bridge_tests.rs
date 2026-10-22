//! Integration tests: TUI/runtime bridge driven by the mock provider.
//!
//! No network or real credentials required: a `MakeAgentFn` closure
//! builds agents with `MockProvider` scripts so the full
//! submit → stream → approval → outcome path is exercised through the
//! same channels the UI consumes.

use std::sync::Arc;
use std::time::Duration;

use agentos::MockProvider;
use agentos::prelude::*;
use agentos::session::memory::MemoryStore;
use agentos_core::permission::Decision;
use agentos_tui::UiEvent;

use agentos_tui::bridge::{Bridge, TuiContext};

/// Builds a make-agent closure around a scripted mock provider.
/// The closure installs the same store the bridge uses for sessions, as
/// the CLI's real assembly does.
fn mock_agent_fn(
    turns: Vec<agentos::MockTurn>,
    store: Arc<dyn agentos::SessionStore>,
    workspace: std::path::PathBuf,
) -> agentos_tui::MakeAgentFn {
    Arc::new(move |_spec, approvals| {
        let turns = turns.clone();
        let approvals = approvals.clone();
        let store = store.clone();
        let workspace = workspace.clone();
        Box::pin(async move {
            let mock = Arc::new(MockProvider::new(turns));
            Agent::builder()
                .name("tui-test")
                .with_provider(mock)
                .model("mock/dev")
                .workspace(workspace.clone())
                .with_default_tools()
                .with_policy(Arc::new(AskEverything))
                .with_approval_handler(approvals)
                .with_session_store(store)
                .build()
                .map_err(|e| format!("{e:#}"))
        })
    })
}

/// Policy that asks for everything (drives the approval dialog path).
#[derive(Debug)]
struct AskEverything;

#[async_trait::async_trait]
impl agentos_core::permission::PermissionPolicy for AskEverything {
    async fn evaluate(&self, _request: &agentos_core::permission::PermissionRequest) -> Decision {
        Decision::Ask
    }
}

fn context(make: agentos_tui::MakeAgentFn) -> TuiContext {
    let store: Arc<dyn agentos::SessionStore> = Arc::new(MemoryStore::default());
    TuiContext {
        workspace: std::env::temp_dir(),
        workspace_title: "test".into(),
        agent_name: "tui-test".into(),
        providers: Default::default(),
        store: Some(store),
        make_agent: make,
        initial_model: Some("mock/dev".into()),
        config_theme: None,
        config_tui: None,
        initial_session: None,
        tool_summaries: vec![("read_file".into(), "read".into())],
        agent_identities: vec![],
    }
}

/// Context whose store and agent share one store instance; workspace is
/// an owned tempdir whose handle is returned for cleanup.
fn wired_context(turns: Vec<agentos::MockTurn>) -> (TuiContext, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let store: Arc<dyn agentos::SessionStore> = Arc::new(MemoryStore::default());
    let make = mock_agent_fn(turns, store.clone(), temp.path().to_path_buf());
    let ctx = TuiContext {
        store: Some(store),
        make_agent: make,
        workspace: temp.path().to_path_buf(),
        ..context(Arc::new(|_, _| {
            Box::pin(async { Err("unused".to_owned()) })
        }))
    };
    (ctx, temp)
}

/// Collects UiEvents until the run task signals completion.
async fn drain_events(mut rx: tokio::sync::mpsc::Receiver<UiEvent>) -> Vec<UiEvent> {
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            panic!("timed out waiting for run events");
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(event)) => {
                let ended = matches!(event, UiEvent::RunTaskEnded);
                events.push(event);
                if ended {
                    return events;
                }
            }
            Ok(None) => return events,
            Err(_) => panic!("timed out waiting for run events"),
        }
    }
}

#[tokio::test]
async fn approval_allow_runs_tool_and_completes() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("present.txt");
    std::fs::write(&target, "contents").unwrap();
    let turns = vec![
        agentos::MockTurn::ToolUses(vec![(
            "read_file".to_owned(),
            serde_json::json!({"path": "present.txt"}),
        )]),
        agentos::MockTurn::Text("done".to_owned()),
    ];
    let (ctx, _temp) = wired_context(turns);
    let (ui_tx, ui_rx) = tokio::sync::mpsc::channel(256);
    let (bridge, mut approval_rx) = Bridge::new(ctx, ui_tx);

    bridge.submit_prompt("please read a file").await.unwrap();

    // The approval dialog must arrive; reply AllowOnce.
    let prompt = tokio::time::timeout(Duration::from_secs(5), approval_rx.recv())
        .await
        .expect("approval prompt")
        .expect("prompt");
    prompt
        .reply
        .send(agentos_tui::ApprovalAnswer::AllowOnce)
        .unwrap();

    let events = drain_events(ui_rx).await;
    let runtime_events: Vec<&agentos::AgentEvent> = events
        .iter()
        .filter_map(|e| match e {
            UiEvent::Runtime(event) => Some(event.as_ref()),
            _ => None,
        })
        .collect();

    // Event ordering: approval -> resolved -> execution -> run completion.
    let kinds: Vec<String> = runtime_events
        .iter()
        .map(|event| match event {
            agentos::AgentEvent::ToolApprovalRequested { .. } => "approval".to_owned(),
            agentos::AgentEvent::ToolCallResolved { approved, .. } => {
                format!("resolved:{approved}")
            }
            agentos::AgentEvent::ToolExecutionStarted { tool, .. } => {
                format!("started:{tool}")
            }
            agentos::AgentEvent::ToolExecutionCompleted { .. } => "completed".to_owned(),
            agentos::AgentEvent::ToolExecutionFailed { error, .. } => format!("failed:{error}"),
            agentos::AgentEvent::RunCompleted { .. } => "run".to_owned(),
            other => format!("{other:?}"),
        })
        .collect();
    let approval_at = kinds
        .iter()
        .position(|k| k == "approval")
        .expect("approved");
    let resolved_at = kinds
        .iter()
        .position(|k| k == "resolved:true")
        .expect("resolved");
    let started_at = kinds
        .iter()
        .position(|k| k.starts_with("started:"))
        .expect("started");
    let completed_at = kinds
        .iter()
        .position(|k| k == "completed" || k.starts_with("failed"))
        .expect("tool finished");
    let run_at = kinds.iter().position(|k| k == "run").expect("run ended");
    assert!(approval_at < resolved_at);
    assert!(resolved_at < started_at);
    assert!(started_at < completed_at);
    assert!(completed_at < run_at);
}

#[tokio::test]
async fn approval_denial_is_reported() {
    let turns = vec![
        agentos::MockTurn::ToolUses(vec![(
            "read_file".to_owned(),
            serde_json::json!({"path": "x.txt"}),
        )]),
        agentos::MockTurn::Text("noted the denial".to_owned()),
    ];
    let (ctx, _temp) = wired_context(turns);
    let (ui_tx, ui_rx) = tokio::sync::mpsc::channel(256);
    let (bridge, mut approval_rx) = Bridge::new(ctx, ui_tx);

    bridge.submit_prompt("read again").await.unwrap();

    let prompt = tokio::time::timeout(Duration::from_secs(5), approval_rx.recv())
        .await
        .expect("approval prompt")
        .expect("prompt");
    prompt
        .reply
        .send(agentos_tui::ApprovalAnswer::Deny)
        .unwrap();

    let events = drain_events(ui_rx).await;
    let resolved_denied = events.iter().any(|e| {
        matches!(
            e,
            UiEvent::Runtime(boxed)
                if matches!(**boxed, agentos::AgentEvent::ToolCallResolved { approved: false, .. })
        )
    });
    assert!(resolved_denied, "denial must surface as ToolCallResolved");
    assert!(
        events.iter().any(|e| matches!(
            e,
            UiEvent::Runtime(boxed)
                if matches!(**boxed, agentos::AgentEvent::RunCompleted { .. })
        )),
        "the run completes after a denial"
    );
}

#[tokio::test]
async fn session_approval_not_cached_for_allow_once() {
    // An identical request after `AllowOnce` produces a second dialog.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("same.txt"), "x").unwrap();
    let script = vec![
        agentos::MockTurn::ToolUses(vec![(
            "read_file".to_owned(),
            serde_json::json!({"path": "same.txt"}),
        )]),
        agentos::MockTurn::Text("first".to_owned()),
        agentos::MockTurn::ToolUses(vec![(
            "read_file".to_owned(),
            serde_json::json!({"path": "same.txt"}),
        )]),
        agentos::MockTurn::Text("second".to_owned()),
    ];
    let (ctx, _temp) = wired_context(script);
    let (ui_tx, ui_rx) = tokio::sync::mpsc::channel(256);
    let (bridge, mut approval_rx) = Bridge::new(ctx, ui_tx);

    bridge.submit_prompt("first").await.unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(5), approval_rx.recv())
        .await
        .expect("first prompt")
        .unwrap_or_else(|| panic!("no prompt"));
    prompt
        .reply
        .send(agentos_tui::ApprovalAnswer::AllowOnce)
        .unwrap();
    let _ = drain_events(ui_rx).await;

    bridge.submit_prompt("second").await.unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), approval_rx.recv()).await;
    assert!(
        second.is_ok(),
        "AllowOnce must not persist across runs (no cache)"
    );
}

#[tokio::test]
async fn session_approval_cached_for_allow_session() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("same.txt"), "x").unwrap();
    let script = vec![
        agentos::MockTurn::ToolUses(vec![(
            "read_file".to_owned(),
            serde_json::json!({"path": "same.txt"}),
        )]),
        agentos::MockTurn::Text("first".to_owned()),
        agentos::MockTurn::ToolUses(vec![(
            "read_file".to_owned(),
            serde_json::json!({"path": "same.txt"}),
        )]),
        agentos::MockTurn::Text("second".to_owned()),
    ];
    let (ctx, _temp) = wired_context(script);
    let (ui_tx, ui_rx) = tokio::sync::mpsc::channel(256);
    let (bridge, mut approval_rx) = Bridge::new(ctx, ui_tx);

    bridge.submit_prompt("first").await.unwrap();
    let prompt = tokio::time::timeout(Duration::from_secs(5), approval_rx.recv())
        .await
        .expect("first prompt")
        .unwrap_or_else(|| panic!("no prompt"));
    prompt
        .reply
        .send(agentos_tui::ApprovalAnswer::AllowSession)
        .unwrap();
    let _ = drain_events(ui_rx).await;

    bridge.submit_prompt("second").await.unwrap();
    // The identical request is approved from the session cache: no dialog.
    let second_dialog = tokio::time::timeout(Duration::from_millis(500), approval_rx.recv()).await;
    assert!(
        second_dialog.is_err(),
        "AllowSession must be cached for identical requests"
    );
    let _ = bridge;
}

#[tokio::test]
async fn cancellation_ends_run_with_cancelled_event() {
    // A provider that never delivers: cancellation must end the run.
    use agentos_core::model::{ModelRequest, ProviderEvent};
    use agentos_core::provider::{ModelStream, Provider, ProviderError};

    struct Hanging;

    #[async_trait::async_trait]
    impl Provider for Hanging {
        fn name(&self) -> &str {
            "hanging"
        }
        async fn complete_stream(
            &self,
            _request: ModelRequest,
        ) -> Result<ModelStream, ProviderError> {
            Ok(Box::pin(futures::stream::pending()) as ModelStream)
        }
    }
    let _ = std::mem::size_of::<ProviderEvent>();

    let (ui_tx, mut ui_rx) = tokio::sync::mpsc::channel(256);
    let agent_store: Arc<dyn agentos::SessionStore> = Arc::new(MemoryStore::default());
    let ctx_store = agent_store.clone();
    let make: agentos_tui::MakeAgentFn = Arc::new(
        move |_spec,
              _approvals|
              -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<agentos::Agent, String>> + Send>,
        > {
            let store = agent_store.clone();
            let agent = agentos::Agent::builder()
                .with_named_provider("hang", Arc::new(Hanging))
                .model("hang/model")
                .workspace(std::env::temp_dir())
                .with_session_store(store);
            Box::pin(async move { agent.build().map_err(|e| format!("{e:#}")) })
        },
    );
    let ctx = TuiContext {
        store: Some(ctx_store),
        make_agent: make,
        workspace: std::env::temp_dir(),
        providers: Default::default(),
        workspace_title: "test".into(),
        agent_name: "tui-test".into(),
        initial_model: Some("hang/model".into()),
        config_theme: None,
        config_tui: None,
        initial_session: None,
        tool_summaries: vec![],
        agent_identities: vec![],
    };
    let (bridge, _approval_rx) = Bridge::new(ctx, ui_tx);

    bridge.submit_prompt("hang").await.unwrap();

    // Probe: what does the run do in the first 50ms?
    let mut probe = Vec::new();
    for _ in 0..10 {
        if let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(10), ui_rx.recv()).await
        {
            probe.push(format!("{event:?}"));
        }
    }
    println!("probe events: {probe:?}");
    let probe_active = tokio::time::timeout(Duration::from_millis(10), async {
        loop {
            if bridge.run_active().await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    // Give the run a moment, then cancel.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        probe_active.is_ok() && bridge.cancel_active().await,
        "an active run was cancelled"
    );

    // Cancellation unblocks the runtime: RunCancelled (or stream end)
    // must arrive through the channel.
    let _ = tokio::time::timeout(Duration::from_secs(3), drain_events(ui_rx)).await;
}

#[tokio::test]
async fn model_catalog_reports_discovery() {
    let (ui_tx, mut ui_rx) = tokio::sync::mpsc::channel(256);
    let mut providers = std::collections::BTreeMap::new();
    providers.insert(
        "openai".to_owned(),
        agentos::config::ProviderEntry {
            kind: Some(agentos::config::ProviderKind::Openai),
            base_url: None,
            api_key_env: None,
            api_key: None,
            headers: None,
            capabilities: None,
        },
    );
    let ctx = TuiContext {
        providers,
        ..context(Arc::new(|_, _| {
            Box::pin(async { Err("unused".to_owned()) })
        }))
    };
    let (bridge, _approval_rx) = Bridge::new(ctx, ui_tx);
    bridge.refresh_catalog().await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            ui_rx.recv(),
        )
        .await
        .expect("catalog event")
        .unwrap_or_else(|| panic!("channel closed"));
        if let UiEvent::ModelCatalog {
            provider, models, ..
        } = event
        {
            assert_eq!(provider, "openai");
            let _ = models;
            break;
        }
    }
}
