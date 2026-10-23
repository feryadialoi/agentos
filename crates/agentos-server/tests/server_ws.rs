//! Streaming-transport tests: the OpenAPI contract artifact and the
//! WebSocket protocol (the SSE surface is covered by server_mode.rs).

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use agentos::MockTurn;
use agentos::prelude::*;
use agentos_server::{ServerConfig, ServerSettings, ServerState, routes};

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("README.md"), "ws-test").expect("readme");
    dir
}

async fn spawn() -> (String, tempfile::TempDir, std::sync::Arc<ServerState>) {
    let dir = workspace();
    let path = dir.path().join(".agentos").join("sessions.sqlite3");
    let store: std::sync::Arc<dyn agentos::session::SessionStore> = std::sync::Arc::new(
        agentos::session::sqlite::SqliteSessionStore::open(&path)
            .await
            .expect("store"),
    );

    let mut builder = Agent::builder()
        .name("ws-agent")
        .model("mock/server")
        .workspace(dir.path())
        .with_default_tools()
        .with_policy(std::sync::Arc::new(agentos::policies::AllowAll))
        .with_session_store(store.clone());
    builder = builder.with_mock_provider(vec![MockTurn::Text("ws replay answer".to_owned())]);
    let agent = builder.build().expect("agent");

    let settings = ServerSettings {
        api_key: Some("wk-test-token".to_owned()),
        ..ServerSettings::default()
    };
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
        "/api/v1/ws",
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
    loop {
        assert!(tokio::time::Instant::now() < deadline, "run must finish");
        let status: serde_json::Value = client
            .get(format!("{http}/api/v1/executions/{execution_id}"))
            .header("authorization", "Bearer wk-test-token")
            .send()
            .await
            .expect("status")
            .json()
            .await
            .expect("json");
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
