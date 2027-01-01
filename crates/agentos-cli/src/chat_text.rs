//! Texts that the chat in the terminal and the editor server both show.

use std::collections::BTreeMap;
use std::path::Path;

use agentos::config::McpServerEntry;
use agentos::mcp_hub::{HubSource, ServerHealth};
use agentos::{Agent, SessionId, Steered};
use agentos_codemode::McpCapabilitySource;
use agentos_core::events::AutomaticOutcome;
use agentos_core::message::ContentBlock;
use agentos_core::secrets::{redact, redact_owned};
use agentos_core::tool::ToolContext;

use crate::acp::content::Prompt;
use crate::config_resolve::ResolvedConfig;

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

/// Name and description of each skill an agent with these settings has.
pub fn skills(resolved: &ResolvedConfig) -> Vec<(String, String)> {
    if !resolved.skills_enabled {
        return Vec::new();
    }
    let roots = crate::skill_roots_of(resolved);
    let roots: Vec<(agentos_skills::SkillSource, &Path)> = roots
        .iter()
        .map(|(source, path)| (*source, path.as_path()))
        .collect();
    agentos_skills::discover(&roots)
        .into_iter()
        .filter(|skill| skill.shadowed_by.is_none())
        .map(|skill| (skill.name, skill.description))
        .collect()
}

/// What a session has loaded, to say what a reload changed.
pub struct Loaded {
    servers: BTreeMap<String, String>,
    skills: BTreeMap<String, String>,
    hooks: String,
}

impl Loaded {
    pub fn new(resolved: &ResolvedConfig, skills: &[(String, String)]) -> Self {
        let servers = resolved.mcp_servers.iter();
        Self {
            servers: servers
                .map(|(name, entry)| (name.clone(), format!("{entry:?}")))
                .collect(),
            skills: skills.iter().cloned().collect(),
            hooks: format!("{:?}", resolved.hooks.list()),
        }
    }

    /// What is different in `now`, for the person.
    pub fn changes(&self, now: &Self) -> String {
        let mut said = Vec::new();
        for (kind, old, new) in [
            ("MCP server", &self.servers, &now.servers),
            ("skill", &self.skills, &now.skills),
        ] {
            let missing_in = |from: &BTreeMap<String, String>, other: &BTreeMap<String, String>| {
                let names = from.keys().filter(|name| !other.contains_key(*name));
                names.cloned().collect::<Vec<_>>()
            };
            let differs =
                |(name, what): &(&String, &String)| new.get(*name).is_some_and(|now| now != *what);
            let changed = old.iter().filter(differs).map(|(name, _)| name.clone());
            for (how, names) in [
                ("new", missing_in(new, old)),
                ("changed", changed.collect()),
                ("removed", missing_in(old, new)),
            ] {
                let more = names.len().saturating_sub(3);
                let kind = format!("{kind}{}", if names.len() == 1 { "" } else { "s" });
                let shown = names.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
                match (names.len(), more) {
                    (0, _) => {}
                    (_, 0) => said.push(format!("{how} {kind} {shown}")),
                    _ => said.push(format!("{how} {kind} {shown} and {more} more")),
                }
            }
        }
        if self.hooks != now.hooks {
            said.push("hooks changed".into());
        }
        match said.is_empty() {
            true => "reloaded: no new or removed MCP servers, skills or hooks".into(),
            false => format!("reloaded: {}", said.join("; ")),
        }
    }
}

/// What the model is told when a message begins with the command of a skill.
pub fn skill_note(text: &str, skills: &[(String, String)]) -> Option<String> {
    let name = text.trim_start().strip_prefix('/')?;
    let name = name.split_whitespace().next()?;
    skills.iter().any(|(skill, _)| skill == name).then(|| {
        format!(
            "The person used the command /{name}. Load the skill {name:?} with \
             load_skill and follow it; the text after the command says what for."
        )
    })
}

/// A message of the person for the turn that runs. One that begins with the
/// command of a skill brings its note along.
pub fn for_running_turn(
    text: String,
    images: Vec<ContentBlock>,
    skills: &[(String, String)],
) -> Steered {
    let for_model = skill_note(&text, skills).map(|note| {
        let prompt = Prompt {
            written: text.clone(),
            attached: vec![note],
            ..Prompt::default()
        };
        prompt.message()
    });
    Steered {
        text,
        for_model,
        images,
    }
}

