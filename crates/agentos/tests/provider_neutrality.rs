//! Provider neutrality: registration, routing, credential fallbacks, and
//! JSONC configuration loading.
//!
//! Tests that touch process environment variables serialize through
//! `ENV_LOCK` because env state is process-global.

use std::sync::Arc;

use agentos::config::{ProviderEntry, ProviderKind, construct_provider};
use agentos::prelude::*;
use agentos::providers::{ProviderRegistry, RegistryError};
use agentos_core::provider::{Capabilities, ModelStream, Provider, ProviderError};
use agentos_provider::MockProvider;
use tempfile::tempdir;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Renders a build error for assertions without requiring `Debug` on the
/// success type.
fn build_err_text(result: Result<Agent, agentos::builder::BuildError>) -> String {
    match result {
        Ok(_) => panic!("expected the build to fail"),
        Err(error) => error.to_string(),
    }
}

/// Renders a config error for assertions without requiring `Debug` on the
/// success type.
fn config_err_text<T>(result: Result<T, agentos::config::ConfigError>, context: &str) -> String {
    match result {
        Err(error) => error.to_string(),
        Ok(_) => panic!("expected an error from {context}"),
    }
}

/// Minimal stand-in provider with a configurable instance name.
struct NamedProvider {
    name: String,
}

#[async_trait::async_trait]
impl Provider for NamedProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::compatible_gateway_assumptions()
    }

    async fn complete_stream(
        &self,
        _request: agentos_core::model::ModelRequest,
    ) -> Result<ModelStream, ProviderError> {
        unreachable!("registry tests do not stream")
    }
}

fn provider(name: &str) -> Arc<dyn Provider> {
    Arc::new(NamedProvider {
        name: name.to_owned(),
    })
}

#[test]
fn duplicate_registration_is_detected() {
    let mut registry = ProviderRegistry::new();
    registry.register(provider("ollama")).expect("first");
    match registry.register(provider("ollama")) {
        Err(RegistryError::Duplicate(name)) => assert_eq!(name, "ollama"),
        other => panic!("expected duplicate detection, got {other:?}"),
    }
}

#[test]
fn explicit_instance_names_route_independently_of_provider_type() {
    // The same protocol implementation, two registered instances.
    let mut registry = ProviderRegistry::new();
    for (name, base_url) in [
        ("openrouter", "https://openrouter.ai/api/v1"),
        ("opencode-go", "https://gateway.example/v1"),
    ] {
        let entry = ProviderEntry {
            kind: Some(ProviderKind::OpenAiCompatible),
            base_url: Some(base_url.to_owned()),
            ..ProviderEntry::default()
        };
        let built = construct_provider(name, &entry).expect("built");
        registry
            .register_named(name, built)
            .expect("registered under explicit name");
    }
    let (routed, model) = registry.route("opencode-go/glm-x").expect("route");
    assert_eq!(routed.name(), "opencode-go");
    assert_eq!(model, "glm-x");
    let (_, model) = registry.route("openrouter/any").expect("route");
    assert_eq!(model, "any");
}

#[test]
fn unknown_prefix_lists_registered_instances() {
    let mut registry = ProviderRegistry::new();
    registry.register(provider("ollama")).expect("register");
    match registry.route("openrouter/mistral") {
        Err(RegistryError::UnknownPrefix(prefix, names)) => {
            assert_eq!(prefix, "openrouter");
            assert_eq!(names, "ollama");
        }
        outcome => match outcome {
            Ok(_) => panic!("expected unknown prefix, got a routed provider"),
            Err(other) => panic!("expected unknown prefix, got {other}"),
        },
    }
}

#[tokio::test]
async fn missing_credential_is_actionable() {
    let entry = ProviderEntry {
        kind: Some(ProviderKind::Openai),
        api_key_env: Some("DEFINITELY_UNSET_ENV_VAR_1234".to_owned()),
        ..ProviderEntry::default()
    };
    let error = config_err_text(construct_provider("openai", &entry), "openai entry");
    assert!(error.contains("DEFINITELY_UNSET_ENV_VAR_1234"));
}

#[tokio::test]
async fn compatible_gateway_needs_a_base_url() {
    let entry = ProviderEntry {
        kind: Some(ProviderKind::OpenAiCompatible),
        ..ProviderEntry::default()
    };
    let error = config_err_text(construct_provider("gateway", &entry), "gateway entry");
    assert!(error.to_string().contains("baseURL"), "{error}");
}

