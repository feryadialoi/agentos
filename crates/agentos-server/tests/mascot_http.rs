//! `GET /api/v1/mascot`: the color Agent Studio shows the logo in
//! (specs/agentos-code.md R-032).

use std::path::Path;
use std::sync::Arc;

use agentos::session::memory::MemoryStore;
use agentos_server::{ServerConfig, ServerSettings, ServerState, routes};

async fn serve(root: Option<&Path>) -> String {
    let dir = tempfile::tempdir().expect("tmp").keep();
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(&dir)
        .model("mock/text")
        .with_mock_provider(vec![])
        .build()
        .expect("agent");
    let mut config = ServerConfig::new(
        agent,
        Arc::new(MemoryStore::new()),
        dir.join("executions.sqlite3"),
        ServerSettings::default(),
        Vec::new(),
    );
    if let Some(root) = root {
        config = config.with_config_root(root.to_owned());
    }
    let state = ServerState::start(config).await.expect("server state");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, routes::router(state))
            .await
            .expect("serve");
    });
    format!("http://{addr}/api/v1/mascot")
}

async fn color(url: &str) -> serde_json::Value {
    let response = reqwest::get(url).await.expect("mascot");
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.expect("json");
    body["color"].clone()
}

// spec: agentos-code.R-032
#[tokio::test]
async fn the_color_of_the_dragon_is_read_anew_each_time() {
    let root = tempfile::tempdir().expect("tmp");
    let file = root.path().join("agentos.jsonc");
    let url = serve(Some(root.path())).await;

    std::fs::write(&file, "{ // mine\n \"mascotColor\": \"obsidian\", }").expect("config");
    assert_eq!(color(&url).await, "obsidian");
    std::fs::write(&file, "{ \"mascotColor\": \"gold\" }").expect("config");
    assert_eq!(color(&url).await, "gold");
    // Half written: no color, and no error.
    std::fs::write(&file, "{ \"mascotColor\": ").expect("config");
    assert!(color(&url).await.is_null());
}

// spec: agentos-code.R-032
#[tokio::test]
async fn a_server_without_a_configuration_has_no_color() {
    assert!(color(&serve(None).await).await.is_null());
}
