//! Read-only identity HTTP surface (v0.12): metadata, the avatar with
//! caching headers, neutral fallback for invalid packages, no filesystem
//! leakage, and the guarantee that identity failure cannot block
//! workflow (session) startup.

use std::path::Path;
use std::sync::Arc;

use agentos::session::memory::MemoryStore;
use agentos_server::{ServerConfig, ServerSettings, ServerState, routes};

/// Minimal, valid 1x1 PNG (real magic bytes; the loader sniffs them).
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

/// Valid SOUL.md frontmatter matching the schema the crate accepts.
const VALID_YAML: &str = r##"schemaVersion: 1
id: test-persona
name: Test Persona
displayName: Tester
role: test companion

appearance:
  avatar: avatar.png
  altText: A test avatar.
  primaryColor: "#111111"
  accentColor: "#222222"

personality:
  traits:
    - factual
  energy: measured
  warmth: warm
  humor: none
  formality: conversational
  confidenceStyle: explicit

communication:
  answerFirst: true
  preferPlainLanguage: true
  explainConsequencesBeforeActions: true
  distinguishFactsFromAssumptions: true
  acknowledgeUncertainty: true
  avoid:
    - false certainty

behavior:
  onApproval:
    stateExactAction: true
    stateConsequence: true
    stateRejectionOutcome: true
    requireExplicitChoice: true

boundaries:
  neverClaimSentience: true
  neverClaimUnperformedActions: true
  neverHideOperationalFailures: true
  neverChangeAuthorizationMeaning: true
  neverExposeSecrets: true

channels:
  discord:
    displayName: Tester
    username: Tester • AgentOS
    status: Testing
    useEmbeds: true
    useButtons: true
    useThreads: true
    maximumDetail: concise
"##;

/// Writes a complete, valid package to `root`.
fn write_package(root: &Path, id: &str, yaml: &str, avatar: Option<&[u8]>) -> std::path::PathBuf {
    let dir = root.join("identities").join(id);
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(dir.join("SOUL.md"), format!("---\n{yaml}---\n\n# Body\n")).expect("soul");
    if let Some(bytes) = avatar {
        std::fs::write(dir.join("avatar.png"), bytes).expect("avatar");
    }
    dir
}

