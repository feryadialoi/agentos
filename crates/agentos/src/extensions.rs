//! Extensions: how a tool such as a code checker or a memory becomes a part
//! of the agent. A file of the tool names its MCP servers and says when
//! which of their tools is called without the model asking for it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agentos_core::tool::ToolContext;
use agentos_runtime::extension::{AutomaticCall, Moment};
use glob::Pattern;
use serde::Deserialize;
use serde_json::Value;

use crate::config::{Config, McpServerEntry};
use crate::mcp_hub::McpHub;
use crate::wraps::{Wrap, Wraps};

/// So long a call may take when the file does not say it.
const TIMEOUT_SECONDS: u64 = 20;

/// The file of one extension.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Extension {
    pub name: String,
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServerEntry>,
    #[serde(default)]
    pub on: On,
    pub channel: Option<Channel>,
    pub gateway: Option<Gateway>,
    /// Tools that run another one, by `server.tool`.
    #[serde(default)]
    pub wraps: BTreeMap<String, Wrap>,
    /// Tools (`server.tool`) that "always allow" is not offered for.
    #[serde(default)]
    pub asks_each_time: Vec<String>,
}

/// A server that has the tools of others behind it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Gateway {
    pub server: String,
    /// The program that lists and switches what is behind it.
    pub command: String,
}

/// Through which server other agents write to this one.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Channel {
    pub server: String,
    /// What the server gets on top of its own environment, only where its
    /// messages are taken. `${address}` is the name that this conversation
    /// had before; without one the variable is left out.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl Channel {
    pub fn env_for(&self, address: Option<&str>) -> Vec<(String, String)> {
        let filled = self.env.iter().filter_map(|(name, value)| {
            let value = match value.contains("${address}") {
                true => value.replace("${address}", address?),
                false => value.clone(),
            };
            Some((name.clone(), value))
        });
        filled.collect()
    }
}