#[cfg(test)]
#[test]
fn a_skill_reaches_the_running_turn_with_its_note() {
    use crate::acp::content::persons_text;

    let skills = [("review".to_owned(), String::new())];
    let plain = for_running_turn("go on".into(), Vec::new(), &skills);
    assert_eq!(plain, "go on".into());
    let skill = for_running_turn("/review the branch".into(), Vec::new(), &skills);
    assert_eq!(skill.text, "/review the branch");
    let read = skill.for_model.expect("a note");
    assert!(read.contains("load_skill"), "{read}");
    // The stored conversation shows only what the person wrote.
    let stored = format!(
        "{}{read}{}",
        agentos::STEERED_PREFIX,
        agentos_core::message::STEERED_SUFFIX
    );
    assert_eq!(persons_text(&stored, true), Some("/review the branch"));
}

/// So many files of one message go with it, and none that is longer.
const MAX_NAMED: usize = 10;
const MAX_NAMED_BYTES: usize = 40 * 1024;

/// The paths that `text` names with `@path` or `@"path with spaces"`.
fn named_paths(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    for (at, _) in text.match_indices('@') {
        let before = text[..at].chars().next_back();
        if before.is_some_and(|c| !c.is_whitespace() && !matches!(c, '(' | '"' | '\'')) {
            continue;
        }
        let rest = &text[at + 1..];
        let path = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').map(|(path, _)| path),
            None => rest.split_whitespace().next().filter(|_| {
                // Nothing between the `@` and the name.
                !rest.starts_with(char::is_whitespace)
            }),
        };
        found.extend(path.filter(|path| !path.is_empty() && !found.contains(path)));
    }
    found
}

/// The text of each file that the message names with `@`, so that the model
/// needs no step to read it. One that is too long, no text or outside of the
/// workspace is left for the model.
pub async fn named_files(agent: &Agent, text: &str, attached: &[String]) -> Vec<String> {
    let Some(read) = agent.registry_tool("read_file") else {
        return Vec::new();
    };
    let context = ToolContext {
        workspace: agent.workspace().to_path_buf(),
        cancellation: Default::default(),
        approval: None,
        caller: None,
        owner: true,
    };
    let mut files: Vec<String> = Vec::new();
    for named in named_paths(text) {
        // `look at @a.rs, please`
        let bare = named.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '"', '\'']);
        for path in [named, bare] {
            let head = format!("<file name={path:?}>\n");
            let has = |files: &[String]| files.iter().any(|file| file.starts_with(&head));
            if has(attached) || has(&files) {
                break;
            }
            let size = std::fs::metadata(context.workspace.join(path));
            if !size.is_ok_and(|file| file.is_file() && file.len() <= MAX_NAMED_BYTES as u64) {
                continue;
            }
            let input = serde_json::json!({ "path": path });
            if let Ok(output) = read.execute(&input, &context).await {
                files.push(format!("{head}{}\n</file>", redact_owned(output.content)));
                break;
            }
        }
        if files.len() == MAX_NAMED {
            break;
        }
    }
    files
}

/// What fills the context, as Markdown. `counted` is what the provider said
/// about the latest request, 0 before the first one.
pub async fn context(
    agent: &Agent,
    session: Option<SessionId>,
    counted: u64,
) -> Result<String, String> {
    let parts = agent.context_parts(session).await;
    let parts = parts.map_err(|error| error.to_string())?;
    let size = crate::CONTEXT_TOKENS;
    let part = |tokens: u64| {
        let percent = tokens as f64 * 100.0 / size as f64;
        format!("{} | {percent:.1}%", short(tokens))
    };
    let total = parts.total().max(counted);
    let rows = [
        ("Instructions, skills and MCP tools", parts.instructions),
        ("The agent's own tools", parts.tools),
        ("Your messages", parts.messages),
        ("Answers", parts.answers),
        ("Tool calls", parts.calls),
        ("Tool results", parts.results),
        ("Added by the provider, images", total - parts.total()),
        ("**Together**", total),
        ("Free", size.saturating_sub(total)),
    ];
    let rows = rows.map(|(name, tokens)| format!("| {name} | {} |", part(tokens)));
    Ok(format!(
        "| Context | Tokens | Of {} |\n|---|--:|--:|\n{}\n\n\
         The parts are estimated. `/compact` puts a summary in the place of the conversation.",
        short(size),
        rows.join("\n"),
    ))
}

