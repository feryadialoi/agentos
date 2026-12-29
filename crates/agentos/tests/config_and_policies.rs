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
fn mcp_servers_are_read_in_the_common_form_and_the_older_one() {
    // The servers of the person who runs the tests are not part of them.
    unsafe { std::env::set_var("AGENTOS_USER_CONFIG", "") };
    let dir = tempfile::tempdir().expect("tempdir");
    let config = r#"{
        "mcpServers": {
            "new": { "type": "stdio", "command": "new", "args": ["mcp"] },
            "both": { "url": "https://example.com/mcp" },
        },
        "mcp": { "execution_mode": "direct", "servers": {
            "old": { "command": "old" },
            "both": { "command": "older" },
        } },
    }"#;
    std::fs::write(dir.path().join("agentos.jsonc"), config).expect("write config");
    let config = Config::load(dir.path()).expect("load");
    let mcp = config.mcp.expect("mcp section");
    assert_eq!(mcp.execution_mode.as_deref(), Some("direct"));
    let servers = mcp.servers.expect("servers");
    let names: Vec<&str> = servers.keys().map(String::as_str).collect();
    assert_eq!(names, ["both", "new", "old"]);
    assert_eq!(servers["new"].args, ["mcp"]);
    assert!(servers["both"].url.is_some() && servers["both"].command.is_none());
}

#[test]
fn mcp_permissions_parse_planes_from_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("agentos.jsonc"),
        r#"{
        "permissions": {
            "mcp": {
                "default": "ask",
                "servers": { "gateos": "allow" },
                "tools": { "gateos.crm_read_*": "ask", "gateos.jev__secrets_read": "deny" }
            },
        },
    }"#,
    )
    .expect("write config");

    let config = Config::load(dir.path()).expect("load");
    let rules = config.mcp_permissions().expect("mcp rules");
    assert_eq!(rules.server_names().collect::<Vec<_>>(), vec!["gateos"]);
    // Exact, flag, server, and catch-all resolve distinctly.
    assert_eq!(
        rules.decide("gateos.jev__secrets_read"),
        Some(Decision::Deny)
    );
    assert_eq!(rules.decide("gateos.crm_read_file"), Some(Decision::Ask));
    assert_eq!(
        rules.decide("gateos.jev__jev_health"),
        Some(Decision::Allow)
    );
    // Unmatched tools fall to `[permissions.mcp].default`.
    assert_eq!(
        rules.decide("playwright.browser_navigate"),
        Some(Decision::Ask)
    );
}

/// Docs promise `permissions.tools` applies to Code Mode ids; a deny written
/// there must bind the gate, also with no `permissions.mcp` section at all.
#[test]
fn flat_tool_rules_naming_mcp_ids_bind_the_gate() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("agentos.jsonc"),
        r#"{ "permissions": { "tools": { "github.delete_repo": "deny", "shell": "allow" } } }"#,
    )
    .expect("write config");
    let rules = Config::load(dir.path())
        .expect("load")
        .mcp_permissions()
        .expect("mcp rules");
    assert_eq!(rules.decide("github.delete_repo"), Some(Decision::Deny));
    assert_eq!(
        rules.decide("shell"),
        None,
        "built-ins stay in the flat map"
    );

    std::fs::write(
        dir.path().join("agentos.jsonc"),
        r#"{ "permissions": {
            "tools": { "github.search": "deny" },
            "mcp": { "tools": { "github.search": "allow" } }
        } }"#,
    )
    .expect("write config");
    let rules = Config::load(dir.path())
        .expect("load")
        .mcp_permissions()
        .expect("mcp rules");
    assert_eq!(
        rules.decide("github.search"),
        Some(Decision::Allow),
        "the dedicated MCP plane wins"
    );
}

/// Subagents are built with no approval handler (agentos-multi factory): an
/// ask must end at once as a denial the child sees, not hang.
#[tokio::test]
async fn an_agent_without_an_approval_path_is_denied_at_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let agent = agentos::Agent::builder()
        .name("child")
        .workspace(dir.path())
        .model("mock/child")
        .with_default_tools()
        .with_mock_provider(vec![
            agentos::MockTurn::ToolUses(vec![(
                "write_file".into(),
                serde_json::json!({ "path": "child.txt", "content": "x" }),
            )]),
            agentos::MockTurn::Text("could not write".into()),
        ])
        .build()
        .expect("agent");
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), agent.run("write"))
        .await
        .expect("no hang")
        .expect("run finishes");
    assert_eq!(result.text, "could not write");
    assert!(!dir.path().join("child.txt").exists());
}

#[test]
fn mcp_permissions_default_absent_means_no_catch_all() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("agentos.toml"), "").expect("write config");
    let config = Config::load(dir.path()).expect("load");
    assert!(
        config
            .mcp_permissions()
            .expect("mcp rules")
            .decide("any.tool")
            .is_none()
    );
}

#[test]
fn mcp_permissions_reject_unknown_pattern_shapes() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("agentos.jsonc"),
        r#"{ "permissions": { "mcp": { "tools": { "gateos.crm_*_cleanup": "allow" } } } }"#,
    )
    .expect("write config");
    let config = Config::load(dir.path()).expect("load");
    assert!(config.mcp_permissions().is_err(), "mid-pattern star");
}

#[test]
fn mcp_permissions_reject_patterns_without_servers() {
    for pattern in ["jev__jev_health", "gateos.", "*"] {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("agentos.jsonc"),
            format!(
                r#"{{ "permissions": {{ "mcp": {{ "tools": {{ "{pattern}": "allow" }} }} }} }}"#
            ),
        )
        .expect("write config");
        let config = Config::load(dir.path()).expect("load");
        assert!(config.mcp_permissions().is_err(), "pattern {pattern}");
    }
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
        workspace: None,
        after_interruption: false,
        call_id: None,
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
        workspace: None,
        after_interruption: false,
        call_id: None,
    };
    assert!(cache.request_approval(&other).await);
    assert_eq!(counter.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}