/// What an extension calls, by the moment.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase", default)]
pub struct On {
    pub files_changed: Option<Step>,
    pub message: Option<Step>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Step {
    /// `server.tool`.
    pub tool: String,
    /// The input, where `"${files}"` is the list of the changed files and
    /// `${message}` what the person wrote.
    #[serde(default)]
    pub input: Value,
    /// Only for files with such a name, or such a path when the pattern has
    /// a slash. Empty: for all.
    #[serde(default, rename = "match")]
    pub files: Vec<String>,
    /// The answer that means that all is well.
    pub clean: Option<String>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// Begins the part of a user message that the person did not write: attached
/// files, messages of other agents, and what a command asks of the model.
/// Always at the end.
pub const ATTACHED: &str = "\n\n<attached-by-the-editor>\n";

/// The extensions of the person at this computer.
#[derive(Debug, Clone, Default)]
pub struct Extensions {
    pub found: Vec<Extension>,
    /// Files that cannot be used, and why.
    pub warnings: Vec<String>,
    /// Where scripts that worked are kept.
    pub scripts: Option<agentos_codemode::ScriptStore>,
}

impl Extensions {
    /// Reads those beside the user's configuration file.
    pub fn load() -> Self {
        let Some(folder) = Config::user_folder() else {
            return Self::default();
        };
        Self {
            scripts: Some(agentos_codemode::ScriptStore::new(folder.join("scripts"))),
            ..Self::read(&folder.join("extensions"))
        }
    }

    /// Reads every extension in `folder`, sorted by the name of its file.
    pub fn read(folder: &Path) -> Self {
        let mut all = Self::default();
        for path in files(folder) {
            match read(&path) {
                Ok(extension) => all.found.push(extension),
                Err(why) => all
                    .warnings
                    .push(format!("extension {}: {why}", path.display())),
            }
        }
        all
    }

    /// Adds their servers to `servers`, where one with the same name stays.
    pub fn add_servers(&self, servers: &mut BTreeMap<String, McpServerEntry>) {
        for (name, entry) in self.found.iter().flat_map(|e| &e.mcp_servers) {
            servers.entry(name.clone()).or_insert_with(|| {
                let mut entry = entry.clone();
                entry.of_extension = true;
                entry
            });
        }
    }

    /// The tools that run another one, of all of them.
    pub fn wraps(&self) -> Wraps {
        let tools = self.found.iter().flat_map(|e| e.wraps.clone());
        let each_time = self.found.iter().flat_map(|e| e.asks_each_time.clone());
        Wraps {
            tools: tools.collect(),
            each_time: each_time.collect(),
        }
    }

    /// The channel to other agents; the first one counts.
    pub fn channel(&self) -> Option<&Channel> {
        self.found.iter().find_map(|e| e.channel.as_ref())
    }

    /// The gateway whose connections can be shown; the first one counts.
    pub fn gateway(&self) -> Option<&Gateway> {
        self.found.iter().find_map(|e| e.gateway.as_ref())
    }

    /// The part that makes the calls, over the connections in `hub`; `None`
    /// when no extension wants one.
    pub fn running(
        &self,
        hub: Arc<McpHub>,
    ) -> Option<Arc<dyn agentos_runtime::extension::Extensions>> {
        let on = || self.found.iter().map(|extension| &extension.on);
        let running = Running {
            files_changed: on().filter_map(|on| on.files_changed.clone()).collect(),
            message: on().filter_map(|on| on.message.clone()).collect(),
            hub,
        };
        let any = !running.files_changed.is_empty() || !running.message.is_empty();
        any.then(|| Arc::new(running) as Arc<dyn agentos_runtime::extension::Extensions>)
    }
}

/// The files of extensions in `folder`.
pub(crate) fn files(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut paths: Vec<PathBuf> = entries
        .map(|entry| entry.path())
        .filter(|path| {
            let kind = path.extension().and_then(|kind| kind.to_str());
            matches!(kind, Some("jsonc" | "json")) && path.is_file()
        })
        .collect();
    paths.sort();
    paths
}

fn read(path: &Path) -> Result<Extension, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let extension: Extension = json5::from_str(&text).map_err(|e| e.to_string())?;
    let steps = [&extension.on.files_changed, &extension.on.message];
    let steps = || steps.into_iter().flatten();
    let named = steps().map(|step| &step.tool);
    let named = named.chain(extension.wraps.keys());
    for tool in named.chain(&extension.asks_each_time) {
        let parts = tool.split_once('.');
        if !parts.is_some_and(|(server, tool)| !server.is_empty() && !tool.is_empty()) {
            return Err(format!("{tool:?} is not `server.tool`"));
        }
    }
    for step in steps() {
        for pattern in &step.files {
            Pattern::new(pattern).map_err(|e| format!("{pattern:?}: {e}"))?;
        }
    }
    Ok(extension)
}

struct Running {
    files_changed: Vec<Step>,
    message: Vec<Step>,
    hub: Arc<McpHub>,
}

impl Step {
    fn wants(&self, file: &str) -> bool {
        let name = file.rsplit('/').next().unwrap_or(file);
        self.files.is_empty()
            || self.files.iter().any(|pattern| {
                let of = if pattern.contains('/') { file } else { name };
                Pattern::new(pattern).is_ok_and(|pattern| pattern.matches(of))
            })
    }

