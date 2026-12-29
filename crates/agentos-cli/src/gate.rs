//! The connections behind a gateway of tools, for the panel of `/gate`.
//! They come from the gateway's own command, which has the person's sign-in:
//! AgentOS never sees it. Nothing here is for the model.

use std::time::Duration;

use agentos::config::McpServerEntry;
use agentos::extensions::Gateway;
use agentos_core::secrets::redact_owned;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::config_resolve::ResolvedConfig;

/// A test dials the server of the connection, which has 60 s to answer.
const LONGEST: Duration = Duration::from_secs(70);
const CALLS: &str = "5";

/// What the person can do with a connection.
const ACTIONS: [&str; 4] = ["test", "enable", "disable", "open"];

/// The connections and the latest calls through them, after `action` (what,
/// and the slug of the connection) if there is one.
pub async fn look(
    resolved: &ResolvedConfig,
    action: Option<(&str, &str)>,
) -> Result<Value, String> {
    let gateway = resolved.extensions.gateway();
    let gateway = gateway.ok_or("no extension has a gateway")?;
    let entry = resolved.mcp_servers.get(&gateway.server);
    let entry = entry.ok_or_else(|| format!("no server {:?} is configured", gateway.server))?;
    let mut tested = Value::Null;
    if let Some((action, slug)) = action {
        if !ACTIONS.contains(&action) {
            return Err(format!("no action {action:?}"));
        }
        let args = ["connections", "--json", action, "--", slug];
        let answer = run(gateway, entry, &args).await?;
        if action == "test" {
            tested = answer;
        }
    }
    let connections = run(gateway, entry, &["connections", "--json"]);
    let calls = run(gateway, entry, &["activity", "--json", "--limit", CALLS]);
    let (connections, calls) = tokio::join!(connections, calls);
    Ok(json!({
        "connections": connections?,
        // Without them the panel is still of use.
        "calls": calls.unwrap_or_else(|_| json!([])),
        "tested": tested,
    }))
}

async fn run(gateway: &Gateway, entry: &McpServerEntry, args: &[&str]) -> Result<Value, String> {
    let name = &gateway.command;
    let mut command = Command::new(name);
    // The gateway that the agent uses, not the one its command would choose.
    if let Some(url) = &entry.url {
        let url = reqwest::Url::parse(url).map_err(|error| format!("{url}: {error}"))?;
        command
            .arg("--server")
            .arg(url.origin().ascii_serialization());
    }
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(LONGEST, command.output()).await;
    let output = output.map_err(|_| format!("`{name}` did not answer in time"))?;
    let output = output.map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!("the program `{name}` is not installed"),
        _ => format!("`{name}` does not start: {error}"),
    })?;
    if output.status.success() {
        let answer = serde_json::from_slice(&output.stdout);
        return answer.map_err(|_| format!("`{name}` gave an answer that is not JSON"));
    }
    let said = String::from_utf8_lossy(&output.stderr);
    Err(match said.contains("unrecognized subcommand") {
        true => format!("this `{name}` is too old to list connections: update it"),
        false => {
            let said = said.lines().find(|line| !line.trim().is_empty());
            let said = said.unwrap_or("it failed without a word");
            redact_owned(said.trim_start_matches("Error: ").to_owned())
        }
    })
}
