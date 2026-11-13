//! Code Mode permission policy end to end (ADR 0037), offline: a scripted
//! model runs `mcp_execute` over a mock MCP tool, the real McpToolPolicy
//! decides, the real PermissionBroker holds the ask, and a decision arrives the
//! way a Discord click delivers it (`broker.decide`). The script stays parked,
//! then resumes or catches a permission error.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agentos::Agent;
use agentos::mcp_policy::{McpToolPolicy, McpToolRules};
use agentos::policies::{Decision as Rule, session_policy};
use agentos::prelude::*;
use agentos::session::SessionStore;
use agentos_codemode::{BridgeEntry, McpDiscoverTool, McpExecuteTool, ToolSource, ToolSummary};
use agentos_core::message::ContentBlock;
use agentos_server::broker::Decision;
use agentos_server::registry::ExecutionEntry;
use agentos_server::supervisor::Submission;
use agentos_server::{ServerConfig, ServerSettings, ServerState};
use serde_json::{Value, json};

/// One mock MCP tool, counting the calls that really reached it.
struct MockMcpTool {
    name: String,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Tool for MockMcpTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "mock mcp tool"
    }
    fn input_schema(&self) -> &Value {
        static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| json!({"type": "object"}))
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ExternalProcess
    }
    async fn execute(&self, _input: &Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::text(format!("ran {}", self.name)))
    }
}

struct Harness {
    state: Arc<ServerState>,
    calls: Arc<AtomicUsize>,
    _dir: tempfile::TempDir,
}

fn bridge_entry(id: &str, calls: &Arc<AtomicUsize>) -> BridgeEntry {
    BridgeEntry {
        summary: ToolSummary {
            id: format!("mock.{id}"),
            server: "mock".into(),
            name: id.into(),
            description: "mock mcp tool".into(),
            side_effect: SideEffect::ExternalProcess,
            input_schema: json!({"type": "object"}),
        },
        tool: Arc::new(MockMcpTool {
            name: id.into(),
            calls: calls.clone(),
        }),
    }
}

/// Assembled like the CLI: session policy for the outer tool, McpToolPolicy
/// behind the gate, and the supervisor's broker as the approval path.
async fn harness(turns: Vec<MockTurn>) -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(dir.path()).expect("canonicalize");
    let db_path = root.join(".agentos").join("sessions.sqlite3");
    let store: Arc<dyn SessionStore> = Arc::new(
        agentos::session::sqlite::SqliteSessionStore::open(&db_path)
            .await
            .expect("store"),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let source = Arc::new(ToolSource::new(vec![
        bridge_entry("asked", &calls),
        bridge_entry("other", &calls),
        bridge_entry("forbidden", &calls),
        bridge_entry("trusted", &calls),
    ]));
    let gate = Arc::new(McpToolPolicy::new(
        McpToolRules::new(
            None,
            Vec::new(),
            vec![
                ("mock.asked".into(), Rule::Ask),
                ("mock.other".into(), Rule::Ask),
                ("mock.forbidden".into(), Rule::Deny),
                ("mock.trusted".into(), Rule::Allow),
            ],
        ),
        Rule::Ask,
    ));
    let agent = Agent::builder()
        .name("e2e")
        .workspace(&root)
        .model("mock/e2e")
        .with_mock_provider(turns)
        .with_tool(Arc::new(McpExecuteTool::new(
            source.clone(),
            gate,
            agentos_codemode::RuntimeLimits::default(),
        )))
        .with_tool(Arc::new(McpDiscoverTool::new(source)))
        .with_policy(session_policy(Rule::Ask, &Default::default()))
        .with_session_store(store.clone())
        .build()
        .expect("agent");
    let state = ServerState::start(ServerConfig::new(
        agent,
        store,
        db_path,
        ServerSettings::default(),
        Vec::new(),
    ))
    .await
    .expect("server state");
    Harness {
        state,
        calls,
        _dir: dir,
    }
}

fn script_turns(scripts: &[&str]) -> Vec<MockTurn> {
    scripts
        .iter()
        .flat_map(|code| {
            [
                MockTurn::ToolUses(vec![("mcp_execute".into(), json!({ "code": code }))]),
                MockTurn::Text("done".into()),
            ]
        })
        .collect()
}

impl Harness {
    async fn session(&self) -> String {
        self.state
            .store
            .create_session("e2e")
            .await
            .expect("session")
            .to_string()
    }

