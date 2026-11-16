//! Streaming-transport tests: the OpenAPI contract artifact and the
//! WebSocket protocol (the SSE surface is covered by server_mode.rs).

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use agentos::MockTurn;
use agentos::prelude::*;
use agentos_server::{
    EventSettings, ExecutionLimits, ServerConfig, ServerSettings, ServerState, routes,
};

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("README.md"), "ws-test").expect("readme");
    dir
}

/// Parks long enough that the subscribe handshake races live streaming.
struct DelayTool;

#[async_trait::async_trait]
impl agentos::Tool for DelayTool {
    fn name(&self) -> &str {
        "delay"
    }
    fn description(&self) -> &str {
        "sleeps briefly, then reports done"
    }
    fn input_schema(&self) -> &serde_json::Value {
        static EMPTY: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
        EMPTY.get_or_init(|| serde_json::json!({"type": "object"}))
    }
    fn side_effect(&self) -> agentos::SideEffect {
        agentos::SideEffect::ReadOnly
    }
    async fn execute(
        &self,
        _input: &serde_json::Value,
        _ctx: &agentos::ToolContext,
    ) -> Result<agentos::ToolOutput, agentos::ToolError> {
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(agentos::ToolOutput::text("delay tool done"))
    }
}

/// Blocks forever; keeps runs non-terminal for the scope-cap test.
struct SlowTool;

