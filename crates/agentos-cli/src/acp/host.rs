//! What the editor adds to the agent of a session: its files, its tool
//! servers, a way to ask the person, and plan mode.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agentos::config::McpServerEntry;
use agentos::mcp_registration::HostServers;
use agentos::policies::Decision;
use agentos_codemode::{GateRef, McpCallGate};
use agentos_core::permission::{PermissionPolicy, PermissionRequest};
use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use agentos_tools::host::HostFiles;
use async_trait::async_trait;
use serde_json::{Value, json};

use super::rpc::{Client, NOT_FOUND, RpcError};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemPrompt {
    Append(String),
    Override(String),
}

impl SystemPrompt {
    /// The `systemPrompt` of a request; `None` when it has none.
    pub fn read(value: &Value) -> Result<Option<Self>, RpcError> {
        if value.is_null() {
            return Ok(None);
        }
        let blocks = value["content"].as_array().filter(|b| !b.is_empty());
        let Some(blocks) = blocks else {
            return Err(RpcError::invalid("systemPrompt has no content"));
        };
        let mut texts = Vec::new();
        for block in blocks {
            match (block["type"].as_str(), block["text"].as_str()) {
                (Some("text"), Some(text)) => texts.push(text),
                _ => return Err(RpcError::invalid("systemPrompt takes text only")),
            }
        }
        let text = texts.join("\n");
        match value["mode"].as_str() {
            Some("append") => Ok(Some(Self::Append(text))),
            Some("override") => Ok(Some(Self::Override(text))),
            _ => Err(RpcError::invalid("systemPrompt has an unknown mode")),
        }
    }
}

/// Everything `build_agent_builder` takes from the editor.
#[derive(Clone)]
pub struct HostSession {
    pub servers: HostServers,
    pub files: Option<Arc<dyn HostFiles>>,
    pub tools: Vec<Arc<dyn Tool>>,
    pub system: Option<SystemPrompt>,
    /// Whether the session is in plan mode, now.
    pub planning: Arc<AtomicBool>,
    /// The session itself, for the tools of plan mode.
    pub session: super::plan::Mine,
}

/// The `mcpServers` of a request as entries of the configuration.
pub fn servers(value: &Value, folder: &Path) -> Result<HostServers, RpcError> {
    let mut servers = BTreeMap::new();
    let none = Vec::new();
    let entries = match value {
        Value::Null => &none,
        Value::Array(entries) => entries,
        _ => return Err(RpcError::invalid("mcpServers is not a list")),
    };
    for entry in entries {
        let invalid = |what: &str| RpcError::invalid(format!("an MCP server has no valid {what}"));
        let text = |key: &str| {
            entry[key]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid(key))
        };
        let pairs = |key: &str| {
            let list = entry[key].as_array().ok_or_else(|| invalid(key))?;
            list.iter()
                .map(
                    |pair| match (pair["name"].as_str(), pair["value"].as_str()) {
                        (Some(name), Some(value)) => Ok((name.to_owned(), value.to_owned())),
                        _ => Err(invalid(key)),
                    },
                )
                .collect::<Result<Vec<_>, _>>()
        };
        let mut made = McpServerEntry {
            folder: Some(folder.to_path_buf()),
            literal: true,
            ..McpServerEntry::default()
        };
        match entry.get("type").and_then(Value::as_str) {
            None => {
                made.command = Some(text("command")?);
                let args = entry["args"].as_array().ok_or_else(|| invalid("args"))?;
                made.args = args
                    .iter()
                    .map(|arg| arg.as_str().map(str::to_owned))
                    .collect::<Option<_>>()
                    .ok_or_else(|| invalid("args"))?;
                made.env = pairs("env")?.into_iter().collect();
                // Not every value: a path would then be masked everywhere.
                for (name, value) in &made.env {
                    if agentos_core::secrets::is_secret_env_name(name) {
                        agentos_core::secrets::register(value);
                    }
                }
            }
            Some("http") => {
                made.transport = Some("http".into());
                made.url = Some(text("url")?);
                made.headers = pairs("headers")?.into_iter().collect();
                for value in made.headers.values() {
                    agentos_core::secrets::register(value);
                }
            }
            Some(other) => {
                return Err(RpcError::invalid(format!(
                    "MCP servers over {other:?} are not supported"
                )));
            }
        }
        servers.insert(free_name(&text("name")?, &servers), made);
    }
    Ok(HostServers {
        servers,
        folder: folder.to_path_buf(),
        listener: None,
    })
}

