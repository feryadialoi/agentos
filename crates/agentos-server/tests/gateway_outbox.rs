//! Gateway outbound queue (ADR 0038) over a real server: a fake Discord
//! REST stands in for the platform (switchable between accepting and
//! refusing with a permanent 400), and the delivery endpoints drive the
//! dead-letter actions.
//!
//! Proven here: a notifier attention card is delivered through the
//! outbox; a permanent rejection goes `dead` after one attempt; the
//! retry endpoint revives a dead row and the worker delivers it; retry
//! and delete refuse rows that are not dead (409); unknown ids are 404.
//! Backoff, rate-limit and attempt-cap behavior is covered by the unit
//! tests in `src/outbox.rs` with a fake adapter.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agentos::MockTurn;
use agentos::session::memory::MemoryStore;
use agentos_server::{GatewaySettings, ServerConfig, ServerSettings, ServerState, routes};
use serde_json::{Value, json};

type Posted = Arc<std::sync::Mutex<Vec<Value>>>;

/// Fake Discord REST: message create answers 200 with an id, or 400
/// while `refuse` is set.
async fn fake_rest(posted: Posted, refuse: Arc<AtomicBool>) -> String {
    let route = axum::routing::post(
        async move |axum::extract::Path(channel_id): axum::extract::Path<String>,
                    axum::Json(payload): axum::Json<Value>| {
            if refuse.load(Ordering::SeqCst) {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(json!({ "message": "Invalid Form Body", "code": 50035 })),
                );
            }
            let mut posted = posted.lock().expect("posted");
            posted.push(json!({ "channel_id": channel_id, "payload": payload }));
            (
                axum::http::StatusCode::OK,
                axum::Json(json!({ "id": format!("m-{}", posted.len()) })),
            )
        },
    );
    let router = axum::Router::new().route("/channels/{channel_id}/messages", route);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });
    format!("http://{addr}")
}

async fn spawn() -> (String, Arc<ServerState>) {
    let root = tempfile::tempdir().expect("workspace dir");
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root.path())
        .model("mock/text")
        .with_mock_provider(vec![MockTurn::Text("unused".into())])
        .build()
        .expect("agent");
    let settings = ServerSettings {
        gateway: GatewaySettings {
            discord: Some(agentos_server::DiscordGatewaySettings {
                application_id: Some("app-1".into()),
                notify_channel: Some("chan-notify".into()),
                ..Default::default()
            }),
        },
        ..Default::default()
    };
    let db_path = root.path().join(".agentos").join("executions.sqlite3");
    let config = ServerConfig::new(
        agent,
        Arc::new(MemoryStore::new()),
        db_path,
        settings,
        Vec::new(),
    );
    let state = ServerState::start(config).await.expect("server state");
    let app = routes::router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    std::mem::forget(root);
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (base, state)
}

fn publish_failure(state: &ServerState, workflow: &str) {
    state.workflows.bus.publish(
        1,
        agentos_team::WorkflowEvent::WorkflowTerminal {
            workflow_id: agentos_team::WorkflowId(workflow.to_owned()),
            phase: agentos_team::WorkflowPhase::Failed,
            detail: "task t1 failed".into(),
        },
    );
}

async fn deliveries(server: &str, query: &str) -> Value {
    reqwest::get(format!("{server}/api/v1/gateway/deliveries{query}"))
        .await
        .expect("list")
        .json()
        .await
        .expect("json")
}

