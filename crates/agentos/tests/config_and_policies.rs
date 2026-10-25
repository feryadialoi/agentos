use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use agentos::config::Config;
use agentos::policies::{CachingApproval, Decision};
use agentos_core::permission::ApprovalHandler;
use agentos_core::prelude::*;

#[test]
fn config_loads_toml_and_parses_decisions() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("agentos.toml"),
        r#"
[agent]
name = "cache-config"
max_turns = 11

[permissions]
default = "ask"
remember_approvals = true

[permissions.tools]
shell = "allow"
write_file = "deny"

[sessions]
enabled = true
db = "sessions/custom.sqlite3"
"#,
    )
    .expect("write config");

    let config = Config::load(dir.path()).expect("load");
    assert_eq!(
        config
            .base_decision()
            .transpose()
            .expect("parsed")
            .unwrap_or(Decision::Deny),
        Decision::Ask
    );
    let tools = config.tool_decisions().expect("tool decisions");
    assert_eq!(tools.get("shell"), Some(&Decision::Allow));
    assert_eq!(tools.get("write_file"), Some(&Decision::Deny));

    // Agent-level fields reach the CLI resolution path (via the same Config).
    let agent = config.agent.as_ref().expect("agent section");
    assert_eq!(agent.max_turns, Some(11));
}

#[test]
fn config_rejects_unknown_permission_names() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("agentos.toml"),
        "[permissions]\ndefault = \"sometimes\"\n",
    )
    .expect("write config");
    let config = Config::load(dir.path()).expect("load");
    assert!(config.base_decision().transpose().is_err());
}

#[test]
fn config_jsonc_parses_read_elide_unchanged() {
    let dir = tempfile::tempdir().expect("tempdir");
    // JSONC: comments + the v0.7 `[context]` key.
    std::fs::write(
        dir.path().join("agentos.jsonc"),
        r#"{
        // unchanged-read elision is opt-in (ADR 0026)
        "context": { "soft_tokens": 12000, "read_file_elide_unchanged": true },
    }"#,
    )
    .expect("write config");

    let config = Config::load(dir.path()).expect("load");
    let context = config.context.as_ref().expect("context section");
    assert_eq!(context.soft_tokens, Some(12_000));
    assert_eq!(context.read_file_elide_unchanged, Some(true));

    // `deny_unknown_fields` still guards the section.
    std::fs::write(
        dir.path().join("agentos.jsonc"),
        r#"{ "context": { "read_elide": true } }"#,
    )
    .expect("write config");
    assert!(Config::load(dir.path()).is_err());
}

/// Stub handler counting calls per tool.
struct CountingHandler {
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl ApprovalHandler for CountingHandler {
    async fn request_approval(&self, _request: &PermissionRequest) -> bool {
        use std::sync::atomic::Ordering;
        self.calls.fetch_add(1, Ordering::SeqCst);
        true
    }
}

#[tokio::test]
async fn caching_approval_reuses_grants_for_identical_requests() {
    let counter = Arc::new(CountingHandler {
        calls: AtomicUsize::new(0),
    });
    let cache = CachingApproval::new(counter.clone() as Arc<dyn ApprovalHandler>);

    let request = PermissionRequest {
        tool: "shell".into(),
        input: serde_json::json!({"command": "cargo test"}),
        side_effect: SideEffect::ExternalProcess,
    };

    // Three identical requests: inner handler consulted once.
    for _ in 0..3 {
        assert!(cache.request_approval(&request).await);
    }

    // A different command is not covered by the cache.
    let other = PermissionRequest {
        tool: "shell".into(),
        input: serde_json::json!({"command": "rm -rf /"}),
        side_effect: SideEffect::ExternalProcess,
    };
    assert!(cache.request_approval(&other).await);
    assert_eq!(counter.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}