/// `name` in the letters a tool id may have, not used yet.
fn free_name(name: &str, used: &BTreeMap<String, McpServerEntry>) -> String {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    let name: String = name
        .chars()
        .map(|c| if allowed(c) { c } else { '-' })
        .collect();
    let name = if name.is_empty() {
        "server".into()
    } else {
        name
    };
    let (mut free, mut number) = (name.clone(), 1);
    while used.contains_key(&free) {
        number += 1;
        free = format!("{name}-{number}");
    }
    free
}

/// How long an editor may take over one file.
const FILE_LIMIT: Duration = Duration::from_secs(30);

/// Files through the editor.
pub struct EditorFiles {
    pub client: Client,
    pub session: String,
    pub reads: bool,
    pub writes: bool,
    /// The folder with its links resolved, as the tools name files.
    pub root: PathBuf,
    /// The same folder as the editor names it.
    pub cwd: PathBuf,
}

impl EditorFiles {
    fn named(&self, path: &Path) -> PathBuf {
        match path.strip_prefix(&self.root) {
            Ok(inside) => self.cwd.join(inside),
            Err(_) => path.to_path_buf(),
        }
    }
}

#[async_trait]
impl HostFiles for EditorFiles {
    async fn read(&self, path: &Path) -> Result<Option<String>, String> {
        if !self.reads {
            return Ok(None);
        }
        let params = json!({ "sessionId": self.session, "path": self.named(path) });
        let asked = self
            .client
            .request_within(FILE_LIMIT, "fs/read_text_file", &params);
        match asked.await {
            Ok(answer) => match answer["content"].as_str() {
                Some(text) => Ok(Some(text.to_owned())),
                None => Err("its answer has no content".into()),
            },
            Err(error) if error.code == NOT_FOUND => Ok(None),
            Err(error) => Err(error.message),
        }
    }

    async fn write(&self, path: &Path, text: &str) -> Result<bool, String> {
        if !self.writes {
            return Ok(false);
        }
        let params = json!({
            "sessionId": self.session, "path": self.named(path), "content": text,
        });
        let asked = self
            .client
            .request_within(FILE_LIMIT, "fs/write_text_file", &params);
        asked.await.map(|_| true).map_err(|error| error.message)
    }
}

/// Asks the person with a form of the editor.
pub struct AskUser {
    client: Client,
    session: String,
    schema: Value,
}

impl AskUser {
    pub fn new(client: Client, session: String) -> Self {
        Self {
            client,
            session,
            schema: json!({
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "One short question, written for the person to read.",
                    },
                    "options": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 2,
                        "maxItems": 6,
                        "description": "Optional: 2 to 6 short answers to choose from.",
                    },
                },
                "required": ["question"],
                "additionalProperties": false,
            }),
        }
    }
}

#[async_trait]
impl Tool for AskUser {
    fn name(&self) -> &str {
        "ask_user"
    }

