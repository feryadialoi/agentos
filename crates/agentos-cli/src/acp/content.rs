//! The prompt of the editor as text for the model, and a stored conversation
//! as updates for the editor.

use std::path::{Path, PathBuf};

use agentos_core::message::{ContentBlock, Message, Role};
use base64::Engine as _;
use serde_json::{Value, json};

use super::describe;
use super::mail::Letter;
use super::rpc::RpcError;

pub use agentos::extensions::ATTACHED;
const ATTACHED_END: &str = "\n</attached-by-the-editor>";

/// The part of a stored user message that the person wrote.
pub fn written(text: &str) -> &str {
    text.split_once(ATTACHED).map_or(text, |(text, _)| text)
}

#[derive(Debug, Default)]
pub struct Prompt {
    /// What the person wrote, with attached files named in it.
    pub written: String,
    pub attached: Vec<String>,
    pub images: Vec<ContentBlock>,
}

impl Prompt {
    pub fn read(blocks: &[Value], cwd: &Path) -> Result<Self, RpcError> {
        let mut prompt = Self::default();
        let mut after_text = false;
        for block in blocks {
            let text = |value: &Value, key: &str| {
                value[key].as_str().map(str::to_owned).ok_or_else(|| {
                    RpcError::invalid(format!("a content block has no text field {key:?}"))
                })
            };
            let is_text = block["type"] == "text";
            match block["type"].as_str() {
                Some("text") => {
                    if after_text {
                        prompt.written.push('\n');
                    }
                    // The marker has one meaning only.
                    let said = text(block, "text")?.replace(ATTACHED.trim(), "");
                    prompt.written.push_str(&said);
                }
                Some("resource_link") => {
                    let place = Place::of(&text(block, "uri")?, cwd);
                    let name = text(block, "name")?;
                    prompt.written.push_str(&place.mention(&name));
                }
                Some("resource") => prompt.embedded(&block["resource"], cwd)?,
                Some("image") => {
                    let (data, kind) = (text(block, "data")?, text(block, "mimeType")?);
                    prompt.image(&data, kind)?;
                }
                Some(other) => {
                    return Err(RpcError::invalid(format!(
                        "content of type {other:?} is not supported"
                    )));
                }
                None => return Err(RpcError::invalid("a content block has no type")),
            }
            after_text = is_text;
        }
        if prompt.written.trim().is_empty() && !prompt.images.is_empty() {
            prompt.written = "[image]".into();
        }
        if prompt.written.trim().is_empty() {
            return Err(RpcError::invalid("the prompt is empty"));
        }
        Ok(prompt)
    }

    fn image(&mut self, data: &str, media_type: String) -> Result<(), RpcError> {
        let data = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| RpcError::invalid("the data of an image is not base64"))?;
        self.images.push(ContentBlock::Image { media_type, data });
        Ok(())
    }

    fn embedded(&mut self, resource: &Value, cwd: &Path) -> Result<(), RpcError> {
        let Some(uri) = resource["uri"].as_str() else {
            return Err(RpcError::invalid("an embedded resource has no uri"));
        };
        let place = Place::of(uri, cwd);
        let mention = place.mention(uri);
        if let Some(text) = resource["text"].as_str() {
            self.attached.push(format!(
                "<file name={:?}>\n{text}\n</file>",
                mention.trim_start_matches('@')
            ));
        } else if let Some(blob) = resource["blob"].as_str() {
            match resource["mimeType"].as_str() {
                Some(kind) if kind.starts_with("image/") => self.image(blob, kind.to_owned())?,
                _ => self.attached.push(format!(
                    "{mention} is a binary file; its content is left out."
                )),
            }
        } else {
            return Err(RpcError::invalid("an embedded resource has no content"));
        }
        self.written.push_str(&mention);
        Ok(())
    }

    /// The user message for the model and the store.
    pub fn message(&self) -> String {
        if self.attached.is_empty() {
            return self.written.clone();
        }
        format!(
            "{}{ATTACHED}{}{ATTACHED_END}",
            self.written,
            self.attached.join("\n")
        )
    }
}

/// Where a URI points.
enum Place {
    File {
        shown: String,
        /// `L10:20` of `file:///a.rs#L10:20`.
        lines: Option<String>,
    },
    Elsewhere(String),
}

