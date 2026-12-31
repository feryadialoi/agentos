//! The other agents that FleetOS knows, for the panel of `/fleet`. Nothing
//! here is for the model: it has the tools of FleetOS itself.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use agentos::Agent;
use agentos::config::McpServerEntry;
use agentos_core::secrets::redact_owned;
use agentos_core::tool::ToolContext;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::Command;
use tokio::sync::Notify;

/// Several events come at once; one look at the end is enough.
const SETTLED: Duration = Duration::from_millis(300);

/// An agent that only connects again is back within this time, also after a
/// restart of FleetOS, and is no news.
pub const CAME_BACK: Duration = Duration::from_secs(3);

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

/// Wakes `news` whenever a worker does something, or with `--sessions` in
/// `more` whenever an agent comes or goes, until it is dropped. FleetOS says
/// it by itself; its command prints a line for each event. Returns whether
/// the feed could come back, as after a restart of FleetOS.
pub async fn follow(entry: &McpServerEntry, more: &[&str], news: &Notify) -> bool {
    let Some(command) = &entry.command else {
        return false;
    };
    let child = Command::new(command)
        .args(["events", "--follow", "--json"])
        .args(more)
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
            return false;
        }
    };
    let Some(output) = child.stdout.take() else {
        return false;
    };
    let mut lines = BufReader::new(output).lines();
    while let Ok(Some(_)) = lines.next_line().await {
        news.notify_one();
    }
    // An older FleetOS does not know the flag and never will.
    let status = child.wait().await;
    status.is_ok_and(|status| status.code() != Some(UNKNOWN_FLAG))
}

/// Calls `look` after a worker did something, until the feed ends or `look`
/// says that nobody wants to know any more.
pub async fn on_news<F>(entry: &McpServerEntry, mut look: impl FnMut() -> F)
where
    F: Future<Output = bool>,
{
    let news = Notify::new();
    let tell = async {
        loop {
            news.notified().await;
            tokio::time::sleep(SETTLED).await;
            if !look().await {
                return;
            }
        }
    };
    tokio::select! {
        _ = follow(entry, &[], &news) => {}
        () = tell => {}
    }
}

/// How a command says that it does not know its arguments.
const UNKNOWN_FLAG: i32 = 2;

/// Wakes `news` whenever an agent comes or goes.
pub async fn follow_sessions(entry: &McpServerEntry, news: &Notify) {
    let mut pause = Duration::from_secs(1);
    loop {
        let since = Instant::now();
        if !follow(entry, &["--sessions"], news).await {
            return;
        }
        // FleetOS restarts or is stopped. Nothing tells when it is back.
        if since.elapsed() > LONGEST_PAUSE {
            pause = Duration::from_secs(1);
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// The agents with an open session now, without this one.
pub async fn names(
    agent: &Agent,
    server: &str,
    me: Option<&str>,
) -> Result<BTreeSet<String>, String> {
    let peers = call(agent, server, "peers", json!({})).await?;
    let peers = peers.as_array().ok_or("FleetOS sent no list of agents")?;
    let live = peers.iter().filter(|peer| peer["live"] == true);
    let names = live.filter_map(|peer| peer["name"].as_str());
    let others = names.filter(|name| Some(*name) != me);
    Ok(others.map(str::to_owned).collect())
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