    fn description(&self) -> &str {
        "Asks the person a question in the editor and waits for the answer. Use it only when you \
         need a decision or missing information and a wrong guess would be costly; otherwise \
         proceed on a reasonable assumption and say what you assumed. Never ask for passwords or \
         keys."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    fn repeatable(&self) -> bool {
        true
    }

    fn waits_for_person(&self) -> bool {
        true
    }

    /// A person may come back to it much later; cancelling ends it.
    fn timeout(&self) -> Duration {
        Duration::from_secs(24 * 60 * 60)
    }

    async fn execute(&self, input: &Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let question = input["question"].as_str().unwrap_or_default();
        let mut properties = json!({ "answer": { "type": "string", "title": "Answer" } });
        let mut required = vec!["answer"];
        if let Some(options) = input["options"].as_array() {
            properties["answer"]["enum"] = json!(options);
            properties["other"] = json!({ "type": "string", "title": "Another answer" });
            required.clear();
        }
        let params = json!({
            "sessionId": self.session,
            "mode": "form",
            "message": question,
            "requestedSchema": {
                "type": "object", "properties": properties, "required": required,
            },
        });
        let answer = self
            .client
            .request("elicitation/create", &params)
            .await
            .map_err(|error| ToolError::Execution(error.message))?;
        let said = ["other", "answer"].into_iter().find_map(|field| {
            let text = answer["content"][field].as_str()?.trim();
            (!text.is_empty()).then(|| text.to_owned())
        });
        match (answer["action"].as_str(), said) {
            (Some("accept"), Some(said)) => {
                Ok(ToolOutput::text(format!("The person answered: {said}")))
            }
            _ => Err(ToolError::Execution(
                "the person did not answer. Go on without it, or say what you need to know.".into(),
            )),
        }
    }
}

/// Whether plan mode lets this call run: it only looks.
pub fn only_looks(tool: &str, side_effect: SideEffect, input: &Value) -> bool {
    if tool == "shell" {
        let command = input["command"].as_str().unwrap_or_default();
        return input["background"] != true && agentos_tools::command_risk::is_read_only(command);
    }
    // A script reaches nothing but the tools the gate below decides about. A
    // page of the web still asks, as in the other modes.
    [
        agentos_codemode::tools::EXECUTE_TOOL_NAME,
        agentos_tools::web_fetch::WEB_FETCH,
    ]
    .contains(&tool)
        || side_effect == SideEffect::ReadOnly
}

/// Refuses every change but that of a spec while the session is in plan mode,
/// whatever the configuration allows.
pub struct PlanPolicy {
    pub planning: Arc<AtomicBool>,
    /// The folder of the session.
    pub root: PathBuf,
    pub otherwise: Arc<dyn PermissionPolicy>,
}

#[async_trait]
impl PermissionPolicy for PlanPolicy {
    async fn evaluate(&self, request: &PermissionRequest) -> Decision {
        if self.planning.load(Ordering::SeqCst)
            && !only_looks(&request.tool, request.side_effect, &request.input)
        {
            // The person reads the spec before anything follows from it, so
            // only a rule against it counts.
            return match super::plan::writes_spec(&request.tool, &request.input, &self.root) {
                true if self.otherwise.evaluate(request).await != Decision::Deny => Decision::Allow,
                _ => Decision::Deny,
            };
        }
        self.otherwise.evaluate(request).await
    }
}

/// The same for the tools of MCP servers.
pub struct PlanGate {
    pub planning: Arc<AtomicBool>,
    pub otherwise: GateRef,
}

#[async_trait]
impl McpCallGate for PlanGate {
    async fn authorize(&self, tool: &str, side_effect: SideEffect, input: &Value) -> Decision {
        if self.planning.load(Ordering::SeqCst) && side_effect != SideEffect::ReadOnly {
            return Decision::Deny;
        }
        self.otherwise.authorize(tool, side_effect, input).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: acp-server.R-022
    #[test]
    fn servers_of_the_editor_are_taken_as_they_are() {
        let made = servers(
            &json!([
                { "name": "my tools", "command": "/bin/x", "args": ["-v"],
                  "env": [{ "name": "K", "value": "${HOME}" }] },
                { "name": "my.tools", "command": "/bin/y", "args": [], "env": [] },
                { "type": "http", "name": "web", "url": "https://x.test",
                  "headers": [{ "name": "A", "value": "b" }] },
            ]),
            Path::new("/w"),
        )
        .unwrap();
        let names: Vec<_> = made.servers.keys().collect();
        assert_eq!(names, ["my-tools", "my-tools-2", "web"]);
        let first = &made.servers["my-tools"];
        assert!(first.literal && first.folder.as_deref() == Some(Path::new("/w")));
        // Not the environment of this process.
        assert_eq!(first.env["K"], "${HOME}");
        for wrong in [
            json!([{ "name": "x" }]),
            json!([{ "type": "sse", "name": "x", "url": "u", "headers": [] }]),
            json!({}),
        ] {
            assert!(servers(&wrong, Path::new("/w")).is_err(), "{wrong}");
        }
    }

    #[test]
    fn plan_mode_lets_only_reading_commands_run() {
        let shell = |input: Value| only_looks("shell", SideEffect::ExternalProcess, &input);
        assert!(shell(json!({ "command": "ls -la" })));
        assert!(!shell(json!({ "command": "ls -la", "background": true })));
        assert!(!shell(json!({ "command": "touch a" })));
        assert!(only_looks("web_fetch", SideEffect::Network, &json!({})));
        assert!(!only_looks(
            "write_file",
            SideEffect::MutatesWorkspace,
            &json!({})
        ));
    }
}
