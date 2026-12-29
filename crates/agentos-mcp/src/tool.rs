//! Tool adapters presenting MCP servers' tools through the standard
//! `Tool` trait — same registry validation, permissions, and audit path
//! as built-in tools.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use agentos_tools::trunc::truncate_text;

use crate::McpError;
use crate::client::Client;

/// Byte cap on assembled MCP tool content handed to the model/context.
const MAX_CONTENT_BYTES: usize = 128 * 1024;
/// Byte cap on the raw server result embedded in metadata.
const MAX_RAW_RESULT_BYTES: usize = 32 * 1024;

/// One MCP tool exposed as an AgentOS tool.
#[derive(Clone)]
pub struct McpToolAdapter {
    client: Arc<Client>,
    /// Raw server-side tool name (used in `tools/call` params).
    raw_name: String,
    /// Qualified name exposed to the model and registry:
    /// `mcp_<server>_<tool>`, preventing collisions across servers and
    /// with built-in tools.
    qualified_name: String,
    description: String,
    schema: Value,
    /// The server's `annotations.readOnlyHint`: lets a call be re-sent once
    /// after a lost connection. It is the server's own claim, so it changes
    /// permissions only for a server the operator trusts with it.
    read_only_hint: bool,
    trust_read_only: bool,
}

/// Failure-class tag on `ToolError::Execution` messages: `[kind] detail`.
/// [`failure_kind`] is the matching parser, so code callers can branch on
/// the class while the text stays readable for a model in direct mode.
fn tagged_failure(kind: &str, detail: &str) -> ToolError {
    ToolError::Execution(format!("[{kind}] {detail}"))
}

/// Splits a message written by this adapter into its failure class and
/// detail; `None` for any other message.
pub fn failure_kind(message: &str) -> Option<(&str, &str)> {
    let (kind, detail) = message.strip_prefix('[')?.split_once("] ")?;
    let known = [
        TOOL_ERROR_KIND,
        "needs_auth",
        "not_delivered",
        "disconnected",
        "timeout",
        "server_error",
        "protocol",
    ];
    known.contains(&kind).then_some((kind, detail))
}

/// Failure class of a result the tool itself returned with `isError`.
const TOOL_ERROR_KIND: &str = "tool_error";

/// The message a caller acts on for one transport-level failure.
fn transport_failure(error: &McpError) -> ToolError {
    let detail = if error.kind() == "needs_auth" {
        format!("{error}; an operator can run /mcp login")
    } else if error.outcome_unknown() {
        format!(
            "{error}; the server may already have acted on this call, so check before repeating it"
        )
    } else {
        error.to_string()
    };
    tagged_failure(error.kind(), &detail)
}

/// Readable text for one MCP result: every content block is represented,
/// so a non-text block is visible as a labelled placeholder, never dropped.
fn render_content(result: &Value) -> String {
    let mut parts: Vec<String> = result
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| blocks.iter().filter_map(render_block).collect())
        .unwrap_or_default();
    if parts.is_empty() {
        if let Some(structured) = result.get("structuredContent") {
            parts.push(structured.to_string());
        }
    }
    parts.join("\n")
}

fn render_block(block: &Value) -> Option<String> {
    let str_field = |key: &str| block.get(key).and_then(Value::as_str);
    match str_field("type")? {
        "text" => str_field("text").map(str::to_owned),
        kind @ ("image" | "audio") => Some(binary_placeholder(
            kind,
            str_field("mimeType"),
            str_field("data"),
        )),
        "resource" => {
            let resource = block.get("resource")?;
            let field = |key: &str| resource.get(key).and_then(Value::as_str);
            let uri = field("uri").unwrap_or("unknown uri");
            Some(match field("text") {
                Some(text) => format!("[resource {uri}]\n{text}"),
                None => format!(
                    "{} from {uri}",
                    binary_placeholder("resource", field("mimeType"), field("blob"))
                ),
            })
        }
        "resource_link" => Some(format!(
            "[resource link: {} ({})]",
            str_field("uri").unwrap_or("unknown uri"),
            str_field("name").unwrap_or("unnamed"),
        )),
        other => Some(format!("[unsupported content type: {other}]")),
    }
}

/// Binary payloads stay out of the text channel (base64 would only burn
/// context); the label says what was returned and how large it was.
fn binary_placeholder(kind: &str, mime: Option<&str>, base64: Option<&str>) -> String {
    let bytes = base64.map_or(0, |data| data.len() / 4 * 3);
    format!(
        "[{kind} content omitted: {}, about {bytes} bytes; binary data is not shown as text]",
        mime.unwrap_or("unknown type")
    )
}