impl Place {
    fn of(uri: &str, cwd: &Path) -> Self {
        let Some(path) = uri.strip_prefix("file://") else {
            return Self::Elsewhere(uri.to_owned());
        };
        let (path, lines) = match path.split_once('#') {
            Some((path, lines)) => (path, Some(lines.to_owned())),
            None => (path, None),
        };
        let path = PathBuf::from(percent_decoded(path));
        let inside = path.strip_prefix(cwd).ok().map(Path::to_path_buf);
        let inside = inside.or_else(|| {
            // Through a link such as /tmp on macOS.
            let real = path.canonicalize().ok()?;
            let folder = cwd.canonicalize().ok()?;
            real.strip_prefix(folder).ok().map(Path::to_path_buf)
        });
        let shown = match &inside {
            Some(inside) if inside.as_os_str().is_empty() => ".".to_owned(),
            Some(inside) => inside.display().to_string(),
            None => path.display().to_string(),
        };
        Self::File { shown, lines }
    }

    /// How the text of the prompt names it.
    fn mention(&self, name: &str) -> String {
        match self {
            Self::File { shown, lines: None } => format!("@{shown}"),
            Self::File {
                shown,
                lines: Some(lines),
            } => format!("@{shown}#{lines}"),
            Self::Elsewhere(uri) if uri == name => uri.clone(),
            Self::Elsewhere(uri) => format!("[{name}]({uri})"),
        }
    }
}

fn percent_decoded(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let code = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match code {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// The conversation as the updates that show it, without what the runtime
/// wrote for the model.
pub fn replay(messages: &[Message], cwd: &Path, plan_updates: bool) -> Vec<Value> {
    let mut out = Vec::new();
    let mut plan = None;
    let mut open: Vec<(String, String, Value)> = Vec::new();
    for message in messages {
        let message_id = uuid::Uuid::new_v4().to_string();
        let has_results = message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }));
        for block in &message.content {
            match block {
                ContentBlock::Text { text } if message.role == Role::Assistant => {
                    if !text.is_empty() {
                        out.push(json!({
                            "sessionUpdate": "agent_message_chunk",
                            "messageId": message_id,
                            "content": text_block(text),
                        }));
                    }
                }
                ContentBlock::Text { text } => {
                    out.extend(letters(text).iter().map(Letter::update));
                    let Some(text) = persons_text(text, has_results) else {
                        continue;
                    };
                    out.push(json!({
                        "sessionUpdate": "user_message_chunk",
                        "messageId": message_id,
                        "content": text_block(text),
                    }));
                }
                ContentBlock::Image { media_type, data } => out.push(json!({
                    "sessionUpdate": "user_message_chunk",
                    "messageId": message_id,
                    "content": {
                        "type": "image",
                        "mimeType": media_type,
                        "data": base64::engine::general_purpose::STANDARD.encode(data),
                    },
                })),
                ContentBlock::ToolUse { id, name, input } => {
                    if let Some(entries) = describe::plan(name, input) {
                        plan = Some(entries);
                        continue;
                    }
                    let id = id.to_string();
                    let mut update = describe::call(&id, name, input, cwd);
                    update["sessionUpdate"] = json!("tool_call");
                    update["status"] = json!("in_progress");
                    if let Some(change) = describe::change_in_input(name, input, cwd) {
                        update["content"] = json!([change]);
                    }
                    out.push(update);
                    open.push((id, name.clone(), input.clone()));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    let id = tool_use_id.to_string();
                    let Some(at) = open.iter().position(|(open, ..)| *open == id) else {
                        continue;
                    };
                    let (_, name, input) = open.swap_remove(at);
                    out.push(describe::ended(
                        &id,
                        &name,
                        content,
                        *is_error,
                        describe::change_in_input(&name, &input, cwd),
                    ));
                }
            }
        }
    }
    // Cut off before their results were stored.
    for (id, name, input) in open {
        let change = describe::change_in_input(&name, &input, cwd);
        out.push(describe::ended(&id, &name, "Cut off.", true, change));
    }
    if let Some(entries) = plan {
        out.push(describe::plan_update(&entries, plan_updates));
    }
    out
}