async fn spawn_with_identity(identity_package: Option<std::path::PathBuf>) -> String {
    let dir = tempfile::tempdir().expect("tmp").keep(); // lives for the process; tests are short
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(&dir)
        .model("mock/text")
        .with_mock_provider(vec![])
        .build()
        .expect("agent");
    let store = Arc::new(MemoryStore::new());
    let db_path = dir.join("executions.sqlite3");
    let mut config =
        ServerConfig::new(agent, store, db_path, ServerSettings::default(), Vec::new());
    if identity_package.is_some() {
        config = config.with_identity_package(identity_package.expect("checked"));
    }
    let state = ServerState::start(config).await.expect("server state");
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

#[tokio::test]
async fn identity_metadata_reports_active_identity() {
    let dir = tempfile::tempdir().expect("tmp");
    let package = write_package(dir.path(), "me", VALID_YAML, Some(TINY_PNG));
    let url = spawn_with_identity(Some(package)).await;

    let identity: serde_json::Value = reqwest::get(format!("{url}/api/v1/identity"))
        .await
        .expect("metadata")
        .json()
        .await
        .expect("json");
    assert_eq!(identity["id"], "test-persona");
    assert_eq!(identity["displayName"], "Tester");
    assert_eq!(identity["schemaVersion"], 1);
    assert_eq!(identity["status"], "active");
    assert_eq!(
        identity["version"].as_str().unwrap().starts_with("sha256:"),
        true
    );
    assert_eq!(
        identity["appearance"]["avatarUrl"],
        "/api/v1/identity/avatar"
    );
    assert_eq!(identity["appearance"]["primaryColor"], "#111111");
    assert_eq!(identity["channels"]["discord"]["displayName"], "Tester");
    assert_eq!(identity["channels"]["discord"]["useEmbeds"], true);
    // No diagnostics on a healthy load.
    assert_eq!(
        identity["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .len(),
        0
    );
    // Nothing about the filesystem or the raw document is echoed.
    let body = serde_json::to_string(&identity).expect("text");
    assert!(!body.contains("SOUL.md"), "raw doc leaked: {body}");
    assert!(!body.contains("frontmatter"), "frontmatter leaked: {body}");
    for leaked in ["/api/v1/identity/SOUL", "package_dir", ".md"] {
        assert!(!body.contains(leaked), "path fragment {leaked} leaked");
    }
    drop(dir);
}

#[tokio::test]
async fn avatar_serves_bytes_with_caching_headers_and_etag_revalidation() {
    let dir = tempfile::tempdir().expect("tmp");
    let package = write_package(dir.path(), "me", VALID_YAML, Some(TINY_PNG));
    let url = spawn_with_identity(Some(package)).await;

    let response = reqwest::get(format!("{url}/api/v1/identity/avatar"))
        .await
        .expect("avatar");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .expect("content type"),
        "image/png"
    );
    let cache = response
        .headers()
        .get("cache-control")
        .expect("cache control")
        .to_str()
        .expect("text")
        .to_string();
    assert!(cache.contains("max-age="), "{cache}");
    let etag = response
        .headers()
        .get("etag")
        .expect("etag")
        .to_str()
        .expect("text")
        .to_string();
    let body = response.bytes().await.expect("bytes");
    assert_eq!(body.as_ref(), TINY_PNG, "byte-exact avatar");

    // Conditional request revalidates against the same ETag -> 304.
    let client = reqwest::Client::new();
    let revalidation = client
        .get(format!("{url}/api/v1/identity/avatar"))
        .header("if-none-match", &etag)
        .send()
        .await
        .expect("revalidation");
    assert_eq!(revalidation.status(), 304);
    drop(dir);
}

#[tokio::test]
async fn missing_avatar_falls_back_neutral_without_path_leakage() {
    let dir = tempfile::tempdir().expect("tmp");
    // A package whose avatar file is missing: whole package is refused.
    let broken = write_package(dir.path(), "broken", VALID_YAML, None);
    let url = spawn_with_identity(Some(broken)).await;

    let identity: serde_json::Value = reqwest::get(format!("{url}/api/v1/identity"))
        .await
        .expect("metadata")
        .json()
        .await
        .expect("json");
    assert_eq!(identity["status"], "fallback", "{identity}");
    assert_eq!(identity["id"], "neutral");
    let diagnostics = identity["diagnostics"].as_array().expect("diagnostics");
    assert!(
        diagnostics
            .iter()
            .any(|d| d["code"] == "identity.avatar_missing"),
        "the avatar failure must be reported: {identity}"
    );
    // The neutral identity has no avatar asset: 404, no path detail.
    let response = reqwest::get(format!("{url}/api/v1/identity/avatar"))
        .await
        .expect("avatar");
    assert_eq!(response.status(), 404);
    let body = response.text().await.expect("text");
    assert!(
        !body.contains(dir.path().to_str().expect("utf8")),
        "filesystem path leaked in error body: {body}"
    );
}

#[tokio::test]
async fn workflow_startup_survives_invalid_identity() {
    let dir = tempfile::tempdir().expect("tmp");
    let broken = write_package(dir.path(), "broken", "this file is not a package", None);
    let url = spawn_with_identity(Some(broken)).await;

    // Identity is broken, yet the operational surface is completely normal.
    let client = reqwest::Client::new();
    let session: serde_json::Value = client
        .post(format!("{url}/api/v1/sessions"))
        .json(&serde_json::json!({ "title": "works" }))
        .send()
        .await
        .expect("session")
        .json()
        .await
        .expect("json");
    assert_eq!(session["title"], "works");
    let identity: serde_json::Value = reqwest::get(format!("{url}/api/v1/identity"))
        .await
        .expect("metadata")
        .json()
        .await
        .expect("json");
    assert_eq!(identity["status"], "fallback");
}

#[tokio::test]
async fn unconfigured_identity_is_explicit_in_metadata() {
    let url = spawn_with_identity(None).await;
    let identity: serde_json::Value = reqwest::get(format!("{url}/api/v1/identity"))
        .await
        .expect("metadata")
        .json()
        .await
        .expect("json");
    assert_eq!(identity["status"], "fallback");
    assert_eq!(identity["diagnostics"][0]["code"], "identity.unconfigured");
}

#[tokio::test]
async fn legacy_surface_mirrors_the_identity_contract() {
    let dir = tempfile::tempdir().expect("tmp");
    let package = write_package(dir.path(), "me", VALID_YAML, Some(TINY_PNG));
    let url = spawn_with_identity(Some(package)).await;
    let identity: serde_json::Value = reqwest::get(format!("{url}/v1/identity"))
        .await
        .expect("metadata")
        .json()
        .await
        .expect("json");
    assert_eq!(identity["id"], "test-persona");
    assert_eq!(identity["appearance"]["avatarUrl"], "/v1/identity/avatar");
    let response = reqwest::get(format!("{url}/v1/identity/avatar"))
        .await
        .expect("avatar");
    assert_eq!(response.status(), 200);
}
