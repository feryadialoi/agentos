//! Texts that the chat in the terminal and the editor server both show.

use std::path::Path;

use agentos::Agent;
use agentos::mcp_hub::ServerHealth;
use agentos_core::secrets::{redact, redact_owned};

/// How much of a running command's output is shown: its end.
const MAX_LIVE: usize = 16 * 1024;

/// Adds what a command printed to `kept` and drops what is too much from its
/// start.
pub fn keep_end(kept: &mut Vec<u8>, bytes: &[u8]) {
    kept.extend_from_slice(bytes);
    if kept.len() > MAX_LIVE {
        // From the start of a line, for the same reason as in `whole_lines`.
        let from = kept.len() - MAX_LIVE;
        let line = kept[from..].iter().position(|byte| *byte == b'\n');
        kept.drain(..from + line.map_or(0, |at| at + 1));
    }
}

/// Up to the last line break: a secret that is only half there could not be
/// recognised.
pub fn whole_lines(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().rposition(|byte| *byte == b'\n')?;
    let text = String::from_utf8_lossy(&bytes[..end]);
    Some(redact_owned(text.into_owned())).filter(|text| !text.is_empty())
}

/// Takes back the file changes of the last run in `folder` that made any, and
/// says what happened to each file, as Markdown.
pub async fn undo(folder: &Path) -> Result<String, String> {
    let undone = agentos_tools::undo::undo(folder)
        .await
        .map_err(|error| error.to_string())?;
    let restored = undone.restored.iter().map(|p| format!("- Restored `{p}`"));
    let removed = undone.removed.iter().map(|p| format!("- Deleted `{p}`"));
    let left = undone.left.iter();
    let left = left.map(|(path, why)| format!("- Left `{path}` as it is: {why}"));
    let mut lines: Vec<String> = restored.chain(removed).chain(left).collect();
    lines.push(if lines.is_empty() {
        "There is nothing to take back.".into()
    } else {
        "\nChanges made by commands or subagents are not covered.".into()
    });
    Ok(lines.join("\n"))
}

/// Each MCP server in `names` with its number of tools, or why it has none.
pub fn servers<'a>(
    agent: &Agent,
    names: impl Iterator<Item = &'a String>,
) -> Vec<(String, Result<usize, String>)> {
    let Some(hub) = agent.mcp_hub() else {
        return Vec::new();
    };
    let mut names: Vec<&String> = names.collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter_map(|name| {
            let health = match hub.health(name)? {
                ServerHealth::Connected { tools } => Ok(tools),
                ServerHealth::NeedsAuth(why) => Err(format!("needs a sign-in: {why}")),
                ServerHealth::Disconnected(why) => Err(why),
                ServerHealth::Disabled => Err("switched off".into()),
            };
            Some((name.clone(), health))
        })
        .collect()
}

/// What [`servers`] found, as Markdown.
pub fn servers_text(servers: Vec<(String, Result<usize, String>)>) -> String {
    let lines: Vec<String> = servers
        .into_iter()
        .map(|(name, health)| match health {
            Ok(1) => format!("- **{name}**: connected, 1 tool"),
            Ok(tools) => format!("- **{name}**: connected, {tools} tools"),
            Err(why) => format!("- **{name}**: {}", redact(&why)),
        })
        .collect();
    if lines.is_empty() {
        "No MCP servers are set up.".into()
    } else {
        lines.join("\n")
    }
}