/// Polls until a row for `workflow` reaches `state` (bounded).
async fn wait_for(server: &str, workflow: &str, state: &str) -> Value {
    for _ in 0..200 {
        let page = deliveries(server, "").await;
        let row = page["items"].as_array().and_then(|items| {
            items
                .iter()
                .find(|row| {
                    row["summary"]
                        .as_str()
                        .is_some_and(|summary| summary.contains(workflow))
                })
                .cloned()
        });
        if let Some(row) = row.filter(|row| row["state"] == state) {
            return row;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("no {state} delivery for {workflow}");
}

async fn post_retry(server: &str, id: &Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .post(format!("{server}/api/v1/gateway/deliveries/{id}/retry"))
        .send()
        .await
        .expect("retry");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

async fn delete(server: &str, id: &Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .delete(format!("{server}/api/v1/gateway/deliveries/{id}"))
        .send()
        .await
        .expect("delete");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// One test: the REST stand-in is injected through a process-global
/// env var, so the whole flow runs on one server.
#[tokio::test]
async fn attention_cards_flow_through_the_outbox_and_dead_letters_are_managed() {
    let posted: Posted = Arc::default();
    let refuse = Arc::new(AtomicBool::new(false));
    let rest = fake_rest(posted.clone(), refuse.clone()).await;
    // SAFETY: set before the server reads it; this binary runs one test.
    unsafe { std::env::set_var("AGENTOS_DISCORD_API_URL", &rest) };
    let (server, state) = spawn().await;
    // The notifier subscribes on its own task; let it attach.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // 1. A notifier card is queued, then delivered by the worker.
    publish_failure(&state, "wf-delivered");
    let delivered = wait_for(&server, "wf-delivered", "delivered").await;
    assert_eq!(delivered["kind"], "attention");
    assert_eq!(delivered["severity"], "failure");
    assert_eq!(delivered["channelId"], "chan-notify");
    assert_eq!(delivered["attempts"], 1);
    assert_eq!(delivered["providerMessageId"], "m-1");
    {
        let posted = posted.lock().expect("posted");
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0]["channel_id"], "chan-notify");
    }

    // 2. A permanent rejection goes dead after one attempt.
    refuse.store(true, Ordering::SeqCst);
    publish_failure(&state, "wf-refused");
    let dead = wait_for(&server, "wf-refused", "dead").await;
    assert_eq!(dead["attempts"], 1);
    assert!(
        dead["lastError"]
            .as_str()
            .is_some_and(|error| error.contains("400")),
        "the platform status is kept: {dead}"
    );
    let page = deliveries(&server, "?state=dead").await;
    assert_eq!(page["counts"]["dead"], 1);
    assert_eq!(page["counts"]["delivered"], 1);
    assert_eq!(page["counts"]["pending"], 0);
    assert_eq!(page["items"].as_array().map(Vec::len), Some(1));

    // 3. Retry and delete refuse a row that is not dead.
    let (status, body) = post_retry(&server, &delivered["id"]).await;
    assert_eq!(status, 409);
    assert_eq!(body["error"]["code"], "delivery_not_dead");
    let (status, body) = delete(&server, &delivered["id"]).await;
    assert_eq!(status, 409);
    assert_eq!(body["error"]["code"], "delivery_not_dead");
    let (status, _) = post_retry(&server, &json!(999_999)).await;
    assert_eq!(status, 404);
    let (status, body) = delete(&server, &json!("nope")).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["code"], "bad_request");
    let response = reqwest::get(format!("{server}/api/v1/gateway/deliveries?state=lost"))
        .await
        .expect("list");
    assert_eq!(response.status().as_u16(), 400);

    // 4. Once the platform accepts again, retry revives and delivers it.
    refuse.store(false, Ordering::SeqCst);
    let (status, revived) = post_retry(&server, &dead["id"]).await;
    assert_eq!(status, 200, "{revived}");
    assert_eq!(revived["attempts"], 0);
    let redelivered = wait_for(&server, "wf-refused", "delivered").await;
    assert_eq!(redelivered["id"], dead["id"]);
    assert_eq!(redelivered["attempts"], 1);
    assert!(redelivered["lastError"].is_null());
    assert_eq!(posted.lock().expect("posted").len(), 2);

    // 5. A dead row can be deleted, once.
    refuse.store(true, Ordering::SeqCst);
    publish_failure(&state, "wf-deleted");
    let doomed = wait_for(&server, "wf-deleted", "dead").await;
    let (status, body) = delete(&server, &doomed["id"]).await;
    assert_eq!(status, 200);
    assert_eq!(body["deleted"], true);
    let (status, _) = delete(&server, &doomed["id"]).await;
    assert_eq!(status, 404);
}
