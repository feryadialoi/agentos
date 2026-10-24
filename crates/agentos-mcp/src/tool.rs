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
        })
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
        SideEffect::ExternalProcess
    }

    fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(crate::REQUEST_TIMEOUT_MS + 5_000)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let arguments = input.clone();
        let call = async { self.client.call_tool(&self.raw_name, arguments).await };
        tokio::pin!(call);
        // Race against the caller's cancellation: a cancelled call returns
        // promptly as `Cancelled` (same pattern as the shell tool). The
        // abandoned request loses its pending entry, so any late reply is
        // dropped by the multiplexer's reader; the server itself stays up
        // for concurrent callers on the same connection.
        let result = tokio::select! {
            response = &mut call => {
                response.map_err(|error| ToolError::Execution(error.to_string()))?
            }
            _ = ctx.cancellation.cancelled() => {
                return Err(ToolError::Cancelled);
            }
        };

        // MCP tool results carry content blocks; concatenate text parts.
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut text = String::new();
        if let Some(content) = result.get("content").and_then(Value::as_array) {
            for block in content {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(part) = block.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(part);
                        }
                    }
                    Some(other) => {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&format!("[unsupported content type: {other}]"));
                    }
                    _ => {}
                }
            }
        }
        if is_error {
            // Tool-level errors from the server become `is_error` results
            // for the model — never silently converted into successes.
            let (text, _) = truncate_text(&text, MAX_CONTENT_BYTES);
            return Err(ToolError::Execution(format!(
                "mcp tool reported error: {text}"
            )));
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
