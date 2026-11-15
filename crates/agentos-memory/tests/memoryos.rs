//! `MemoryOsMemory` against a stub HTTP server that checks the requests
//! and answers in the MemoryOS REST shapes (docs/openapi.yaml there).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos_memory::{
    GuardConfig, GuardedMemory, Memory, MemoryError, MemoryOsConfig, MemoryOsMemory, MemoryScope,
    NewFact, Recalled, Turn,
};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

const ALICE_FACT: &str = "01a1c59c-ff14-77cb-9e91-2b2bd5758796";
const BOB_FACT: &str = "01a1c59c-ff14-77cb-9e91-2b2bd5758797";
const LEGACY_MEMBER_FACT: &str = "01a1c59c-ff14-77cb-9e91-2b2bd5758798";
const LEGACY_OWNER_FACT: &str = "01a1c59c-ff14-77cb-9e91-2b2bd5758799";

const ALICE_SCOPE: &str = "agent:agentos.app.member.guild.alice";
const LEGACY_MEMBER_SCOPE: &str = "agent:agentos.app.member.guild";

#[derive(Default)]
struct Seen {
    bodies: Vec<(String, Value)>,
}

type Shared = Arc<Mutex<Seen>>;

fn fact_scope(id: &str) -> &'static str {
    match id {
        ALICE_FACT => ALICE_SCOPE,
        BOB_FACT => "agent:agentos.app.member.guild.bob",
        LEGACY_MEMBER_FACT => LEGACY_MEMBER_SCOPE,
        _ => "agent:agentos.app.owner.guild",
    }
}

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
                    match body["query"].as_str().unwrap_or_default() {
                        "slow" => tokio::time::sleep(Duration::from_secs(5)).await,
                        "401" => return StatusCode::UNAUTHORIZED.into_response(),
                        "429" => {
                            return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "7")])
                                .into_response();
                        }
                        "503" => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        _ => {}
                    }
                    // A misbehaving server: also returns another user's
                    // fact and an inactive one. The client must drop both.
                    Json(json!({ "facts": [
                        { "score": 0.03, "fact": {
                            "id": ALICE_FACT, "scope": body["scopes"][0], "predicate": "prefers",
                            "statement": "Alice prefers tea", "status": "active" }},
                        { "score": 0.02, "fact": {
                            "id": LEGACY_MEMBER_FACT, "scope": body["scopes"][1],
                            "predicate": "uses", "statement": "The team uses kamal",
                            "status": "active" }},
                        { "score": 0.02, "fact": {
                            "id": BOB_FACT, "scope": fact_scope(BOB_FACT), "predicate": "prefers",
                            "statement": "Bob prefers coffee", "status": "active" }},
                        { "score": 0.01, "fact": {
                            "id": ALICE_FACT, "scope": body["scopes"][0], "predicate": "prefers",
                            "statement": "Alice preferred milk", "status": "superseded" }}
                    ]}))
                    .into_response()
                },
            ),
        )
        .route(
            "/v1/facts/{id}",
            get(|Path(id): Path<String>| async move {
                Json(json!({
                    "id": id, "scope": fact_scope(&id),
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

fn caller(principal: &str, user: &str) -> MemoryScope {
    MemoryScope {
        installation_id: "app".into(),
        principal_id: principal.into(),
        guild_id: Some("guild".into()),
        user_id: user.into(),
        conversation: Some("channel".into()),
    }
}

fn alice() -> MemoryScope {
    caller("member", "alice")
}

fn client(url: String) -> MemoryOsMemory {
    MemoryOsMemory::new(MemoryOsConfig {
        url,
        api_key: "key".into(),
        scope: "agent:agentos".into(),
        timeout: Duration::from_millis(500),
    })
    .unwrap()
}

fn new_fact(supersedes: Option<&str>) -> NewFact {
    NewFact {
        subject: "alice".into(),
        kind: "Prefers Drink".into(),
        value: "Alice prefers tea".into(),
        importance: 0.5,
        expires_at_ms: Some(951_782_400_000),
        supersedes: supersedes.map(str::to_owned),
    }
}

fn kinds(seen: &Shared, kind: &str) -> Vec<Value> {
    seen.lock()
        .unwrap()
        .bodies
        .iter()
        .filter(|(k, _)| k == kind)
        .map(|(_, body)| body.clone())
        .collect()
}

#[test]
fn scope_strings_are_per_user_and_never_collide_with_legacy() {
    let memory = client("http://127.0.0.1:9".into());
    assert_eq!(memory.scope_for(&alice()).unwrap(), ALICE_SCOPE);
    assert_eq!(
        memory.legacy_scope_for(&alice()).unwrap(),
        LEGACY_MEMBER_SCOPE
    );
    let mut dm = alice();
    dm.guild_id = None;
    assert_eq!(
        memory.scope_for(&dm).unwrap(),
        "agent:agentos.app.member._.alice"
    );
    assert_eq!(
        memory.legacy_scope_for(&dm).unwrap(),
        "agent:agentos.app.member"
    );
    // A peer bot is its own user: bot B and bot C stay apart inside bot A.
    assert_ne!(
        memory.scope_for(&caller("peer", "bot-b")).unwrap(),
        memory.scope_for(&caller("peer", "bot-c")).unwrap()
    );
    assert!(memory.scope_for(&caller("member", "")).is_err());
}

#[tokio::test]
async fn writes_go_to_the_user_scope_and_recall_reads_both_scopes() {
    let (url, seen) = serve().await;
    let memory = client(url);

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
    let saved = memory.remember(&alice(), &new_fact(None)).await.unwrap();
    assert_eq!(saved.status, "quarantined");

    let found = memory.recall(&alice(), "tea", 5).await.unwrap();
    let values: Vec<&str> = found
        .iter()
        .map(|item| match item {
            Recalled::Fact { value, .. } => value.as_str(),
            Recalled::Message { content, .. } => content.as_str(),
        })
        .collect();
    assert_eq!(values, vec!["Alice prefers tea", "The team uses kamal"]);

    let commits = kinds(&seen, "commit");
    assert_eq!(commits[0]["scope"], ALICE_SCOPE);
    assert_eq!(commits[0]["facts"], json!([]));
    assert_eq!(
        commits[0]["idempotency_key"],
        format!("agentos:turn:{ALICE_SCOPE}:m1")
    );
    assert_eq!(commits[1]["scope"], ALICE_SCOPE);
    let fact = &commits[1]["facts"][0];
    assert_eq!(fact["predicate"], "prefers_drink");
    assert_eq!(fact["expires_at"], "2000-02-29T00:00:00Z");
    assert_eq!(
        kinds(&seen, "recall")[0]["scopes"],
        json!([ALICE_SCOPE, LEGACY_MEMBER_SCOPE])
    );
}

#[tokio::test]
async fn forget_and_supersede_refuse_facts_the_caller_does_not_own() {
    let (url, seen) = serve().await;
    let memory = client(url);
    assert!(!memory.forget(&alice(), BOB_FACT).await.unwrap());
    assert!(!memory.forget(&alice(), "not-a-uuid").await.unwrap());
    // Legacy facts have no user: a member may not change them.
    assert!(!memory.forget(&alice(), LEGACY_MEMBER_FACT).await.unwrap());
    assert!(memory.forget(&alice(), ALICE_FACT).await.unwrap());
    // The owner principal may.
    let owner = caller("owner", "olivia");
    assert!(memory.forget(&owner, LEGACY_OWNER_FACT).await.unwrap());
    assert_eq!(
        kinds(&seen, "invalidate"),
        vec![json!(ALICE_FACT), json!(LEGACY_OWNER_FACT)]
    );

    for refused in [BOB_FACT, LEGACY_MEMBER_FACT, "not-a-uuid"] {
        assert!(matches!(
            memory.remember(&alice(), &new_fact(Some(refused))).await,
            Err(MemoryError::UnknownFact(_))
        ));
    }
    assert!(kinds(&seen, "commit").is_empty());
    memory
        .remember(&alice(), &new_fact(Some(ALICE_FACT)))
        .await
        .unwrap();
    assert_eq!(
        kinds(&seen, "commit")[0]["facts"][0]["supersedes"],
        ALICE_FACT
    );
}

#[tokio::test]
async fn http_errors_are_classified() {
    let (url, _) = serve().await;
    let memory = client(url);
    assert!(matches!(
        memory.recall(&alice(), "401", 5).await,
        Err(MemoryError::Unauthorized(_))
    ));
    assert!(matches!(
        memory.recall(&alice(), "429", 5).await,
        Err(MemoryError::RateLimited {
            retry_after: Some(wait)
        }) if wait == Duration::from_secs(7)
    ));
    assert!(matches!(
        memory.recall(&alice(), "503", 5).await,
        Err(MemoryError::Unavailable(_))
    ));
    assert!(matches!(
        memory.recall(&alice(), "slow", 5).await,
        Err(MemoryError::Unavailable(_))
    ));
}

#[tokio::test]
async fn an_auth_error_pauses_memory_at_once_and_shows_in_health() {
    let (url, seen) = serve().await;
    let guarded = GuardedMemory::new(Arc::new(client(url)), GuardConfig::default());
    assert!(guarded.recall(&alice(), "401", 5).await.is_err());
    assert!(guarded.recall(&alice(), "tea", 5).await.is_err());
    assert_eq!(kinds(&seen, "recall").len(), 1);
    let health = guarded.health();
    assert_eq!(health.status, "paused");
    assert!(health.auth_error);
}

#[tokio::test]
async fn a_down_server_still_builds_and_reports_not_ready() {
    let unreachable = client("http://127.0.0.1:9".into());
    assert!(matches!(
        unreachable.ready().await,
        Err(MemoryError::Unavailable(_))
    ));
    let (url, _) = serve().await;
    assert!(client(url).ready().await.is_ok());

    let bad_scope = MemoryOsMemory::new(MemoryOsConfig {
        url: "http://127.0.0.1:9".into(),
        api_key: "key".into(),
        scope: "team:agentos".into(),
        timeout: Duration::from_millis(500),
    });
    assert!(bad_scope.is_err());
}
