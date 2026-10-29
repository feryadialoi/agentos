//! Shared MCP agent-facing wiring (ADR 0027).
//!
//! Code Mode is the default: the model sees `mcp_discover` (read-only
//! catalog) and a sandboxed `mcp_execute` runner instead of one registered
//! tool per MCP surface. `mcp.executionMode = "direct"` restores per-tool
//! adapter registration for compatibility. Every underlying call in code
//! mode is authorized through the caller's [`agentos_codemode::McpCallGate`].
//!
//! This module is the single construction site used by both the CLI agent
//! and the eval harness so behavior cannot drift between them.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agentos_codemode::tools::{McpDiscoverTool, McpExecuteTool};
use serde_json::Value;

use crate::builder::AgentBuilder;
use crate::config::{Config, McpServerEntry};
use agentos_core::Tool as _;

/// What the registration function left behind: clients to keep alive and
/// any non-fatal warnings (one broken server never blocks the agent).
#[derive(Default)]
pub struct LoadedMcp {
    pub clients: Vec<Arc<agentos_mcp::client::Client>>,
    pub warnings: Vec<String>,
    pub execution_mode: String,
    /// `name (N tools)` per successfully connected server, for the
    /// system prompt's capability sheet.
    pub connected: Vec<String>,
}

/// Transport construction shared by agent assembly and the MCP CLI.
///
/// `transport: "http"` (or a `url`) selects Streamable HTTP; a `command`
/// (with `transport: "stdio"` or nothing) selects stdio. `${VAR}`
/// interpolation applies to command paths and env values; a missing
/// variable fails the entry with an explicit error instead of a
/// half-configured spawn.
pub fn transport_for(
    name: &str,
    entry: &McpServerEntry,
) -> Result<agentos_mcp::client::Transport, String> {
    use agentos_mcp::client::{HttpConfig, Transport};
    let declared = entry.transport.as_deref().unwrap_or("stdio");
    match declared {
        "http" => {
            let url = entry
                .url
                .clone()
                .ok_or_else(|| format!("server {name}: transport \"http\" requires `url`"))?;
            return Ok(Transport::Http(HttpConfig {
                name: name.to_owned(),
                url,
                headers: entry.headers.clone().into_iter().collect(),
            }));
        }
        "stdio" => {}
        other => return Err(format!("server {name}: unknown transport {other:?}")),
    }
    // A bare `url` reads as a remote server from other clients'
    // conventions; silently ignoring it would spawn a half-configured
    // stdio server. Refuse exactly like the http-without-url case.
    if entry.url.is_some() {
        return Err(format!(
            "server {name}: has `url` but transport defaults to \"stdio\"; \
             add \"type\": \"http\" (or set \"transport\": \"http\")"
        ));
    }
    let command = entry.command.clone().ok_or_else(|| {
        format!("server {name}: needs `command` or (`transport: \"http\"` + `url`)")
    })?;
    // Spawn paths may carry `${VAR}` (e.g. `${AGENTOS_TEST_BIN_DIR}/…`);
    // paths are not secrets.
    let command = agentos_mcp::client::expand_env_vars(&command).ok_or_else(|| {
        format!("server {name}: command references a missing environment variable")
    })?;
    let config = agentos_mcp::client::McpServerConfig {
        name: name.to_owned(),
        command,
        args: entry.args.clone(),
        env: entry.env.clone(),
    };
    // `${VAR}` interpolation at spawn time keeps raw credentials out of
    // resolved snapshots and traces; missing vars fail the entry visibly.
    config
        .expand_env()
        .map(Transport::Stdio)
        .ok_or_else(|| "env value references a missing environment variable".to_string())
}

/// Runtime MCP server control (Claude-Code-convention management: toggle,
/// reconnect, status). Deployments implement one and hand it to
/// [`register_configured`] / role enhancement so a runtime toggle takes
/// effect on the next agent build without a process restart.
pub trait McpRuntimeControl: Send + Sync {
    /// Whether this configured server may connect right now. Disabled
    /// servers surface one warning and install nothing.
    fn enabled(&self, server: &str) -> bool;
}

/// The no-control default: every configured server is enabled.
#[derive(Debug, Clone, Copy, Default)]
pub struct AlwaysEnabled;

impl McpRuntimeControl for AlwaysEnabled {
    fn enabled(&self, _server: &str) -> bool {
        true
    }
}

/// Shared construction for trait-object handles.
pub fn mcp_control_always_enabled() -> Arc<dyn McpRuntimeControl> {
    Arc::new(AlwaysEnabled)
}

/// Build a shared OAuth runtime for one configured HTTP server, when
/// the entry opts in (`auth: "oauth"`). The token cache lives under the
/// workspace (same trust domain as every other local secret) and the
/// callback lands on the host's public MCP surface; `publicBase` is the
/// external origin of the server (`AGENTOS_PUBLIC_URL`), defaulting to
/// the local loopback deployment.
pub fn oauth_runtime_for(
    name: &str,
    entry: &McpServerEntry,
    workspace: &Path,
) -> Result<Option<std::sync::Arc<agentos_mcp::oauth::OAuthRuntime>>, String> {
    if entry.auth.as_deref() != Some("oauth") {
        return Ok(None);
    }
    let url = entry.url.clone().ok_or_else(|| {
        format!("server {name}: auth \"oauth\" needs `transport: \"http\"` + `url`")
    })?;
    let public_base =
        std::env::var("AGENTOS_PUBLIC_URL").unwrap_or_else(|_| "http://127.0.0.1:4096".to_owned());
    let params = agentos_mcp::oauth::params_for(name, &url, workspace, &public_base);
    Ok(Some(agentos_mcp::oauth::OAuthRuntime::session(params)))
}