/// Puts a summary in the place of the conversation: what to say about it, and
/// how many tokens that saves.
pub async fn compact(
    agent: &Agent,
    session: Option<SessionId>,
) -> Result<(String, Option<u64>), String> {
    let nothing = || {
        let why = "The conversation is short: a summary would save nothing, so it stays as it is.";
        (why.to_owned(), None)
    };
    let Some(session) = session else {
        return Ok(nothing());
    };
    let done = agent.compact_for_owner(session).await;
    let Some((before, after)) = done.map_err(|error| error.to_string())? else {
        return Ok(nothing());
    };
    let (before, after) = (before.conversation(), after.conversation());
    let said = format!(
        "The conversation is summarized: it takes about {} tokens instead of {}. The agent goes \
         on with the summary, and you can still read everything here.",
        short(after),
        short(before),
    );
    Ok((said, Some(before - after)))
}

/// `12.3k`
fn short(tokens: u64) -> String {
    crate::tui::tokens(tokens)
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
                ServerHealth::NeedsAuth(_) => {
                    Err("needs a sign-in, which `agentos code` offers under /mcp".into())
                }
                ServerHealth::Disconnected(why) => Err(why),
                ServerHealth::Disabled => Err("switched off".into()),
            };
            Some((name.clone(), health))
        })
        .collect()
}

/// What a call that an extension made by itself was about, and how it ended.
pub fn automatic(about: &str, outcome: Option<&AutomaticOutcome>) -> String {
    let ended = match outcome {
        None | Some(AutomaticOutcome::Said { problem: false, .. }) => return about.to_owned(),
        Some(AutomaticOutcome::Clean) => "nothing found",
        Some(AutomaticOutcome::Said { .. }) => "problems found",
        Some(AutomaticOutcome::Failed { .. }) => "no answer",
    };
    format!("{about} · {ended}")
}

/// An MCP server as the chat lists it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Server {
    pub name: String,
    /// "connected", or why it is not.
    pub state: String,
    pub connected: bool,
    /// `false`: a person switched it off.
    pub on: bool,
    /// It answers only to a person who has signed in.
    #[serde(default)]
    pub needs_sign_in: bool,
    /// An extension brought it.
    #[serde(default)]
    pub of_extension: bool,
    /// Name and description of each tool.
    pub tools: Vec<(String, String)>,
}

/// Searches the memory for the person, who looks at it beside the
/// conversation: the model gets none of it.
pub async fn recall(agent: &Agent, query: &str) -> Result<String, String> {
    let hub = agent.mcp_hub().ok_or("MemoryOS is not set up here")?;
    let context = ToolContext {
        workspace: agent.workspace().to_path_buf(),
        cancellation: Default::default(),
        approval: None,
        caller: None,
        owner: true,
    };
    let input = serde_json::json!({ "query": query, "limit": 20 });
    let call = hub.call_reading("memoryos.recall", input, &context);
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), call).await;
    let answer = answer.map_err(|_| "no answer after 10 s".to_owned())?;
    answer.map(redact_owned).map_err(redact_owned)
}

/// The MCP servers in `names` with their tools.
pub async fn server_list<'a>(
    agent: &Agent,
    names: impl Iterator<Item = &'a String>,
) -> Vec<Server> {
    let Some(hub) = agent.mcp_hub() else {
        return Vec::new();
    };
    // Also connects again what is down and due for another try.
    let known = HubSource(hub.clone()).list().await;
    let tools_of = |server: &str| {
        let own = known.iter().filter(|tool| tool.server == server);
        own.map(|tool| (tool.name.clone(), tool.description.clone()))
            .collect()
    };
    servers(agent, names)
        .into_iter()
        .map(|(name, health)| Server {
            needs_sign_in: matches!(hub.health(&name), Some(ServerHealth::NeedsAuth(_))),
            of_extension: hub.is_of_extension(&name),
            connected: health.is_ok(),
            on: hub.is_enabled(&name),
            tools: tools_of(&name),
            state: match health {
                Ok(_) => "connected".into(),
                Err(why) => redact(&why).into_owned(),
            },
            name,
        })
        .collect()
}

/// Connects a server again, or switches it off for this agent.
pub async fn switch_server(agent: &Agent, name: &str, entry: &McpServerEntry, on: bool) {
    let Some(hub) = agent.mcp_hub() else {
        return;
    };
    hub.set_enabled(name, on);
    if on {
        // How it went shows in the health of the server.
        hub.reconnect(name, entry).await;
    }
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
