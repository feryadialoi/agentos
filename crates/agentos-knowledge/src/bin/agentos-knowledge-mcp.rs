//! Minimal MCP stdio server exposing the Knowledge Base as MCP Resources.
//!
//! Line-delimited JSON-RPC 2.0 (the same dialect as the fake MCP server
//! used by `agentos-mcp` client tests). Callbacks implemented:
//! `initialize`, `notifications/initialized` (no-op), `ping`,
//! `resources/list`, `resources/read`.
//!
//! Authorization model: the server resolves the KnowledgeContext **once at
//! startup** from the invocation directory plus explicit flags. Resources
//! outside the bound scope hierarchy are not listed and their URIs are
//! rejected — connecting an MCP client grants nothing beyond the same
//! native authorization model (ADR 0030). Content ships framed as
//! untrusted data.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agentos_knowledge::engine::KnowledgeEngine;
use agentos_knowledge::scope::{ProjectSpec, ResolutionInput};
use clap::Parser;
use serde_json::{Value, json};

#[derive(Debug, Parser)]
#[command(
    name = "agentos-knowledge-mcp",
    about = "AgentOS Knowledge Base as MCP Resources (stdio)"
)]
struct Args {
    /// Execution directory (defaults to the process cwd).
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Workspace root (defaults to cwd).
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Declared project name (enables the project scope).
    #[arg(long)]
    project_name: Option<String>,
    /// Project root path (defaults to the parent of the cwd).
    #[arg(long)]
    project_root: Option<PathBuf>,
    /// Member repositories relative to the project root (repeatable).
    #[arg(long = "project-repo")]
    project_repos: Vec<String>,
}

fn main() {
    let args = Args::parse();
    let cwd = args.cwd.unwrap_or_else(|| PathBuf::from("."));
    let workspace = args.workspace.clone().unwrap_or_else(|| cwd.clone());
    let project: Option<ProjectSpec> =
        if args.project_name.is_some() || !args.project_repos.is_empty() {
            Some(ProjectSpec {
                name: args.project_name.clone(),
                root: args
                    .project_root
                    .as_ref()
                    .map(|root| root.display().to_string()),
                repositories: args.project_repos.clone(),
            })
        } else {
            None
        };
    let home = std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| cwd.clone());
    let ctx = agentos_knowledge::scope::resolve(ResolutionInput {
        cwd: &cwd,
        workspace: &workspace,
        home: &home,
        project: project.as_ref(),
    })
    .expect("scope resolution");
    let engine = Arc::new(KnowledgeEngine::new(ctx, &home));
    // Authorization is structural: only `engine.ctx` scopes can ever be
    // reached; the client has no parameter that widens it (ADR 0030).

    let stdin = std::io::stdin();
    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = value.get("id").cloned();
        let method = value.get("method").and_then(Value::as_str).unwrap_or("");
        if let Some(result) = handle(engine.clone(), method, &value) {
            let response = match &id {
                Some(id) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                None => continue,
            };
            say(&stdout, &response);
        } else if let Some(id) = id {
            say(
                &stdout,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": "method not found"},
                }),
            );
        }
    }
}

/// Handles a request; `None` = notification or no response payload.
fn handle(engine: Arc<KnowledgeEngine>, method: &str, request: &Value) -> Option<Value> {
    match method {
        "initialize" => Some(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {"resources": {}, "tools": {}},
            "serverInfo": {
                "name": "agentos-knowledge",
                "version": agentos_knowledge::VERSION,
            },
        })),
        "tools/list" => Some(json!({"tools": []})),
        "ping" => Some(json!({})),
        "resources/list" => {
            let catalog = engine.catalog().expect("catalog");
            let resources = catalog
                .iter()
                .map(|entry| {
                    json!({
                        "uri": format!("agentos-kb://{}", entry.doc_id),
                        "name": entry.title,
                        "description": format!(
                            "{} scope / {} ({})",
                            entry.scope.id_prefix(),
                            entry.rel_path,
                            entry.status,
                        ),
                        "mimeType": "text/markdown",
                    })
                })
                .collect::<Vec<_>>();
            Some(json!({"resources": resources}))
        }
        "resources/read" => {
            let uri = request
                .get("params")
                .and_then(|params| params.get("uri"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let (kind_and_id, anchor) =
                uri.strip_prefix("agentos-kb://")
                    .map_or(("", None), |rest| match rest.split_once('#') {
                        Some((id, anchor)) => (id, Some(anchor.to_owned())),
                        None => (rest, None),
                    });
            let view = engine
                .read(kind_and_id, anchor.as_deref(), 64 * 1024)
                .expect("resource read");
            Some(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "text/markdown",
                    "name": view.title,
                    "text": agentos_knowledge::frame_untrusted(&view.title, &view.content),
                }]
            }))
        }
        "resources/templates/list" => Some(json!({"resourceTemplates": []})),
        other if other.starts_with("notifications/") => None,
        _ => None,
    }
}

fn say(out: &Mutex<std::io::Stdout>, value: &Value) {
    if let Ok(mut stdout) = out.lock() {
        let _ = writeln!(stdout, "{value}");
        let _ = stdout.flush();
    }
}