/// Connects configured MCP servers and installs the agent-facing tool
/// surface according to `executionMode`.
#[allow(clippy::too_many_lines)]
pub async fn register_configured(
    mut builder: AgentBuilder,
    workspace: &Path,
    policy_gate: agentos_codemode::GateRef,
    control: Option<std::sync::Arc<dyn McpRuntimeControl>>,
) -> Result<(AgentBuilder, LoadedMcp), String> {
    let config = Config::load(workspace).map_err(|e| format!("config: {e}"))?;
    let servers = config
        .mcp
        .as_ref()
        .and_then(|m| m.servers.clone())
        .unwrap_or_default();
    let execution_mode = config
        .mcp
        .as_ref()
        .and_then(|m| m.execution_mode.clone())
        .unwrap_or_else(|| "code".into());
    let code_mode = config.code_mode.clone();

    let mut clients = Vec::new();
    let mut entries: Vec<agentos_codemode::BridgeEntry> = Vec::new();
    let mut warnings = Vec::new();
    let mut connected = Vec::new();

    for (name, entry) in &servers {
        if let Some(control) = &control {
            if !control.enabled(name) {
                tracing::info!(
                    target: "agentos_mcp",
                    server = %name,
                    "mcp server disabled at runtime; skipping"
                );
                warnings.push(format!("mcp server {name}: disabled at runtime"));
                continue;
            }
        }
        let transport = transport_for(name, entry);
        match transport {
            Ok(transport) => {
                let oauth = oauth_runtime_for(name, entry, workspace)?;
                match agentos_mcp::Client::connect_transport_with(&transport, oauth).await {
                    Ok((client, descriptors)) => {
                        // Optional per-server tool-call deadline (config
                        // `timeout`, milliseconds); unset keeps the default.
                        let client = match entry.timeout_ms {
                            Some(ms) => client.with_request_timeout(Duration::from_millis(ms)),
                            None => client,
                        };
                        for descriptor in &descriptors {
                            match agentos_mcp::tool::McpToolAdapter::from_descriptor(
                                client.clone(),
                                descriptor,
                            ) {
                                Ok(adapter) => {
                                    let raw_tool_name = descriptor
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_owned();
                                    let summary = agentos_codemode::ToolSummary {
                                        id: format!("{name}.{raw_tool_name}"),
                                        server: name.clone(),
                                        name: raw_tool_name,
                                        description: adapter.description().to_owned(),
                                        side_effect: adapter.side_effect(),
                                        input_schema: adapter.input_schema().clone(),
                                    };
                                    entries.push(agentos_codemode::BridgeEntry {
                                        summary,
                                        tool: Arc::new(adapter),
                                    });
                                }
                                Err(e) => {
                                    warnings.push(format!("mcp server {name}: bad descriptor: {e}"))
                                }
                            }
                        }
                        tracing::info!(target: "agentos_mcp", server = %name, tools = descriptors.len(), "mcp server connected");
                        clients.push(client);
                        connected.push(format!("{name} ({} tools)", descriptors.len()));
                    }
                    Err(e) => warnings.push(format!("mcp server {name}: connect failed: {e}")),
                }
            }
            Err(e) => warnings.push(format!("mcp server {name}: {e}")),
        }
    }

    match execution_mode.as_str() {
        "direct" => {
            for entry in entries {
                builder = builder.with_tool(entry.tool);
            }
        }
        _ => {
            let source = Arc::new(agentos_codemode::ToolSource::new(entries));
            let limits = agentos_codemode::RuntimeLimits {
                timeout_ms: code_mode
                    .as_ref()
                    .and_then(|c| c.timeout_seconds)
                    .map(|s| s.saturating_mul(1_000))
                    .unwrap_or(30_000),
                memory_bytes: code_mode
                    .as_ref()
                    .and_then(|c| c.memory_bytes)
                    .unwrap_or(64 * 1024 * 1024),
                stack_bytes: code_mode
                    .as_ref()
                    .and_then(|c| c.stack_bytes)
                    .unwrap_or(768 * 1024),
                max_output_bytes: code_mode
                    .as_ref()
                    .and_then(|c| c.max_output_bytes)
                    .unwrap_or(65_536),
                ..agentos_codemode::RuntimeLimits::default()
            };
            builder = builder.with_tool(Arc::new(McpExecuteTool::new(
                source.clone(),
                policy_gate,
                limits,
            )));
            builder = builder.with_tool(Arc::new(McpDiscoverTool::new(source)));
        }
    }

    Ok((
        builder,
        LoadedMcp {
            clients,
            warnings,
            execution_mode,
            connected,
        },
    ))
}