impl McpToolAdapter {
    /// Builds one adapter from a server's `tools/list` descriptor.
    pub fn from_descriptor(client: Arc<Client>, descriptor: &Value) -> Result<Self, McpError> {
        let raw_name = descriptor
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| McpError::Protocol("tool descriptor missing name".into()))?;
        let description = descriptor
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let schema = descriptor
            .get("inputSchema")
            .cloned()
            // MCP tools without a schema take no input; a permissive empty
            // object keeps validation working.
            .unwrap_or_else(|| serde_json::json!({"type": "object"}));
        Ok(Self {
            qualified_name: format!("mcp_{}_{}", client.server_name(), raw_name),
            client,
            raw_name: raw_name.to_owned(),
            description: description.to_owned(),
            schema,
            read_only_hint: descriptor
                .pointer("/annotations/readOnlyHint")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            trust_read_only: false,
        })
    }

    /// Counts the tool as read-only when its server says so. Only for a
    /// server the operator named as trusted (`trustReadOnly`).
    pub fn trusting_read_only(mut self, trust: bool) -> Self {
        self.trust_read_only = trust;
        self
    }

    /// Registry-unique name shown to the model and the registry.
    pub fn qualified_name(&self) -> &str {
        &self.qualified_name
    }
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn name(&self) -> &str {
        &self.qualified_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        // Conservative: every remote tool is treated as an external
        // process; permissions must approve these calls explicitly.
        if self.trust_read_only && self.read_only_hint {
            return SideEffect::ReadOnly;
        }
        SideEffect::ExternalProcess
    }

    fn repeatable(&self) -> bool {
        self.trust_read_only && self.read_only_hint
    }

    fn timeout(&self) -> std::time::Duration {
        // The client's own deadline fires first and reports the real cause;
        // this outer limit honors a per-server override in either direction.
        self.client.tool_call_timeout() + std::time::Duration::from_secs(5)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let arguments = input.clone();
        let call = async {
            if self.read_only_hint {
                self.client
                    .call_read_only_tool(&self.raw_name, arguments)
                    .await
            } else {
                self.client.call_tool(&self.raw_name, arguments).await
            }
        };
        tokio::pin!(call);
        // Race against the caller's cancellation: a cancelled call returns
        // promptly as `Cancelled` (same pattern as the shell tool). The
        // abandoned request loses its pending entry, so any late reply is
        // dropped by the multiplexer's reader; the server itself stays up
        // for concurrent callers on the same connection. Dropping the call
        // sends `notifications/cancelled` so the server can stop the work.
        let result = tokio::select! {
            response = &mut call => {
                response.map_err(|error| transport_failure(&error))?
            }
            _ = ctx.cancellation.cancelled() => {
                return Err(ToolError::Cancelled);
            }
        };

        // MCP tool results carry content blocks; render each to text.
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = render_content(&result);
        if is_error {
            // Tool-level errors from the server become `is_error` results
            // for the model — never silently converted into successes.
            let (text, _) = truncate_text(&text, MAX_CONTENT_BYTES);
            return Err(tagged_failure(
                TOOL_ERROR_KIND,
                &format!("mcp tool reported error: {text}"),
            ));
        }
        // Third-party output is untrusted and can be arbitrarily large: cap
        // both the assembled content and the raw result so neither the
        // context window nor the metadata balloon.
        let (content, truncated) = truncate_text(&text, MAX_CONTENT_BYTES);
        let raw = serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_owned());
        let (raw_json, raw_truncated) = truncate_text(&raw, MAX_RAW_RESULT_BYTES);
        let truncated = truncated || raw_truncated;
        if truncated {
            return Ok(ToolOutput {
                content,
                metadata: Some(serde_json::json!({
                    "mcp_server": self.client.server_name(),
                    "mcp_output_truncated": true,
                    // Lossy JSON string on truncation: keeps the metadata
                    // object bounded without inventing a nested read model.
                    "raw_result": raw_json,
                    "raw_result_truncated": true,
                })),
            });
        }
        Ok(ToolOutput {
            content,
            metadata: Some(serde_json::json!({
                "mcp_server": self.client.server_name(),
                "mcp_output_truncated": false,
                "raw_result": result,
            })),
        })
    }
}
