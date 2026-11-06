//! Readiness reports a session store that stopped answering: every execution
//! needs the store, so a 200 here would tell a load balancer or an operator
//! that the server can take work when it cannot.

use std::sync::Arc;

#[tokio::test(flavor = "multi_thread")]
async fn readiness_flips_when_the_session_store_is_gone() {
    let dir = tempfile::tempdir().expect("workspace");
    let store = agentos::session::sqlite::SqliteSessionStore::open(&dir.path().join("sessions.db"))
        .await
        .expect("store");
    let pool = store.pool().clone();

    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(dir.path())
        .model("mock/text")
        .with_mock_provider(vec![agentos::MockTurn::Text("unused".into())])
        .build()
        .expect("agent");
    let config = agentos_server::ServerConfig::new(
        agent,
        Arc::new(store),
        dir.path().join("executions.sqlite3"),
        agentos_server::ServerSettings::default(),
        Vec::new(),
    );
    let state = agentos_server::ServerState::start(config)
        .await
        .expect("server state");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!(
        "http://{}/health/ready",
        listener.local_addr().expect("addr")
    );
    let app = agentos_server::routes::router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let ready = reqwest::get(&url).await.expect("get");
    assert_eq!(ready.status(), 200);

    pool.close().await;

    let down = reqwest::get(&url).await.expect("get");
    assert_eq!(down.status(), 503);
    let body: serde_json::Value = down.json().await.expect("json");
    assert_eq!(body["status"], "session_store_unavailable");
}