#[async_trait::async_trait]
impl agentos::Tool for SlowTool {
    fn name(&self) -> &str {
        "slow"
    }
    fn description(&self) -> &str {
        "blocks forever"
    }
    fn input_schema(&self) -> &serde_json::Value {
        static EMPTY: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
        EMPTY.get_or_init(|| serde_json::json!({"type": "object"}))
    }
    fn side_effect(&self) -> agentos::SideEffect {
        agentos::SideEffect::ReadOnly
    }
    async fn execute(
        &self,
        _input: &serde_json::Value,
        _ctx: &agentos::ToolContext,
    ) -> Result<agentos::ToolOutput, agentos::ToolError> {
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

/// The api key every ws-server test uses.
fn test_key() -> Option<String> {
    Some("wk-test-token".to_owned())
}

fn http_client() -> reqwest::Client {
    reqwest::Client::new()
}

async fn authed_create_session(client: &reqwest::Client, base: &str) -> String {
    let session: serde_json::Value = client
        .post(format!("http://{base}/api/v1/sessions"))
        .header("authorization", "Bearer wk-test-token")
        .json(&serde_json::json!({"title": "ws"}))
        .send()
        .await
        .expect("session")
        .json()
        .await
        .expect("json");
    session["id"].as_str().unwrap().to_owned()
}

async fn authed_start_execution(
    client: &reqwest::Client,
    base: &str,
    session: &str,
    content: &str,
) -> String {
    let accepted: serde_json::Value = client
        .post(format!(
            "http://{base}/api/v1/sessions/{session}/executions"
        ))
        .header("authorization", "Bearer wk-test-token")
        .json(&serde_json::json!({"input": {"type": "text", "content": content}}))
        .send()
        .await
        .expect("start")
        .json()
        .await
        .expect("json");
    accepted["executionId"].as_str().unwrap().to_owned()
}

/// Polls the execution to a terminal status (or fails the test).
async fn await_terminal(client: &reqwest::Client, base: &str, execution_id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(tokio::time::Instant::now() < deadline, "run must finish");
        let status: serde_json::Value = client
            .get(format!("http://{base}/api/v1/executions/{execution_id}"))
            .header("authorization", "Bearer wk-test-token")
            .send()
            .await
            .expect("status")
            .json()
            .await
            .expect("json");
        if matches!(
            status["status"].as_str(),
            Some("completed") | Some("failed") | Some("cancelled")
        ) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Opens the WebSocket with the test bearer token.
async fn connect_ws(
    base: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let mut request = format!("ws://{base}/api/v1/ws")
        .into_client_request()
        .expect("client request");
    request.headers_mut().insert(
        "authorization",
        axum::http::HeaderValue::from_static("Bearer wk-test-token"),
    );
    let (ws, _response) = tokio_tungstenite::connect_async(request)
        .await
        .expect("ws connect");
    ws
}

/// Builds the standard test agent (scripted mock provider) over the SAME
/// session store instance the server uses (single shared pool, mirroring
/// the CLI's single-pool server mode).
async fn standard_agent(store: std::sync::Arc<dyn agentos::session::SessionStore>) -> Agent {
    Agent::builder()
        .name("ws-agent")
        .model("mock/server")
        .with_default_tools()
        .with_policy(std::sync::Arc::new(agentos::policies::AllowAll))
        .with_session_store(store)
        .with_mock_provider(vec![MockTurn::Text("ws replay answer".to_owned())])
        .build()
        .expect("agent")
}

async fn spawn() -> (String, tempfile::TempDir, std::sync::Arc<ServerState>) {
    let settings = ServerSettings {
        api_key: Some("wk-test-token".to_owned()),
        ..ServerSettings::default()
    };
    spawn_with_agent(settings, standard_agent).await
}

/// Binds the server with an agent built over the same session store
/// instance the state uses.
async fn spawn_with_agent(
    settings: ServerSettings,
    make_agent: impl AsyncFnOnce(std::sync::Arc<dyn agentos::session::SessionStore>) -> Agent,
) -> (String, tempfile::TempDir, std::sync::Arc<ServerState>) {
    let dir = workspace();
    let path = dir.path().join(".agentos").join("sessions.sqlite3");
    let store: std::sync::Arc<dyn agentos::session::SessionStore> = std::sync::Arc::new(
        agentos::session::sqlite::SqliteSessionStore::open(&path)
            .await
            .expect("store"),
    );

    let agent = make_agent(store.clone()).await;
    let state = ServerState::start(ServerConfig::new(
        agent,
        store,
        path.clone(),
        settings,
        Vec::new(),
    ))
    .await
    .expect("state");
    let app = routes::router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (addr.to_string(), dir, state)
}

/// The served OpenAPI document parses and the contract stays honest on
/// its core terms (a drift guard: names/patterns the protocol depends on).
#[test]
fn openapi_document_is_well_formed() {
    let document = agentos_server::routes::openapi_json();
    let parsed: serde_json::Value = serde_json::from_str(document).expect("openapi json parses");
    assert_eq!(parsed["openapi"], "3.1.0");
    for path in [
        "/api/v1/sessions",
        "/api/v1/sessions/{id}/executions",
        "/api/v1/executions/{id}/cancel",
        "/api/v1/executions/{id}/events",
        "/api/v1/executions/{id}/permissions/{permissionId}/decision",
        "/api/v1/identity",
        "/api/v1/identity/avatar",
        "/api/v1/ws",
        "/api/v1/gateway/deliveries",
        "/api/v1/gateway/deliveries/{id}",
        "/api/v1/gateway/deliveries/{id}/retry",
        "/api/v1/gateway/settings",
        "/api/v1/gateway/health",
        "/api/v1/gateway/digest",
        "/api/v1/gateway/test-message",
        "/api/v1/audit",
    ] {
        assert!(
            parsed["paths"].get(path).is_some(),
            "openapi must document {path}"
        );
    }
    // Error envelope described.
    let error = parsed["components"]["schemas"]["Error"]
        .as_object()
        .expect("error schema");
    assert!(error.contains_key("properties") || error.keys().next().is_some());
}

#[tokio::test]
async fn websocket_subscribes_and_replays_terminal_history() {
    let (addr, _dir, _state) = spawn().await;
    let (base, _dir2) = (addr.clone(), ());

    // Prepare durable terminal history over HTTP.
    let http = format!("http://{base}");
    let client = reqwest::Client::new();
    let session: serde_json::Value = client
        .post(format!("{http}/api/v1/sessions"))
        .header("authorization", "Bearer wk-test-token")
        .json(&serde_json::json!({"title": "ws"}))
        .send()
        .await
        .expect("session")
        .json()
        .await
        .expect("json");
    let session_id = session["id"].as_str().unwrap().to_owned();
    let accepted: serde_json::Value = client
        .post(format!("{http}/api/v1/sessions/{session_id}/executions"))
        .header("authorization", "Bearer wk-test-token")
        .json(&serde_json::json!({"input": {"type": "text", "content": "answer"}}))
        .send()
        .await
        .expect("start")
        .json()
        .await
        .expect("json");
    let execution_id = accepted["executionId"].as_str().unwrap().to_owned();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut last_status = String::new();
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "run must finish ({last_status})"
        );
        let status: serde_json::Value = client
            .get(format!("{http}/api/v1/executions/{execution_id}"))
            .header("authorization", "Bearer wk-test-token")
            .send()
            .await
            .expect("status")
            .json()
            .await
            .expect("json");
        last_status = status.to_string();
        if status["status"] == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut request = format!("ws://{base}/api/v1/ws")
        .into_client_request()
        .expect("client request");
    request.headers_mut().insert(
        "authorization",
        axum::http::HeaderValue::from_static("Bearer wk-test-token"),
    );
    let (mut ws, _response) = tokio_tungstenite::connect_async(request)
        .await
        .expect("ws connect");

    // hello (protocol version).
    let hello = next_text(&mut ws).await;
    assert_eq!(hello["type"], "hello", "{hello}");
    assert_eq!(hello["payload"]["protocolVersion"], 1);

    // Authenticated subscribe (auth ≠ ws-only; the upgrade requires the
    // header in deployments with a key — plain connect here, single token).
    send_json(
        &mut ws,
        serde_json::json!({
            "type": "execution.subscribe",
            "requestId": "r1",
            "payload": {"executionId": execution_id, "lastSeq": 0},
        }),
    )
    .await;

    let mut terminal_seen = false;
    let mut ended_seen = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !terminal_seen || !ended_seen {
        assert!(
            tokio::time::Instant::now() < deadline,
            "ws subscription did not terminate in time"
        );
        let frame = next_text(&mut ws).await;
        match frame["type"].as_str().unwrap_or_default() {
            "subscribed" => assert_eq!(frame["requestId"], "r1", "{frame}"),
            "execution.event" => {
                let payload = &frame["payload"];
                assert_eq!(payload["executionId"], execution_id);
                if payload["type"] == "execution.completed" {
                    terminal_seen = true;
                }
            }
            "execution.ended" => ended_seen = true,
            other => panic!("unexpected ws frame type {other}: {frame}"),
        }
    }
}

#[tokio::test]
async fn websocket_requires_origin_allowlist_for_browser_clients() {
    let (base, _dir, _state) = spawn().await;
    // With an empty CORS allow-list, an origin-bearing (browser) connect
    // is refused before upgrade (a neutral HTTP probe).
    let client = reqwest::Client::new();
    let response = client
        .get(format!("http://{base}/api/v1/ws"))
        .header("origin", "https://evil.example")
        .header("authorization", "Bearer wk-test-token")
        .send()
        .await
        .expect("ws probe");
    assert_eq!(response.status(), 400, "unlisted browser origins refused");
}

async fn next_text(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(tokio::time::Instant::now() < deadline, "ws frame timeout");
        let frame = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("frame deadline")
            .expect("stream")
            .expect("ws");
        match frame {
            WsMessage::Text(text) => {
                return serde_json::from_str(&text).expect("ws json");
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
            WsMessage::Binary(bytes) => {
                return serde_json::from_str(&String::from_utf8_lossy(&bytes))
                    .expect("ws binary json");
            }
            _ => continue,
        }
    }
}

async fn send_json(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    value: serde_json::Value,
) {
    ws.send(WsMessage::Text(value.to_string().into()))
        .await
        .expect("send");
}

/// Regression (handoff gap): subscribing WHILE an execution streams must
/// deliver every durable event of that execution — the live hub
/// subscription must be taken before the bootstrap replay so events
/// crossing the replay/live boundary are deduped, not lost.
#[tokio::test]
async fn websocket_subscribe_while_streaming_covers_durable_log_without_gaps() {
    let turns = vec![
        MockTurn::ToolUses(vec![("delay".into(), serde_json::json!({}))]),
        MockTurn::Text("slow done".to_owned()),
    ];
    let (base, _dir, state) = spawn_with_agent(ServerSettings::default(), async move |store| {
        Agent::builder()
            .name("stream-agent")
            .model("mock/server")
            .with_default_tools()
            .with_tool(std::sync::Arc::new(DelayTool))
            .with_policy(std::sync::Arc::new(agentos::policies::AllowAll))
            .with_session_store(store)
            .with_mock_provider(turns)
            .build()
            .expect("agent")
    })
    .await;

    let client = http_client();
    let session = authed_create_session(&client, &base).await;
    let execution_id = authed_start_execution(&client, &base, &session, "stream please").await;

    // Subscribe immediately while the run is streaming (delay tool parks 300ms).
    let mut ws = connect_ws(&base).await;
    let hello = next_text(&mut ws).await;
    assert_eq!(hello["type"], "hello");
    send_json(
        &mut ws,
        serde_json::json!({
            "type": "execution.subscribe",
            "requestId": "gap",
            "payload": {"executionId": execution_id, "lastSeq": 0},
        }),
    )
    .await;

    let mut received: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
    let mut subscribed_seen = false;
    let mut ended_seen = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !ended_seen {
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscription did not terminate: received {received:?}"
        );
        let frame = next_text(&mut ws).await;
        match frame["type"].as_str().unwrap_or_default() {
            "subscribed" => subscribed_seen = true,
            "execution.event" => {
                let payload = &frame["payload"];
                assert_eq!(payload["executionId"], execution_id);
                received.insert(payload["seq"].as_u64().expect("seq"));
            }
            "execution.ended" => ended_seen = true,
            other => panic!("unexpected frame {other}: {frame}"),
        }
    }
    assert!(
        subscribed_seen,
        "subscribed frame must precede the tail: {received:?}"
    );

    // Full durable log straight from the store: every stored seq must have
    // been delivered (deltas may be persisted-elided under heavy
    // backpressure, so exact set equality is deliberately not asserted —
    // coverage of the durable log is).
    let durable = state
        .executions
        .load_events(&execution_id, 0)
        .await
        .expect("durable log");
    assert!(!durable.is_empty(), "durable log must have events");
    for persisted in &durable {
        assert!(
            received.contains(&persisted.seq),
            "durable seq {} missing from the delivered set {received:?}",
            persisted.seq
        );
    }
    // The delivered set is gap-free over the fully delivered range.
    let max = *received.iter().max().expect("non-empty tail");
    assert_eq!(
        received.len(),
        max as usize,
        "delivered sequences must be contiguous from 1..={max}: {received:?}"
    );
}

/// Regression (store-error surfacing): a failed durable-log read must
/// surface as an error frame, never masquerade as empty history.
#[tokio::test]
async fn websocket_replay_db_error_surfaces_error_frame() {
    let (base, _dir, state) = spawn().await;
    let client = http_client();
    let session = authed_create_session(&client, &base).await;
    let execution_id = authed_start_execution(&client, &base, &session, "history").await;
    await_terminal(&client, &base, &execution_id).await;

    // Force `load_events` to fail: drop the events table through the
    // shared SQLite pool (the terminal row itself stays intact, so the
    // subscribe pre-check still passes and only the replay errors).
    let pool: sqlx::SqlitePool = state.store.sqlite_pool_handle().expect("sqlite pool");
    sqlx::query("DROP TABLE execution_events")
        .execute(&pool)
        .await
        .expect("drop table");

    let mut ws = connect_ws(&base).await;
    let _hello = next_text(&mut ws).await;
    send_json(
        &mut ws,
        serde_json::json!({
            "type": "execution.subscribe",
            "requestId": "re",
            "payload": {"executionId": execution_id, "lastSeq": 0},
        }),
    )
    .await;
    let frame = next_text(&mut ws).await;
    assert_eq!(frame["type"], "error", "{frame}");
    assert_eq!(frame["code"], "event_store_error", "{frame}");
    assert_eq!(frame["requestId"], "re", "{frame}");
}

/// Regression (liveness): a peer sending nothing is closed after the
/// idle window (2× ping interval), releasing its tasks; a client sending
/// application pings keeps the connection open.
#[tokio::test]
async fn websocket_closes_dead_peers_while_keeping_active_ones() {
    // idle window = 2 × heartbeat = 200ms.
    let settings = ServerSettings {
        api_key: test_key(),
        events: EventSettings {
            heartbeat: Duration::from_millis(100),
            ..Default::default()
        },
        ..ServerSettings::default()
    };
    let (base, _dir, state) = spawn_with_agent(settings, standard_agent).await;

    let mut ws = connect_ws(&base).await;
    let hello = next_text(&mut ws).await;
    assert_eq!(hello["type"], "hello");

    // Alive phase: application-level pings every 40ms keep it open.
    for _ in 0..10 {
        send_json(
            &mut ws,
            serde_json::json!({"type": "ping", "requestId": "alive"}),
        )
        .await;
        let frame = next_text(&mut ws).await;
        assert_eq!(frame["type"], "pong", "{frame}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Dead phase: total silence → the server must close the connection.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let terminated = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match ws.next().await {
                None => break,
                Some(Ok(WsMessage::Close(_))) | Some(Err(_)) => break,
                Some(Ok(_)) => continue, // drain queued frames (pings, pongs)
            }
        }
    })
    .await;
    assert!(
        terminated.is_ok(),
        "server must close a silent peer (2× ping interval)"
    );

    // The connection gauge must drain back to zero.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while state
        .ws_connections
        .load(std::sync::atomic::Ordering::Relaxed)
        != 0
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "ws gauge must drain"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Regression (scope cap): more live subscriptions than the per-connection
/// cap are refused with an error frame; earlier scopes keep working.
#[tokio::test]
async fn websocket_subscription_cap_is_bounded_per_connection() {
    // Every run hits the blocking tool and parks forever: a looping
    // provider keeps all 65 executions non-terminal (a plain script
    // would be drained after the first runs, exiting scopes early).
    let turns = MockProvider::looping(MockTurn::ToolUses(vec![(
        "slow".into(),
        serde_json::json!({}),
    )]));
    let settings = ServerSettings {
        api_key: test_key(),
        execution: ExecutionLimits {
            max_concurrent_runs: 2,
            max_queued_runs: 100,
            ..Default::default()
        },
        ..ServerSettings::default()
    };
    let (base, _dir, _state) = spawn_with_agent(settings, async move |store| {
        Agent::builder()
            .name("cap-agent")
            .model("mock/server")
            .with_default_tools()
            .with_tool(std::sync::Arc::new(SlowTool))
            .with_policy(std::sync::Arc::new(agentos::policies::AllowAll))
            .auto_approve_all()
            .with_session_store(store)
            .with_provider(std::sync::Arc::new(turns))
            .build()
            .expect("agent")
    })
    .await;

    let client = http_client();
    let mut executions = Vec::new();
    for _ in 0..65 {
        let session = authed_create_session(&client, &base).await;
        executions.push(authed_start_execution(&client, &base, &session, "park").await);
    }

    let mut ws = connect_ws(&base).await;
    let _hello = next_text(&mut ws).await;

    let mut outcomes: Vec<(String, String)> = Vec::new();
    for (index, execution_id) in executions.iter().enumerate() {
        let request_id = format!("sub-{index}");
        send_json(
            &mut ws,
            serde_json::json!({
                "type": "execution.subscribe",
                "requestId": request_id,
                "payload": {"executionId": execution_id, "lastSeq": 0},
            }),
        )
        .await;
        // Read frames until the frame answering THIS request arrives
        // (live event frames from other scopes interleave; skip them).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut answered: Option<serde_json::Value> = None;
        while answered.is_none() {
            assert!(tokio::time::Instant::now() < deadline, "frame deadline");
            let frame = next_text(&mut ws).await;
            let kind = frame["type"].as_str().unwrap_or_default();
            if matches!(kind, "subscribed" | "error")
                && frame["requestId"].as_str() == Some(request_id.as_str())
            {
                answered = Some(frame);
            }
        }
        let answered = answered.unwrap();
        outcomes.push((
            answered["type"].to_string().trim_matches('"').to_owned(),
            answered["code"].as_str().unwrap_or_default().to_owned(),
        ));
    }

    for (index, (kind, code)) in outcomes.iter().enumerate() {
        if index < 64 {
            assert_eq!(kind, "subscribed", "scope {index}: {outcomes:?}");
        } else {
            assert_eq!(kind, "error", "scope {index}: {outcomes:?}");
            assert_eq!(code, "subscription_limit", "scope {index}: {outcomes:?}");
        }
    }
}