    fn call(&self, about: String, message: &str, files: &[Value]) -> AutomaticCall {
        AutomaticCall {
            tool: self.tool.clone(),
            input: filled(&self.input, message, files),
            about,
            clean: self.clean.clone(),
            timeout: Duration::from_secs(self.timeout_seconds.unwrap_or(TIMEOUT_SECONDS)),
        }
    }
}

/// `input` with the values of this moment.
fn filled(input: &Value, message: &str, files: &[Value]) -> Value {
    match input {
        Value::String(text) if text == "${files}" => Value::Array(files.to_vec()),
        Value::String(text) => Value::String(text.replace("${message}", message)),
        Value::Array(items) => items.iter().map(|v| filled(v, message, files)).collect(),
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| (name.clone(), filled(value, message, files)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// The first line of what the person wrote, short.
fn start_of(message: &str) -> String {
    let line = message.trim().lines().next().unwrap_or_default();
    let mut start: String = line.chars().take(60).collect();
    if start.len() < message.trim().len() {
        start.push('…');
    }
    start
}

#[async_trait::async_trait]
impl agentos_runtime::extension::Extensions for Running {
    fn calls(&self, moment: Moment<'_>, workspace: &Path) -> Vec<AutomaticCall> {
        match moment {
            Moment::Message(text) => {
                // Only the words of the person leave for another server.
                let text = text.split_once(ATTACHED).map_or(text, |(text, _)| text);
                let steps = self.message.iter().filter(|_| !text.trim().is_empty());
                let call = |step: &Step| step.call(start_of(text), text, &[]);
                steps.map(call).collect()
            }
            Moment::FilesChanged(changed) => self
                .files_changed
                .iter()
                .filter_map(|step| {
                    let mine: Vec<&String> = changed.iter().filter(|f| step.wants(f)).collect();
                    let about = match mine.as_slice() {
                        [] => return None,
                        [one] => (*one).clone(),
                        [one, two] => format!("{one} and {two}"),
                        many => format!("{} files", many.len()),
                    };
                    // The server may have started in another folder.
                    let files = mine.iter().map(|file| {
                        let path = workspace.join(file);
                        Value::String(path.to_string_lossy().into_owned())
                    });
                    Some(step.call(about, "", &files.collect::<Vec<_>>()))
                })
                .collect(),
        }
    }

    async fn run(&self, call: &AutomaticCall, context: &ToolContext) -> Result<String, String> {
        self.hub
            .call_reading(&call.tool, call.input.clone(), context)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn folder(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        dir
    }

    // spec: extensions.R-001, extensions.R-002, extensions.R-003
    #[test]
    fn files_are_read_and_a_bad_one_is_named_and_left_out() {
        let dir = folder(&[
            (
                "a.jsonc",
                r#"{ "name": "a", // a comment
                  "mcpServers": { "a": { "command": "of-extension" }, "b": { "command": "b" } } }"#,
            ),
            ("typo.json", r#"{ "name": "typo", "mcpServer": {} }"#),
            (
                "tool.json",
                r#"{ "name": "tool", "on": { "message": { "tool": "recall" } } }"#,
            ),
            ("notes.txt", "not an extension"),
        ]);
        let all = Extensions::read(dir.path());
        assert_eq!(all.found.len(), 1);
        assert_eq!(all.warnings.len(), 2, "{:?}", all.warnings);
        assert!(all.warnings[0].contains("tool.json") && all.warnings[0].contains("server.tool"));
        assert!(all.warnings[1].contains("typo.json") && all.warnings[1].contains("mcpServer"));

        let own = McpServerEntry {
            command: Some("of-config".into()),
            ..Default::default()
        };
        let mut servers = BTreeMap::from([("a".to_owned(), own)]);
        all.add_servers(&mut servers);
        assert_eq!(servers["a"].command.as_deref(), Some("of-config"));
        assert!(!servers["a"].of_extension && servers["b"].of_extension);
    }

    #[test]
    fn a_channel_knows_the_conversation_by_its_old_name() {
        let dir = folder(&[(
            "f.json",
            r#"{ "name": "f", "channel": { "server": "f",
              "env": { "ON": "1", "NAME": "${address}" } } }"#,
        )]);
        let all = Extensions::read(dir.path());
        let channel = all.channel().unwrap();
        let env = |address| channel.env_for(address);
        assert_eq!(env(None), [("ON".to_owned(), "1".to_owned())]);
        assert_eq!(env(Some("a.1"))[0], ("NAME".to_owned(), "a.1".to_owned()));
    }

    // spec: extensions.R-005
    #[test]
    fn only_files_that_match_are_named_and_the_input_is_filled() {
        let step: Step = serde_json::from_value(json!({
            "tool": "s.t",
            "input": { "files": "${files}", "deep": ["on ${message}"] },
            "match": ["*.py", "web/**/*.ts"],
        }))
        .unwrap();
        assert!(step.wants("src/a.py") && step.wants("web/x/y.ts"));
        assert!(!step.wants("src/y.ts") && !step.wants("a.pyc"));

        let running = Running {
            files_changed: vec![step.clone()],
            message: vec![step],
            hub: McpHub::new(Path::new("/w"), BTreeMap::new()),
        };
        let calls = |moment| {
            agentos_runtime::extension::Extensions::calls(&running, moment, Path::new("/w"))
        };
        let changed = ["a.py", "b.txt"].map(str::to_owned);
        let made = calls(Moment::FilesChanged(&changed));
        assert_eq!(made[0].about, "a.py");
        assert_eq!(
            made[0].input,
            json!({ "files": ["/w/a.py"], "deep": ["on "] })
        );
        assert!(calls(Moment::FilesChanged(&changed[1..])).is_empty());
        let made = calls(Moment::Message("hi\nthere"));
        assert_eq!(made[0].about, "hi…");
        assert_eq!(made[0].input["deep"], json!(["on hi\nthere"]));
        // What the person did not write stays here.
        let (file, mail) = (format!("hi{ATTACHED}a file"), format!("{ATTACHED}mail"));
        assert_eq!(
            calls(Moment::Message(&file))[0].input["deep"],
            json!(["on hi"])
        );
        assert!(calls(Moment::Message(&mail)).is_empty());
    }
}
