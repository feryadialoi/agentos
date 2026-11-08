//! Gateway quiet hours over a real server (ADR 0038, "Quiet hours"): a
//! fake Discord REST records what is posted.
//!
//! Proven here: during an open quiet window a workflow completion is
//! held (the deliveries API counts and filters it as `held`) while a
//! workflow failure still posts at once; a server started on the same
//! store after the window (here: without quiet hours) folds the held row
//! into one digest, posts it, and the held row turns `digested`.
//! Window math, the classification table and the at-window-end release
//! with an injected clock are unit tests in `src/quiet_hours.rs` and
//! `src/outbox.rs`.

use std::path::Path;
use std::sync::Arc;

use agentos::MockTurn;
use agentos::session::memory::MemoryStore;
use agentos_server::quiet_hours::QuietHours;
use agentos_server::{GatewaySettings, ServerConfig, ServerSettings, ServerState, routes};
use serde_json::{Value, json};

type Posted = Arc<std::sync::Mutex<Vec<Value>>>;

async fn fake_rest(posted: Posted) -> String {
    let route = axum::routing::post(
        async move |axum::extract::Path(channel_id): axum::extract::Path<String>,
                    axum::Json(payload): axum::Json<Value>| {
            let mut posted = posted.lock().expect("posted");
            posted.push(json!({ "channel_id": channel_id, "payload": payload }));
            axum::Json(json!({ "id": format!("m-{}", posted.len()) }))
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

async fn spawn(db_path: &Path, quiet_hours: Option<QuietHours>) -> (String, Arc<ServerState>) {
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
                quiet_hours,
                ..Default::default()
            }),
        },
        ..Default::default()
    };
    let config = ServerConfig::new(
        agent,
        Arc::new(MemoryStore::new()),
        db_path.to_owned(),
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

fn publish(state: &ServerState, workflow: &str, phase: agentos_team::WorkflowPhase) {
    state.workflows.bus.publish(
        1,
        agentos_team::WorkflowEvent::WorkflowTerminal {
            workflow_id: agentos_team::WorkflowId(workflow.to_owned()),
            phase,
            detail: format!("{workflow} finished"),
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

/// Polls until a row whose summary contains `needle` reaches `state`.
async fn wait_for(server: &str, needle: &str, state: &str) -> Value {
    for _ in 0..200 {
        let page = deliveries(server, "").await;
        let row = page["items"].as_array().and_then(|items| {
            items
                .iter()
                .find(|row| {
                    row["summary"]
                        .as_str()
                        .is_some_and(|summary| summary.contains(needle))
                })
                .cloned()
        });
        if let Some(row) = row.filter(|row| row["state"] == state) {
            return row;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("no {state} delivery for {needle}");
}

/// A two-hour window (UTC) centred on the current minute, so the test
/// runs inside quiet hours whatever the wall clock says.
fn window_around_now() -> QuietHours {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let minute = ((now / 60) % 1_440) as u16;
    QuietHours::new((minute + 1_440 - 60) % 1_440, (minute + 60) % 1_440, 0)
}

/// One test: the REST stand-in is injected through a process-global
/// env var.
#[tokio::test]
async fn completions_are_held_in_quiet_hours_and_digested_after_restart() {
    let posted: Posted = Arc::default();
    let rest = fake_rest(posted.clone()).await;
    // SAFETY: set before the servers read it; this binary runs one test.
    unsafe { std::env::set_var("AGENTOS_DISCORD_API_URL", &rest) };
    let store_dir = tempfile::tempdir().expect("store dir");
    let db_path = store_dir.path().join("executions.sqlite3");

    let (quiet_server, quiet_state) = spawn(&db_path, Some(window_around_now())).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // A completion is held; a failure bypasses quiet hours.
    publish(
        &quiet_state,
        "wf-done",
        agentos_team::WorkflowPhase::Completed,
    );
    publish(
        &quiet_state,
        "wf-broken",
        agentos_team::WorkflowPhase::Failed,
    );
    let failure = wait_for(&quiet_server, "wf-broken", "delivered").await;
    assert_eq!(failure["severity"], "failure");
    let held = wait_for(&quiet_server, "wf-done", "held").await;
    assert_eq!(held["kind"], "attention");
    assert_eq!(held["severity"], "information");
    assert!(held["digestId"].is_null());

    let page = deliveries(&quiet_server, "?state=held").await;
    assert_eq!(page["counts"]["held"], 1);
    assert_eq!(page["counts"]["delivered"], 1);
    assert_eq!(page["counts"]["digested"], 0);
    assert_eq!(page["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(page["items"][0]["id"], held["id"]);
    {
        let posted = posted.lock().expect("posted");
        assert_eq!(posted.len(), 1, "only the failure was posted: {posted:?}");
    }

    // A server started after the window (quiet hours now off) sends the
    // held row as a digest on its first worker pass.
    let (server, _state) = spawn(&db_path, None).await;
    let digest = wait_for(&server, "Overnight digest", "delivered").await;
    assert_eq!(digest["kind"], "digest");
    assert_eq!(digest["channelId"], "chan-notify");
    let folded = wait_for(&server, "wf-done", "digested").await;
    assert_eq!(folded["id"], held["id"]);
    assert_eq!(folded["digestId"], digest["id"]);
    let page = deliveries(&server, "").await;
    assert_eq!(page["counts"]["held"], 0);
    assert_eq!(page["counts"]["digested"], 1);

    let posted = posted.lock().expect("posted");
    assert_eq!(posted.len(), 2);
    // Embed or plain text depends on the identity; both carry the lines.
    let rendered = posted[1]["payload"].to_string();
    assert!(rendered.contains("Overnight digest"), "{rendered}");
    assert!(rendered.contains("wf-done"), "{rendered}");
    assert!(!rendered.contains("wf-broken"), "{rendered}");
}