    async fn start(&self, session: &str) -> Arc<ExecutionEntry> {
        match self
            .state
            .supervisor
            .submit(
                session.to_owned(),
                "go".into(),
                None,
                None,
                "tester",
                None,
                "hash",
            )
            .await
            .expect("submit")
        {
            Submission::Created(entry) => entry,
            _ => panic!("expected a new execution"),
        }
    }

    /// The next pending ask beyond the `seen` ones: its id and tool.
    async fn next_ask(&self, entry: &ExecutionEntry, seen: &[String]) -> (String, String) {
        for _ in 0..500 {
            let pending = self
                .state
                .broker
                .pending_permission_ids(&entry.spec.id)
                .await;
            // The broker registers the ask, persists its row, then moves the
            // run to WaitingPermission, so a request counts as arrived once
            // all three are visible.
            let waiting = entry.status_async().await.status
                == agentos_server::api::RunStatus::WaitingPermission;
            if let Some(id) = pending.into_iter().find(|id| waiting && !seen.contains(id)) {
                let row = self
                    .state
                    .executions
                    .get_permission(&entry.spec.id, &id)
                    .await
                    .expect("row");
                if let Some(row) = row {
                    return (id, row.tool);
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no new permission request arrived");
    }

    async fn decide(&self, entry: &ExecutionEntry, permission: &str, decision: Decision) {
        self.state
            .broker
            .decide(&entry.spec.id, permission, decision)
            .await
            .expect("decision records");
    }

    async fn finish(&self, entry: &ExecutionEntry) {
        for _ in 0..1_000 {
            if entry.status_async().await.status.is_terminal() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("execution did not finish");
    }

    /// Every mcp_execute result of the session, oldest first.
    async fn script_results(&self, session: &str) -> Vec<Value> {
        let session = session.parse::<uuid::Uuid>().expect("session id");
        let messages = self
            .state
            .store
            .load_messages(agentos::SessionId::from_uuid(session))
            .await
            .expect("messages");
        messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => {
                    Some(serde_json::from_str(content).expect("script envelope"))
                }
                _ => None,
            })
            .collect()
    }

    /// Tools that raised a permission request in this execution.
    async fn asked_tools(&self, entry: &ExecutionEntry) -> Vec<String> {
        self.state
            .executions
            .list_permissions(&entry.spec.id)
            .await
            .expect("permissions")
            .into_iter()
            .map(|row| row.tool)
            .collect()
    }
}

const CALL_ASKED: &str = r#"
try { return { result: await mcp.call("mock.asked", {n: 1}) }; }
catch (e) { return { caught: e.code, name: e.name, message: e.message }; }
"#;

#[tokio::test(flavor = "multi_thread")]
async fn ask_parks_the_script_on_a_human_then_resumes_or_raises() {
    let run = harness(script_turns(&[CALL_ASKED, CALL_ASKED])).await;
    let session = run.session().await;

    // Approved: only the inner id ever asks, and the script resumes.
    let entry = run.start(&session).await;
    let (permission, tool) = run.next_ask(&entry, &[]).await;
    assert_eq!(tool, "mock.asked", "no outer mcp_execute card");
    assert_eq!(
        entry.status_async().await.status,
        agentos_server::api::RunStatus::WaitingPermission
    );
    assert_eq!(
        run.calls.load(Ordering::SeqCst),
        0,
        "parked before the call"
    );
    run.decide(&entry, &permission, Decision::AllowOnce).await;
    run.finish(&entry).await;
    assert_eq!(run.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        run.script_results(&session).await[0]["data"]["result"],
        "ran asked"
    );

    // Allow once minted nothing: the same id asks again, and a denial is a
    // catchable error while the tool never runs.
    let entry = run.start(&session).await;
    let (permission, _) = run.next_ask(&entry, &[]).await;
    run.decide(&entry, &permission, Decision::Deny).await;
    run.finish(&entry).await;
    assert_eq!(run.calls.load(Ordering::SeqCst), 1, "denied call never ran");
    let denied = &run.script_results(&session).await[1]["data"];
    assert_eq!(denied["caught"], "permission_denied");
    assert_eq!(denied["name"], "McpError");
    assert!(
        denied["message"].as_str().unwrap().contains("mock.asked"),
        "{denied}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn always_allow_grants_exactly_the_named_tool_for_the_session() {
    let grant_then_other = r#"
const first = await mcp.call("mock.asked", {n: 1});
const second = await mcp.call("mock.asked", {n: 2});
const third = await mcp.call("mock.other", {});
return [first, second, third];
"#;
    let later = r#"
let forbidden;
try { await mcp.call("mock.forbidden", {}); } catch (e) { forbidden = e.code; }
return [await mcp.call("mock.asked", {n: 3}), await mcp.call("mock.trusted", {}), forbidden];
"#;
    let run = harness(script_turns(&[grant_then_other, later, CALL_ASKED])).await;
    let session = run.session().await;

    let entry = run.start(&session).await;
    let (first, tool) = run.next_ask(&entry, &[]).await;
    assert_eq!(tool, "mock.asked");
    run.decide(&entry, &first, Decision::AllowSession).await;
    // The same id with other arguments passes; the different id asks.
    let (second, tool) = run.next_ask(&entry, std::slice::from_ref(&first)).await;
    assert_eq!(tool, "mock.other");
    run.decide(&entry, &second, Decision::AllowOnce).await;
    run.finish(&entry).await;
    assert_eq!(run.asked_tools(&entry).await, ["mock.asked", "mock.other"]);
    assert_eq!(run.calls.load(Ordering::SeqCst), 3);
    let row = run
        .state
        .executions
        .get_permission(&entry.spec.id, &first)
        .await
        .expect("row")
        .expect("present");
    assert_eq!(
        row.state, "allowed_session",
        "the audit row keeps the scope"
    );

    // The next turn of the session: no card for the grant or the allow rule,
    // and the deny rule refuses without a card.
    let entry = run.start(&session).await;
    run.finish(&entry).await;
    assert!(run.asked_tools(&entry).await.is_empty());
    assert_eq!(
        run.script_results(&session).await[1]["data"],
        json!(["ran asked", "ran trusted", "permission_denied"])
    );

    // Another session holds no grant.
    let other_session = run.session().await;
    let entry = run.start(&other_session).await;
    let (permission, tool) = run.next_ask(&entry, &[]).await;
    assert_eq!(tool, "mock.asked");
    run.decide(&entry, &permission, Decision::Deny).await;
    run.finish(&entry).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_asks_in_one_turn_each_get_their_own_request() {
    let one = r#"return await mcp.call("mock.asked", {});"#;
    let two = r#"return await mcp.call("mock.other", {});"#;
    let run = harness(vec![
        MockTurn::ToolUses(vec![
            ("mcp_execute".into(), json!({ "code": one })),
            ("mcp_execute".into(), json!({ "code": two })),
        ]),
        MockTurn::Text("done".into()),
    ])
    .await;
    let session = run.session().await;
    let entry = run.start(&session).await;

    let (first, _) = run.next_ask(&entry, &[]).await;
    let (second, _) = run.next_ask(&entry, std::slice::from_ref(&first)).await;
    let mut asked = run.asked_tools(&entry).await;
    asked.sort();
    assert_eq!(asked, ["mock.asked", "mock.other"]);

    // Deciding one must not hide that the other still waits on a human.
    run.decide(&entry, &first, Decision::AllowOnce).await;
    for _ in 0..50 {
        if run.calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(run.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        entry.status_async().await.status,
        agentos_server::api::RunStatus::WaitingPermission
    );

    run.decide(&entry, &second, Decision::AllowOnce).await;
    run.finish(&entry).await;
    assert_eq!(run.calls.load(Ordering::SeqCst), 2);
}

/// A run cancelled mid-ask resolves the request and never runs the tool, so a
/// click arriving later gets a refusal instead of a phantom grant.
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_parked_ask_ends_it_and_late_clicks_are_refused() {
    let run = harness(script_turns(&[CALL_ASKED])).await;
    let session = run.session().await;
    let entry = run.start(&session).await;
    let (permission, _) = run.next_ask(&entry, &[]).await;

    entry.cancel.cancel();
    run.finish(&entry).await;
    assert_eq!(run.calls.load(Ordering::SeqCst), 0);
    let late = run
        .state
        .broker
        .decide(&entry.spec.id, &permission, Decision::AllowOnce)
        .await;
    let error = late.expect_err("a finished ask cannot be approved");
    assert_eq!(error.code, "permission_expired");
}
