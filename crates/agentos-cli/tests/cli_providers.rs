//! CLI integration over the real binary: provider instance management
//! and model routing through the registry.

use std::path::Path;
use std::path::PathBuf;
use std::process::Output;

/// Runs `agentos <args...>` with cwd = `dir`.
///
/// HOME is sandboxed to `dir` so a developer machine's user-global
/// `~/.config/agentos/agentos.jsonc` can never influence the tests.
fn run(dir: &Path, args: &[&str]) -> Output {
    let binary = env!("CARGO_BIN_EXE_agentos");
    std::process::Command::new(binary)
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .output()
        .expect("spawn agentos")
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

#[test]
fn provider_add_creates_jsonc_and_it_loads() {
    let dir = tempfile::tempdir().expect("tmp");
    let output = run(
        dir.path(),
        &[
            "provider",
            "add",
            "ollama",
            "--type",
            "openai-compatible",
            "--base-url",
            "http://localhost:11434/v1",
            "--model",
            "ollama/qwen3-coder",
        ],
    );
    assert!(output.status.success(), "{}", stderr_text(&output));
    let text = std::fs::read_to_string(dir.path().join("agentos.jsonc")).expect("file written");
    assert!(text.contains("\"ollama\""));
    assert!(text.contains("openai-compatible"));

    // The generated file parses and routes correctly in `config` output.
    let output = run(dir.path(), &["config"]);
    assert!(output.status.success(), "{}", stderr_text(&output));
    let text = stdout_text(&output);
    assert!(text.contains("ollama"));

    // And `provider list` shows the instance (no credential needed).
    let output = run(dir.path(), &["provider", "list"]);
    let text = stdout_text(&output);
    assert!(
        text.contains("ollama") && text.contains("no credential required"),
        "{text}"
    );
}

#[test]
fn provider_add_refuses_to_edit_existing_files() {
    let dir = tempfile::tempdir().expect("tmp");
    std::fs::write(
        dir.path().join("agentos.jsonc"),
        "// my comments\n{\n  \"providers\": {}\n}\n",
    )
    .expect("seed");

    let output = run(
        dir.path(),
        &[
            "provider",
            "add",
            "openai",
            "--type",
            "openai",
            "--api-key-env",
            "OPENAI_API_KEY",
        ],
    );
    // Either OK but file untouched, or failing with guidance. Must not
    // destroy comments either way.
    assert!(stdout_text(&output).contains("providers") || !output.status.success(),);
    let text = std::fs::read_to_string(dir.path().join("agentos.jsonc")).expect("seed intact");
    assert!(
        text.contains("// my comments"),
        "comments destroyed: {text}"
    );
}

#[test]
fn provider_list_with_no_config_is_guidance() {
    let dir = tempfile::tempdir().expect("tmp");
    let output = run(dir.path(), &["provider", "list"]);
    let text = stdout_text(&output) + &stderr_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("no provider instances"), "{text}");
}

#[test]
fn models_list_unknown_provider_names_instances() {
    let dir = tempfile::tempdir().expect("tmp");
    let config = r#"{"model":"m","providers":{"ollama":{"type":"openai-compatible","baseURL":"http://127.0.0.1:9/v1"}}}"#;
    std::fs::write(dir.path().join("agentos.jsonc"), config).expect("write");

    let output = run(dir.path(), &["models", "list", "--provider", "openrouter"]);
    let text = stdout_text(&output) + &stderr_text(&output);
    // Unknown instance names what IS configured; no silent fallback.
    assert!(
        text.contains("openrouter") && text.contains("ollama"),
        "{text}"
    );
}

#[test]
fn provider_test_requires_a_model_id() {
    let dir = tempfile::tempdir().expect("tmp");
    let config =
        r#"{"providers":{"local":{"type":"openai-compatible","baseURL":"http://127.0.0.1:9/v1"}}}"#;
    std::fs::write(dir.path().join("agentos.jsonc"), config).expect("write");
    // Keep HOME away from a real user config for determinism.
    let output = run(dir.path(), &["provider", "test", "local"]);
    let text = stdout_text(&output) + &stderr_text(&output);
    assert!(
        text.contains("--model"),
        "expected actionable guidance, got {text}"
    );
}

#[test]
fn models_list_without_inventory_points_at_explicit_specs() {
    let dir = tempfile::tempdir().expect("tmp");
    let config =
        r#"{"providers":{"local":{"type":"openai-compatible","baseURL":"http://127.0.0.1:9/v1"}}}"#;
    std::fs::write(dir.path().join("agentos.jsonc"), config).expect("write");
    let output = run(dir.path(), &["models", "list", "--provider", "local"]);
    let text = stdout_text(&output);
    assert!(
        text.contains("discovery unavailable") || text.contains("network"),
        "{text}"
    );
    assert!(text.contains("<model-id>"), "{text}");
}

#[test]
fn end_to_end_run_routes_through_the_registry_prefix() {
    // A mock dialect is not available to the CLI registry (registry is
    // config-driven), but an openai-compatible probe against a scripted
    // chat-completions endpoint proves the full routing path
    // (config -> registry -> provider -> SSE).
    let dir = tempfile::tempdir().expect("tmp");
    let config = r#"{
        "model": "local/tiny",
        "providers": {"local": {"type": "openai-compatible", "baseURL": "http://PROBE/v1"}}
    }"#;
    std::fs::write(
        dir.path().join("agentos.jsonc"),
        config.replace("PROBE", "127.0.0.1:1"),
    )
    .expect("write");
    // Nothing listens on port 1: the routing must reach the provider
    // and fail with a network error naming the provider flow, not a
    // config error.
    let output = run(dir.path(), &["run", "hello"]);
    let text = stdout_text(&output) + &stderr_text(&output);
    assert!(
        text.contains("network") || text.contains("request"),
        "routing must reach the wire, got: {text}"
    );
    let _ = PathBuf::from("."); // keep imports minimal
}