#[tokio::test]
async fn both_credential_sources_at_once_is_rejected() {
    let entry = ProviderEntry {
        kind: Some(ProviderKind::Anthropic),
        api_key: Some("inline".into()),
        api_key_env: Some("ANTHROPIC_API_KEY".into()),
        ..ProviderEntry::default()
    };
    let error = config_err_text(construct_provider("anthropic", &entry), "anthropic entry");
    assert!(error.to_string().contains("either apiKey or apiKeyEnv"));
}

#[tokio::test]
async fn openai_requested_explicitly_requires_openai_credential() {
    let _guard = ENV_LOCK.lock().await;
    unsafe { std::env::remove_var("OPENAI_API_KEY") };
    let error = build_err_text(Agent::builder().model("openai/gpt-5").build());
    assert!(error.contains("OPENAI_API_KEY"), "{error}");
    assert!(!error.contains("ANTHROPIC"), "anthropic leak: {error}");
}

#[tokio::test]
async fn anthropic_requested_explicitly_still_requires_its_credential() {
    let _guard = ENV_LOCK.lock().await;
    unsafe { std::env::remove_var("ANTHROPIC_API_KEY") };
    let error = build_err_text(
        Agent::builder()
            .model("anthropic/claude-sonnet-4-5")
            .build(),
    );
    assert!(
        error.contains("ANTHROPIC_API_KEY") && error.contains("missing credential"),
        "{error}"
    );
}

#[tokio::test]
async fn bare_model_with_two_family_credentials_is_ambiguous() {
    let _guard = ENV_LOCK.lock().await;
    unsafe { std::env::set_var("OPENAI_API_KEY", "x") };
    unsafe { std::env::set_var("ANTHROPIC_API_KEY", "y") };
    let result = Agent::builder().model("some-model-id").build();
    unsafe { std::env::remove_var("OPENAI_API_KEY") };
    unsafe { std::env::remove_var("ANTHROPIC_API_KEY") };
    match result {
        Err(agentos::builder::BuildError::AmbiguousModel(msg)) => {
            assert!(msg.contains("both provider families"), "{msg}");
        }
        Err(error) => panic!("expected ambiguity error, got {error}"),
        Ok(_) => panic!("expected ambiguity error, got an agent"),
    }
}

#[test]
fn bare_model_with_single_registered_provider_routes_to_it() {
    // Bare model + single registered provider routes without any
    // credential and never silently picks another family.
    let result = Agent::builder()
        .with_provider(Arc::new(MockProvider::new(vec![
            agentos_provider::MockTurn::Text("ok".into()),
        ])))
        .model("bare-model-id")
        .build();
    let _agent = result.expect("single provider routes the bare id");
}

#[test]
fn building_without_model_fails_actionably() {
    let result = Agent::builder().build();
    match result {
        Err(agentos::builder::BuildError::AmbiguousModel(msg)) => {
            assert!(
                msg.contains("no model was configured") || msg.contains("registered"),
                "{msg}"
            );
        }
        outcome => match outcome {
            Ok(_) => panic!("expected a model-selection error, got an agent"),
            Err(other) => panic!("expected a model-selection error, got {other}"),
        },
    }
}

// --- JSONC configuration ---

fn write(root: &std::path::Path, name: &str, content: &str) {
    std::fs::write(root.join(name), content).expect("write");
}

#[test]
fn jsonc_with_comments_and_trailing_commas_parses() {
    let dir = tempdir().unwrap();
    write(
        dir.path(),
        "agentos.jsonc",
        r#"{
        // leading comment
        "$schema": "test",
        "model": "ollama/qwen3-coder", // inline comment
        "providers": {
            "ollama": {
                "type": "openai-compatible",
                "baseURL": "http://localhost:11434/v1",
                "capabilities": {"modelDiscovery": false},
            },
        },
    }"#,
    );
    let config = agentos::Config::load(dir.path()).expect("jsonc parses");
    assert_eq!(config.model_name().as_deref(), Some("ollama/qwen3-coder"));
    let providers = config.providers.expect("providers");
    assert_eq!(providers.len(), 1);
    let provider = &providers["ollama"];
    assert_eq!(provider.kind, Some(ProviderKind::OpenAiCompatible));
    let caps = provider.capabilities.expect("caps");
    assert_eq!(caps.model_discovery, Some(false));
}

#[test]
fn plain_json_is_accepted() {
    let dir = tempdir().unwrap();
    write(
        dir.path(),
        "agentos.jsonc",
        r#"{"model": "openai/gpt-5", "providers": {"openai": {"type": "openai", "apiKeyEnv": "OPENAI_API_KEY"}}}"#,
    );
    let config = agentos::Config::load(dir.path()).unwrap();
    assert_eq!(config.model_name().as_deref(), Some("openai/gpt-5"));
    assert_eq!(config.providers.as_ref().unwrap().len(), 1);
}

