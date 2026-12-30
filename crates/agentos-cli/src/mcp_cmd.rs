//! MCP server inspection commands: `agentos mcp list|status|tools|inspect|test`.
//!
//! Read-only surface over the configured MCP servers
//! (`mcpServers` in agentos.jsonc): it connects with
//! the same client path the agent uses and reports transports, tools,
//! capabilities and timing. Nothing here mutates server state; tools are
//! never executed from the CLI.
//!
//! Wiring note: `main.rs` owns the clap assembly; this module exposes the
//! [`Mode`] clap enum and [`run(servers, mode)`](run) dispatch, resolved
//! against the caller's configuration snapshot.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Result, bail};
use serde_json::Value;

use agentos::config::McpServerEntry;
use agentos_mcp::ConnectionCapabilities;
use agentos_mcp::client::{Client, Transport};

use crate::config_resolve::ResolvedConfig;

/// The `agentos mcp` subcommand surface (clap derive, wired by main.rs).
#[derive(clap::Subcommand)]
pub enum Mode {
    /// List configured MCP servers and their transports.
    List,
    /// Connect to each server; report liveness, tool count and capabilities.
    Status,
    /// List a server's tools with input-schema summaries.
    Tools {
        /// Configured MCP server name.
        server: String,
    },
    /// Print a tool's full JSON schema.
    Inspect {
        /// Configured MCP server name.
        server: String,
        /// Raw tool name.
        tool: String,
    },
    /// Connect and list tools, reporting timing.
    Test {
        /// Configured MCP server name.
        server: String,
    },
}

/// Dispatches one parsed `agentos mcp …` variant against the snapshot.
pub async fn run(resolved: &ResolvedConfig, mode: Mode) -> Result<()> {
    match mode {
        Mode::List => list(&resolved.mcp_servers),
        Mode::Status => status(resolved).await,
        Mode::Tools { server } => tools(resolved, &server).await,
        Mode::Inspect { server, tool } => inspect(resolved, &server, &tool).await,
        Mode::Test { server } => test(resolved, &server).await,
    }
}

/// Builds the transport configuration from a config entry (delegates to the
/// shared construction site: `url` selects Streamable HTTP, otherwise
/// stdio with `${VAR}` expansion; both fail explicitly rather than
/// partially spawning).
fn transport_for(name: &str, entry: &McpServerEntry) -> Result<Transport> {
    agentos::mcp_registration::transport_for(name, entry).map_err(anyhow::Error::msg)
}

/// Connects one configured server through its transport, with the sign-in
/// that the agent has.
///
/// The error keeps the typed [`agentos_mcp::McpError`] wording; the
/// returned client's `Arc` dropped on failure tears any spawned process
/// down via `Drop`.
async fn connect_entry(resolved: &ResolvedConfig, name: &str) -> Result<Arc<Client>> {
    let entry = entry_for(&resolved.mcp_servers, name)?;
    let transport = transport_for(name, entry)?;
    let sign_in = agentos::mcp_registration::oauth_runtime_for(name, entry, &resolved.workspace);
    let sign_in = sign_in.map_err(anyhow::Error::msg)?;
    let (client, _) = Client::connect_transport_with(&transport, sign_in)
        .await
        .map_err(|e| match e.kind() {
            "needs_auth" => anyhow::anyhow!(
                "not signed in. Open `agentos code`, type /mcp, choose {name} and \"Sign in\""
            ),
            _ => anyhow::anyhow!("connect failed: {e}"),
        })?;
    Ok(client)
}

/// `agentos mcp list`: one row per configured server + transport summary.
fn list(servers: &BTreeMap<String, McpServerEntry>) -> Result<()> {
    if servers.is_empty() {
        println!("{NONE}");
        return Ok(());
    }
    let names = servers.keys().map(|name| name.chars().count()).max();
    let names = names.unwrap_or_default();
    for (name, entry) in servers {
        let runs = match (&entry.url, &entry.command) {
            (Some(url), _) => url.clone(),
            (None, Some(command)) => [std::slice::from_ref(command), &entry.args]
                .concat()
                .join(" "),
            (None, None) => "has no command and no url".into(),
        };
        println!("{name:names$}  {}", agentos_core::secrets::redact(&runs));
    }
    Ok(())
}

/// What to do when there is no server yet.
const NONE: &str = r#"No MCP servers yet. Add them to ./agentos.jsonc or ~/.config/agentos/agentos.jsonc:

  "mcpServers": {
    "codeos": { "command": "codeos", "args": ["mcp"] },
    "remote": { "url": "https://example.com/mcp" }
  }"#;

