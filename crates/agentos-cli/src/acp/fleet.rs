//! The other agents that FleetOS knows, for the panel of `/fleet`. Nothing
//! here is for the model: it has the tools of FleetOS itself.

use std::time::Duration;

use agentos::Agent;
use agentos::config::McpServerEntry;
use agentos_core::secrets::redact_owned;
use agentos_core::tool::ToolContext;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::Command;
use tokio::sync::Notify;

/// Several events come at once; one look at the end is enough.
pub const SETTLED: Duration = Duration::from_millis(300);

async fn call(agent: &Agent, server: &str, tool: &str, input: Value) -> Result<Value, String> {
    let hub = agent.mcp_hub().ok_or("FleetOS is not set up here")?;
    let context = ToolContext {
        workspace: agent.workspace().to_path_buf(),
        cancellation: Default::default(),
        approval: None,
        caller: None,
        owner: true,
    };
    let id = format!("{server}.fleetos_{tool}");
    let call = hub.call_for_person(&id, input, &context);
    let answer = tokio::time::timeout(Duration::from_secs(10), call).await;
    let answer = answer.map_err(|_| "no answer after 10 s".to_owned())?;
    let answer = answer.map_err(redact_owned)?;
    serde_json::from_str(&answer).map_err(|_| redact_owned(answer))
}

/// The name of this session among the agents.
pub async fn address(agent: &Agent, server: &str) -> Option<String> {
    let me = call(agent, server, "whoami", json!({})).await.ok()?;
    me["name"].as_str().map(str::to_owned)
}

/// Every agent that can be reached now, the ones that work first.
pub async fn agents(agent: &Agent, server: &str, me: Option<&str>) -> Result<Value, String> {
    let (peers, workers) = tokio::join!(
        call(agent, server, "peers", json!({})),
        call(agent, server, "status", json!({})),
    );
    // Without rights to see workers the others still show.
    Ok(json!(listed(&peers?, &workers.unwrap_or_default(), me)))
}

fn listed(peers: &Value, workers: &Value, me: Option<&str>) -> Vec<Value> {
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let mut all: Vec<Value> = list(workers)
        .into_iter()
        .filter(|w| !matches!(w["state"].as_str(), None | Some("exited")))
        .collect();
    for peer in list(peers) {
        let known = all.iter_mut().find(|w| w["name"] == peer["name"]);
        match known {
            // The status leaves these out.
            Some(worker) => {
                for key in ["kind", "project"] {
                    worker[key] = peer[key].clone();
                }
            }
            None if peer["live"] == true => all.push(peer),
            None => {}
        }
    }
    all.retain(|agent| agent["name"].as_str() != me);
    let rank = |agent: &Value| match agent["state"].as_str() {
        Some("idle") => 2,
        Some(_) => 0,
        None => 1,
    };
    all.sort_by_key(|agent| {
        let name = agent["name"].as_str().unwrap_or_default().to_owned();
        (rank(agent), name)
    });
    let shown = all.iter().map(|agent| {
        json!({
            "name": agent["name"], "state": agent["state"],
            "kind": agent["kind"], "project": agent["project"],
            "model": agent["model"], "cwd": agent["cwd"],
        })
    });
    shown.collect()
}

/// Sends a message of the person to an agent. Nobody has to answer it.
pub async fn send(agent: &Agent, server: &str, to: &str, text: &str) -> Result<(), String> {
    let input = json!({ "to": to, "text": text });
    call(agent, server, "send", input).await.map(|_| ())
}

/// Wakes `news` whenever a worker does something, until it is dropped.
/// FleetOS says it by itself; its command prints a line for each event.
pub async fn follow(entry: &McpServerEntry, news: &Notify) {
    let Some(command) = &entry.command else {
        return;
    };
    let child = Command::new(command)
        .args(["events", "--follow", "--json"])
        .envs(&entry.env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(%error, "the agents are not followed");
            return;
        }
    };
    let Some(output) = child.stdout.take() else {
        return;
    };
    let mut lines = BufReader::new(output).lines();
    while let Ok(Some(_)) = lines.next_line().await {
        news.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_and_sessions_are_one_list_without_this_one() {
        let peers = json!([
            { "name": "me", "live": true },
            { "name": "claude.b.1", "live": true, "kind": "claude", "project": "b" },
            { "name": "gone", "live": false },
            { "name": "w.idle", "live": true, "kind": "claude", "project": "a" },
        ]);
        let workers = json!([
            { "name": "w.idle", "state": "idle" },
            { "name": "w.busy", "state": "busy" },
            { "name": "w.old", "state": "exited" },
        ]);
        let all = listed(&peers, &workers, Some("me"));
        let names: Vec<_> = all.iter().map(|a| a["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["w.busy", "claude.b.1", "w.idle"]);
        assert_eq!(all[2]["project"], "a");
        assert_eq!(listed(&peers, &Value::Null, None).len(), 3);
    }
}
