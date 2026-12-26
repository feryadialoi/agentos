//! Sandbox backend tests (ADR 0014). The Seatbelt test only runs where
//! `sandbox-exec` exists; the empty-profile smoke test runs everywhere
//! else it can detect a backend. Backends are experimental.

use agentos_core::tool::Tool;
use agentos_tools::{SandboxPreference, ShellConfig, ShellTool};
use tempfile::tempdir;

#[tokio::test]
async fn shell_without_sandbox_includes_off_metadata() {
    let dir = tempdir().expect("tmp");
    let tool =
        ShellTool::new(dir.path().canonicalize().expect("canonical").as_path()).expect("tool");
    let output = tool
        .execute(&serde_json::json!({"command": "echo hi"}), &ctx(dir.path()))
        .await
        .expect("runs");
    assert!(output.content.contains("hi"));
    assert_eq!(
        output.metadata.as_ref().expect("metadata")["sandbox"],
        "off",
        "default must keep backward-compatible behavior"
    );
}

#[tokio::test]
async fn seatbelt_denies_network_but_runs_commands() {
    if !std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
        eprintln!("sandbox-exec not present; skipping seatbelt test");
        return;
    }
    let dir = tempdir().expect("tmp");
    let config = ShellConfig {
        sandbox: SandboxPreference::Seatbelt,
        ..ShellConfig::default()
    };
    let tool = ShellTool::with_config(
        dir.path().canonicalize().expect("canonical").as_path(),
        config,
    )
    .expect("tool");
    let output = tool
        .execute(
            &serde_json::json!({
                "command": "echo seatbelt-ok; curl -m 2 -s https://example.com >/dev/null && echo NET-LEAK || echo network-denied"
            }),
            &ctx(dir.path()),
        )
        .await
        .expect("sandboxed command runs");
    assert!(
        output.content.contains("seatbelt-ok"),
        "command must run under the profile: {}",
        output.content
    );
    assert!(
        output.content.contains("network-denied"),
        "network must be denied under seatbelt: {}",
        output.content
    );
    assert_eq!(
        output.metadata.as_ref().expect("metadata")["sandbox"],
        "seatbelt"
    );
}

#[tokio::test]
async fn seatbelt_bounds_writes_outside_workspace() {
    if !std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
        eprintln!("sandbox-exec not present; skipping seatbelt write test");
        return;
    }
    let dir = tempdir().expect("tmp");
    let canonical = dir.path().canonicalize().expect("canonical");
    let workspace = canonical.as_path();
    let config = ShellConfig {
        sandbox: SandboxPreference::Seatbelt,
        ..ShellConfig::default()
    };
    let tool = ShellTool::with_config(workspace, config).expect("tool");
    let escape_target = workspace
        .parent()
        .expect("parent")
        .join("should-not-exist.txt");
    let _ = std::fs::remove_file(&escape_target);
    let output = tool
        .execute(
            &serde_json::json!({
                "command": "sh -c 'echo leak > ../should-not-exist.txt' 2>/dev/null; echo attempted"
            }),
            &ctx(workspace),
        )
        .await
        .expect("runs");
    assert!(output.content.contains("attempted"));
    assert!(
        !escape_target.exists(),
        "workspace writes must fail under seatbelt"
    );
}

#[tokio::test]
async fn seatbelt_escapes_quotes_in_workspace_path() {
    // A workspace whose name contains a double quote must produce a
    // syntactically valid profile (fixed by escaping interpolated paths).
    if !std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
        eprintln!("sandbox-exec not present; skipping seatbelt quote test");
        return;
    }
    let base = tempdir().expect("tmp");
    let workspace = base.path().join("ws \"quoted\" \\dir");
    std::fs::create_dir_all(&workspace).expect("mkdir");
    let canonical = workspace.canonicalize().expect("canonical");
    let config = ShellConfig {
        sandbox: SandboxPreference::Seatbelt,
        ..ShellConfig::default()
    };
    let tool = ShellTool::with_config(&canonical, config).expect("tool");
    let output = tool
        .execute(
            &serde_json::json!({"command": "echo quoted-ok"}),
            &ctx(base.path()),
        )
        .await
        .expect("command must run under a quoted-path profile");
    assert!(output.content.contains("quoted-ok"), "{}", output.content);
}

#[test]
fn explicit_missing_backend_is_an_error() {
    // When a backend is configured but its binary is absent, the tool
    // must not silently fall back.
    let missing =
        agentos_tools::sandbox::prepare(SandboxPreference::Bubblewrap, std::path::Path::new("."));
    if which_bwrap() {
        eprintln!("bwrap exists; skipping not-found assertion");
        return;
    }
    assert!(missing.is_err(), "missing explicit backend must error");
}

fn which_bwrap() -> bool {
    std::path::Path::new("/usr/local/bin/bwrap").is_file() || command_found("bwrap")
}

fn command_found(binary: &str) -> bool {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.join(binary).is_file() {
                return true;
            }
        }
    }
    false
}

fn ctx(path: &std::path::Path) -> agentos_core::tool::ToolContext {
    agentos_core::tool::ToolContext {
        workspace: path.to_path_buf(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        approval: None,
        caller: None,
        owner: false,
    }
}