/// `agentos mcp status`: connects every server and summarizes.
///
/// A single failing server is reported inline; one broken server never
/// blocks the rest of the run.
async fn status(resolved: &ResolvedConfig) -> Result<()> {
    if resolved.mcp_servers.is_empty() {
        println!("{NONE}");
        return Ok(());
    }
    for name in resolved.mcp_servers.keys() {
        match status_of(resolved, name).await {
            Ok(line) => println!("{name}: connected, {line}"),
            Err(e) => println!("{name}: {e}"),
        }
    }
    Ok(())
}

async fn status_of(resolved: &ResolvedConfig, name: &str) -> Result<String> {
    let client = connect_entry(resolved, name).await?;
    let tools = client.list_tools().await?;
    let summary = summary_line(&client);
    client.shutdown().await;
    Ok(format!("{} tool(s), {summary}", tools.len()))
}

/// One-line capability summary: protocol + declared capability keys.
fn summary_line(client: &Client) -> String {
    match client.capabilities() {
        Some(ConnectionCapabilities {
            protocol_version,
            capabilities,
            ..
        }) => format!("protocol {protocol_version}, {}", keys_of(&capabilities)),
        None => "no capabilities captured".to_owned(),
    }
}

fn keys_of(capabilities: &Value) -> String {
    let mut keys: Vec<String> = capabilities
        .as_object()
        .map(|obj| obj.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys.join(",")
}

/// `agentos mcp tools <server>`: raw tool names with schema summaries.
async fn tools(resolved: &ResolvedConfig, name: &str) -> Result<()> {
    let client = connect_entry(resolved, name).await?;
    for descriptor in client.list_tools().await? {
        let raw_name = descriptor
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("(unnamed)");
        let description = descriptor
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let schema_summary = summarize_schema(descriptor.get("inputSchema"));
        println!("  mcp_{name}_{raw_name} — {description} ({schema_summary})");
    }
    client.shutdown().await;
    Ok(())
}

/// `agentos mcp inspect <server> <tool>`: full JSON descriptor.
async fn inspect(resolved: &ResolvedConfig, name: &str, tool: &str) -> Result<()> {
    let client = connect_entry(resolved, name).await?;
    for descriptor in client.list_tools().await? {
        if descriptor.get("name").and_then(serde_json::Value::as_str) != Some(tool) {
            continue;
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&descriptor).unwrap_or_else(|_| "{}".to_owned())
        );
        client.shutdown().await;
        return Ok(());
    }
    bail!("tool {tool:?} not announced by server {name:?}");
}

/// `agentos mcp test <server>`: connect + tools/list, with timing.
async fn test(resolved: &ResolvedConfig, name: &str) -> Result<()> {
    let started = Instant::now();
    let client = connect_entry(resolved, name).await?;
    let connect_ms = started.elapsed().as_millis();
    let started = Instant::now();
    let tools = client.list_tools().await?;
    let list_ms = started.elapsed().as_millis();
    let (server_line, session_line) = match client.capabilities() {
        Some(ConnectionCapabilities {
            protocol_version,
            server_name,
            server_version,
            session_id,
            ..
        }) => {
            let session = session_id.unwrap_or_default();
            let session_line = if session.is_empty() {
                String::new()
            } else {
                format!(", session {session}")
            };
            (
                format!("server {server_name} {server_version}, protocol {protocol_version}"),
                session_line,
            )
        }
        None => ("no capabilities captured".to_owned(), String::new()),
    };
    println!("{name}: ok");
    println!(
        "  connect {connect_ms} ms; tools/list {list_ms} ms; {} tool(s); {server_line}{session_line}",
        tools.len()
    );
    client.shutdown().await;
    Ok(())
}

fn entry_for<'a>(
    servers: &'a BTreeMap<String, McpServerEntry>,
    name: &str,
) -> Result<&'a McpServerEntry> {
    servers.get(name).ok_or_else(|| {
        anyhow::anyhow!(
            "unknown MCP server {name:?}; configured: {}",
            servers.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })
}

/// One-line summary of a JSON schema: property count + required list.
fn summarize_schema(schema: Option<&Value>) -> String {
    let Some(schema) = schema else {
        return "no schema".to_owned();
    };
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|obj| obj.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    format!(
        "{} prop(s); required: {}",
        properties.len(),
        if required.is_empty() {
            "(none)".to_owned()
        } else {
            required.join(", ")
        }
    )
}