/// What other agents said in this text, never read from the words of the
/// person.
pub fn letters(text: &str) -> Vec<Letter> {
    let beside = text.split_once(ATTACHED).map(|(_, beside)| beside);
    let beside = beside.or_else(|| text.strip_prefix(agentos::STEERED_PREFIX));
    beside.map(Letter::all_in).unwrap_or_default()
}

/// Whether a finish check, a hook, `/compact` or a tool call that ended late
/// made this message, which the model gets in the role of the person.
pub fn is_of_runtime(text: &str) -> bool {
    text.starts_with("<finish-check>")
        || text.starts_with(agentos::LATE_RESULT)
        || text.starts_with(agentos_core::hooks::FOR_MODEL)
        || text.starts_with(agentos::COMPACTED)
}

/// What the person said in this text; `None` when the runtime wrote it.
pub fn persons_text(text: &str, beside_results: bool) -> Option<&str> {
    if let Some(steered) = text.strip_prefix(agentos::STEERED_PREFIX) {
        let steered = steered.trim_end_matches("\n</message-while-working>");
        return letters(text).is_empty().then(|| written(steered));
    }
    if beside_results || is_of_runtime(text) {
        return None;
    }
    Some(written(text)).filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(blocks: Value) -> Result<Prompt, RpcError> {
        Prompt::read(blocks.as_array().unwrap(), Path::new("/work/my project"))
    }

    // spec: acp-server.R-009
    #[test]
    fn a_file_inside_the_folder_is_named_by_its_relative_path() {
        let prompt = read(json!([
            { "type": "text", "text": "explain " },
            { "type": "resource_link", "name": "a.rs",
              "uri": "file:///work/my%20project/src/a.rs#L3:9" },
            { "type": "text", "text": " and " },
            { "type": "resource",
              "resource": { "uri": "file:///elsewhere/b.md", "text": "inside b" } },
        ]))
        .unwrap();
        assert_eq!(
            prompt.written,
            "explain @src/a.rs#L3:9 and @/elsewhere/b.md"
        );
        let message = prompt.message();
        assert!(message.contains("<file name=\"/elsewhere/b.md\">\ninside b\n</file>"));
        assert_eq!(written(&message), prompt.written);
    }

    #[test]
    fn what_cannot_be_read_is_refused() {
        for blocks in [
            json!([]),
            json!([{ "type": "text", "text": " " }]),
            json!([{ "type": "audio", "data": "", "mimeType": "audio/wav" }]),
            json!([{ "type": "image", "data": "%%", "mimeType": "image/png" }]),
            json!([{ "text": "no type" }]),
        ] {
            assert_eq!(
                read(blocks).unwrap_err().code,
                super::super::rpc::INVALID_PARAMS
            );
        }
    }

    // spec: acp-server.R-006
    #[test]
    fn a_replay_leaves_out_what_the_runtime_wrote() {
        let mut results = Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: "1".into(),
            content: "text of a".into(),
            is_error: false,
        }]);
        results.content.push(ContentBlock::Text {
            text: "<system-note>b1 ended</system-note>".into(),
        });
        let shown = replay(
            &[
                Message::user_text(format!("hi{ATTACHED}secret plan{ATTACHED_END}")),
                Message::assistant(vec![
                    ContentBlock::Text {
                        text: "looking".into(),
                    },
                    ContentBlock::ToolUse {
                        id: "1".into(),
                        name: "read_file".into(),
                        input: json!({ "path": "a" }),
                    },
                ]),
                results,
                Message::user_text("<finish-check>\nrun it\n</finish-check>"),
                Message::user_text("<late-result>\nfound it\n</late-result>"),
            ],
            Path::new("/w"),
            false,
        );
        let kinds: Vec<_> = shown.iter().map(|u| &u["sessionUpdate"]).collect();
        assert_eq!(
            kinds,
            [
                "user_message_chunk",
                "agent_message_chunk",
                "tool_call",
                "tool_call_update"
            ]
        );
        assert_eq!(shown[0]["content"]["text"], "hi");
        assert_eq!(shown[3]["status"], "completed");
        let all = json!(shown).to_string();
        assert!(!all.contains("b1 ended") && !all.contains("secret plan"));
    }
}
