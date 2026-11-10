//! `MemoryOsMemory` against a stub HTTP server that checks the requests
//! and answers in the MemoryOS REST shapes (docs/openapi.yaml there).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos_memory::{
    Memory, MemoryOsConfig, MemoryOsMemory, MemoryScope, NewFact, Recalled, Turn,
};
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

const ALICE_FACT: &str = "01a1c59c-ff14-77cb-9e91-2b2bd5758796";
const BOB_FACT: &str = "01a1c59c-ff14-77cb-9e91-2b2bd5758797";

#[derive(Default)]
struct Seen {
    bodies: Vec<(String, Value)>,
}

type Shared = Arc<Mutex<Seen>>;

async fn serve() -> (String, Shared) {
    let seen: Shared = Arc::default();
    let app = Router::new()
        .route("/readyz", get(|| async { "ok" }))
        .route(
            "/v1/commits",
            post(
                |State(seen): State<Shared>, Json(body): Json<Value>| async move {
                    seen.lock()
                        .unwrap()
                        .bodies
                        .push(("commit".into(), body.clone()));
                    let facts: Vec<Value> = body["facts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|_| json!({ "id": ALICE_FACT, "status": "quarantined" }))
                        .collect();
                    Json(json!({ "episode_id": BOB_FACT, "facts": facts, "redacted": false }))
                },
            ),
        )
        .route(
            "/v1/recall",
            post(
                |State(seen): State<Shared>, Json(body): Json<Value>| async move {
                    seen.lock()
                        .unwrap()
                        .bodies
                        .push(("recall".into(), body.clone()));
                    if body["query"] == "slow" {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                    Json(json!({ "facts": [{ "score": 0.03, "fact": {
                        "id": ALICE_FACT, "scope": body["scopes"][0], "predicate": "prefers",
                        "statement": "Alice prefers tea", "status": "active"
                    }}]}))
                },
            ),
        )
        .route(
            "/v1/facts/{id}",
            get(|Path(id): Path<String>| async move {
                let owner = if id == ALICE_FACT { "alice" } else { "bob" };
                Json(json!({
                    "id": id, "scope": format!("agent:agentos.app.{owner}.guild"),
                    "predicate": "prefers", "statement": "x", "status": "active"
                }))
            }),
        )
        .route(
            "/v1/facts/{id}/invalidate",
            post(
                |State(seen): State<Shared>, Path(id): Path<String>| async move {
                    seen.lock()
                        .unwrap()
                        .bodies
                        .push(("invalidate".into(), json!(id)));
                    Json(json!({ "id": id }))
                },
            ),
        )
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), seen)
}

fn alice() -> MemoryScope {
    MemoryScope {
        installation_id: "app".into(),
        principal_id: "alice".into(),
        guild_id: Some("guild".into()),
    }
}

async fn connect(url: String) -> MemoryOsMemory {
    MemoryOsMemory::connect(MemoryOsConfig {
        url,
        api_key: "key".into(),
        scope: "agent:agentos".into(),
        timeout: Duration::from_millis(500),
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn maps_scope_commits_recalls_and_reports_quarantine() {
    let (url, seen) = serve().await;
    let memory = connect(url).await;
    assert_eq!(
        memory.scope_for(&alice()).unwrap(),
        "agent:agentos.app.alice.guild"
    );

    memory
        .record(
            &alice(),
            &Turn {
                id: "m1".into(),
                session_id: "s".into(),
                channel_id: "c".into(),
                thread_id: None,
                author_id: "alice".into(),
                role: "user".into(),
                content: "hello".into(),
                reply_to_id: None,
                occurred_at_ms: 1,
            },
        )
        .await
        .unwrap();
    let saved = memory
        .remember(
            &alice(),
            &NewFact {
                subject: "alice".into(),
                kind: "Prefers Drink".into(),
                value: "Alice prefers tea".into(),
                importance: 0.5,
                expires_at_ms: Some(951_782_400_000),
                supersedes: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(saved.status, "quarantined");

    let found = memory.recall(&alice(), "tea", 5).await.unwrap();
    assert!(matches!(&found[..], [Recalled::Fact { value, .. }] if value == "Alice prefers tea"));

    let bodies = seen.lock().unwrap().bodies.clone();
    let record = &bodies[0].1;
    assert_eq!(record["scope"], "agent:agentos.app.alice.guild");
    assert_eq!(record["facts"], json!([]));
    assert_eq!(
        record["idempotency_key"],
        "agentos:turn:agent:agentos.app.alice.guild:m1"
    );
    let fact = &bodies[1].1["facts"][0];
    assert_eq!(fact["predicate"], "prefers_drink");
    assert_eq!(fact["expires_at"], "2000-02-29T00:00:00Z");
    assert_eq!(
        bodies[2].1["scopes"],
        json!(["agent:agentos.app.alice.guild"])
    );
}

#[tokio::test]
async fn forget_refuses_another_callers_fact() {
    let (url, seen) = serve().await;
    let memory = connect(url).await;
    assert!(!memory.forget(&alice(), BOB_FACT).await.unwrap());
    assert!(!memory.forget(&alice(), "not-a-uuid").await.unwrap());
    assert!(memory.forget(&alice(), ALICE_FACT).await.unwrap());
    let invalidated: Vec<Value> = seen
        .lock()
        .unwrap()
        .bodies
        .iter()
        .filter(|(kind, _)| kind == "invalidate")
        .map(|(_, body)| body.clone())
        .collect();
    assert_eq!(invalidated, vec![json!(ALICE_FACT)]);
}

#[tokio::test]
async fn slow_server_times_out_and_unreachable_server_fails_connect() {
    let (url, _) = serve().await;
    let memory = connect(url).await;
    assert!(memory.recall(&alice(), "slow", 5).await.is_err());

    let unreachable = MemoryOsMemory::connect(MemoryOsConfig {
        url: "http://127.0.0.1:9".into(),
        api_key: "key".into(),
        scope: "agent:agentos".into(),
        timeout: Duration::from_millis(500),
    })
    .await;
    assert!(unreachable.is_err());

    let bad_scope = MemoryOsMemory::connect(MemoryOsConfig {
        url: "http://127.0.0.1:9".into(),
        api_key: "key".into(),
        scope: "team:agentos".into(),
        timeout: Duration::from_millis(500),
    })
    .await;
    assert!(bad_scope.is_err());
}