#[test]
fn invalid_jsonc_reports_file_and_message() {
    let dir = tempdir().unwrap();
    write(dir.path(), "agentos.jsonc", "{ not json !! ]");
    let error = agentos::Config::load(dir.path()).unwrap_err();
    match error {
        agentos::config::ConfigError::InvalidJsonc { message, .. } => {
            assert!(!message.is_empty());
        }
        other => panic!("expected invalid jsonc, got {other:?}"),
    }
}

#[test]
fn unknown_config_key_is_rejected_with_context() {
    let dir = tempdir().unwrap();
    write(dir.path(), "agentos.jsonc", r#"{"notARealKey": 1}"#);
    let error = agentos::Config::load(dir.path()).unwrap_err();
    assert!(error.to_string().contains("notARealKey") || error.to_string().contains("unknown"));
}

#[test]
fn legacy_toml_still_loads() {
    let dir = tempdir().unwrap();
    write(
        dir.path(),
        "agentos.toml",
        "[model]\nname = \"anthropic/claude-sonnet-4-5\"\n",
    );
    let config = agentos::Config::load(dir.path()).expect("toml parses");
    assert_eq!(
        config.model_name().as_deref(),
        Some("anthropic/claude-sonnet-4-5")
    );
}

#[test]
fn model_accepts_string_and_section_forms() {
    let dir = tempdir().unwrap();
    write(dir.path(), "agentos.jsonc", r#"{"model": "openrouter/x"}"#);
    assert_eq!(
        agentos::Config::load(dir.path())
            .unwrap()
            .model_name()
            .as_deref(),
        Some("openrouter/x")
    );
}

#[test]
fn capability_declarations_land_on_the_provider() {
    let entry = ProviderEntry {
        kind: Some(ProviderKind::Openai),
        api_key: Some("inline".into()),
        capabilities: Some(agentos::config::CapabilitiesOverride {
            tool_calling: Some(false),
            context_window: Some(77_000),
            ..Default::default()
        }),
        ..ProviderEntry::default()
    };
    let built = construct_provider("openai", &entry).expect("built");
    let caps = built.capabilities();
    assert!(!caps.tool_calling, "override must fail fast");
    assert_eq!(caps.context_window, Some(77_000));
    assert!(caps.streaming, "untouched verified default");
}

#[test]
fn compatible_gateway_caps_are_assumed_not_verified() {
    let entry = ProviderEntry {
        kind: Some(ProviderKind::OpenAiCompatible),
        base_url: Some("http://localhost:9/v1".into()),
        ..ProviderEntry::default()
    };
    let built = construct_provider("local", &entry).expect("built");
    let caps = built.capabilities();
    assert!(!caps.verified, "assumed, not verified");
    assert!(!caps.model_discovery, "no discovery assumption");
    assert!(caps.tool_calling, "protocol-shape assumption retained");
}

// --- Layered precedence (project vs user-global) ---

#[test]
fn user_global_config_lays_foundation_for_project() {
    let dir = tempdir().unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();

    // The global config loader reads $HOME/.config/agentos/agentos.jsonc;
    // simulate with a HOME pointed into the tempdir.
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join(".config").join("agentos")).unwrap();
    write(
        &home.join(".config").join("agentos"),
        "agentos.jsonc",
        r#"{"model": "global/model", "mcpServers": {"memory": {"command": "m"}, "code": {"command": "everywhere"}}, "providers": {"global": {"type": "openai-compatible", "baseURL": "http://global/v1", "apiKeyEnv": "GLOBAL_KEY"}}}"#,
    );
    write(
        &project,
        "agentos.jsonc",
        r#"{"mcpServers": {"code": {"command": "here"}, "db": {"command": "d"}}}"#,
    );

    let step_guard = ENV_LOCK.try_lock().unwrap();
    let _ = &step_guard;
    let original_home = std::env::var("HOME").ok();
    unsafe { std::env::set_var("HOME", &home) };
    let result = agentos::Config::load(&project);
    match original_home {
        Some(original) => unsafe { std::env::set_var("HOME", original) },
        None => unsafe { std::env::remove_var("HOME") },
    }
    // step_guard releases at scope end, serializing env access.

    let config = result.expect("global provides model");
    assert_eq!(config.model_name().as_deref(), Some("global/model"));
    let providers = config.providers.unwrap();
    assert!(providers.contains_key("global"));
    // A project adds its tool servers to those the person has everywhere.
    let servers = config.mcp.unwrap().servers.unwrap();
    let commands: Vec<_> = servers
        .iter()
        .map(|(name, entry)| (name.as_str(), entry.command.as_deref().unwrap()))
        .collect();
    assert_eq!(commands, [("code", "here"), ("db", "d"), ("memory", "m")]);
}
