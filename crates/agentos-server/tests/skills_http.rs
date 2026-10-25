//! Read-only Skills HTTP surface (v0.11): discovery over the configured
//! roots, invalid-candidate reporting, and full-skill detail. The server
//! must reflect exactly what the agent runtime would discover.

use std::path::Path;
use std::sync::Arc;

use agentos::session::memory::MemoryStore;
use agentos_server::{ServerConfig, ServerSettings, ServerState, routes};

async fn spawn_with_roots(root: &Path, roots: Vec<(String, std::path::PathBuf)>) -> String {
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root)
        .model("mock/text")
        .with_mock_provider(vec![])
        .build()
        .expect("agent");
    let store = Arc::new(MemoryStore::new());
    let db_path = root.join("executions.sqlite3");
    let state = ServerState::start(
        ServerConfig::new(agent, store, db_path, ServerSettings::default(), Vec::new())
            .with_skill_roots(roots),
    )
    .await
    .expect("server state");
    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    format!("http://{addr}")
}

fn write_skill(dir: &Path, name: &str, description: &str, body: &str) {
    let skill_dir = dir.join(name);
    std::fs::create_dir_all(&skill_dir).expect("skill dir");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n"),
    )
    .expect("skill md");
}

#[tokio::test]
async fn skills_list_and_detail_reflect_roots() {
    let dir = tempfile::tempdir().expect("tmp");
    let workspace_root = dir.path().join("ws");
    let skills_root = workspace_root.join(".agents").join("skills");
    std::fs::create_dir_all(&skills_root).expect("skills root");
    write_skill(
        &skills_root,
        "release-notes",
        "Write release notes from merged commits",
        "# Release notes\n\nStep by step instructions.",
    );
    // An invalid candidate: missing frontmatter. It must be reported,
    // not silently dropped.
    let broken_dir = skills_root.join("broken");
    std::fs::create_dir_all(&broken_dir).expect("broken dir");
    std::fs::write(broken_dir.join("SKILL.md"), "no frontmatter here").expect("broken md");

    let url = spawn_with_roots(
        dir.path(),
        vec![("workspace".to_owned(), skills_root.clone())],
    )
    .await;

    let list: serde_json::Value = reqwest::get(format!("{url}/api/v1/skills"))
        .await
        .expect("list")
        .json()
        .await
        .expect("json");
    let skills = list["skills"].as_array().expect("skills array");
    assert_eq!(skills.len(), 1, "{list}");
    assert_eq!(skills[0]["name"], "release-notes");
    assert_eq!(skills[0]["source"], "workspace");
    assert!(
        skills[0]["description"]
            .as_str()
            .unwrap_or_default()
            .contains("release notes")
    );
    let invalid = list["invalid"].as_array().expect("invalid array");
    assert_eq!(invalid.len(), 1, "broken skill reported: {list}");
    assert!(
        invalid[0]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("frontmatter")
    );

    // Detail: metadata plus the body.
    let detail: serde_json::Value = reqwest::get(format!("{url}/api/v1/skills/release-notes"))
        .await
        .expect("detail")
        .json()
        .await
        .expect("json");
    assert_eq!(detail["name"], "release-notes");
    assert!(
        detail["body"]
            .as_str()
            .unwrap_or_default()
            .contains("Step by step"),
        "{detail}"
    );

    // Unknown skill: 404 with the standard error shape.
    let missing = reqwest::get(format!("{url}/api/v1/skills/ghost"))
        .await
        .expect("missing");
    assert_eq!(missing.status(), 404);
    let body: serde_json::Value = missing.json().await.expect("json");
    assert_eq!(body["error"]["code"], "not_found", "{body}");
}

#[tokio::test]
async fn skills_list_with_no_roots_is_empty_not_error() {
    let dir = tempfile::tempdir().expect("tmp");
    let url = spawn_with_roots(dir.path(), Vec::new()).await;
    let response = reqwest::get(format!("{url}/api/v1/skills"))
        .await
        .expect("list");
    assert_eq!(response.status(), 200);
    let list: serde_json::Value = response.json().await.expect("json");
    assert_eq!(list["skills"].as_array().expect("skills").len(), 0);
    assert_eq!(list["invalid"].as_array().expect("invalid").len(), 0);
}
