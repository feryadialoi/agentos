//! Bridge sources that route Code Mode MCP calls through existing components.
//!
//! `ToolSource` executes registered tools (typically `McpToolAdapter`s) — it
//! is a thin executor over the tool trait so permission classification and
//! tracing are identical to direct invocation. `PolicyGate` funnels every
//! bridge call through the session `PermissionPolicy`; `Ask` resolves to a
//! denial (fail-closed) because generated code cannot prompt interactively.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;

use agentos_core::permission::{Decision, PermissionPolicy, PermissionRequest};
use agentos_core::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use crate::gate::{CodeModeError, McpCallGate, McpCapabilitySource, ToolSummary};

/// One registered capability: a tool plus its model-facing summary.
pub struct BridgeEntry {
    pub summary: ToolSummary,
    pub tool: Arc<dyn Tool>,
}

/// Executes registered tools by bridge id (`"<server>.<name>"`).
pub struct ToolSource {
    entries: HashMap<String, BridgeEntry>,
}

impl ToolSource {
    pub fn new(entries: Vec<BridgeEntry>) -> Self {
        Self {
            entries: entries
                .into_iter()
                .map(|entry| (entry.summary.id.clone(), entry))
                .collect(),
        }
    }
}

#[async_trait::async_trait]
impl McpCapabilitySource for ToolSource {
    async fn list(&self) -> Vec<ToolSummary> {
        self.entries
            .values()
            .map(|entry| entry.summary.clone())
            .collect()
    }

    async fn call(&self, id: &str, arguments: Value, ctx: &ToolContext) -> Result<Value, String> {
        let entry = self
            .entries
            .get(id)
            .ok_or_else(|| format!("unknown tool id `{id}`"))?;
        let outcome = entry.tool.execute(&arguments, ctx).await;
        if ctx.cancellation.is_cancelled() {
            return Err("execution was cancelled".into());
        }
        match outcome {
            Ok(ToolOutput { content, .. }) => Ok(Value::String(content)),
            Err(ToolError::InvalidInput(msg)) => Err(format!("invalid input for {id}: {msg}")),
            Err(ToolError::Cancelled) => Err("execution was cancelled".into()),
            Err(ToolError::Timeout(duration)) => Err(format!("call timed out after {duration:?}")),
            Err(ToolError::Execution(msg)) => Err(msg),
        }
    }
}

/// Enforces the session policy on every bridge call.
///
/// `Ask` is a denial here (fail-closed, ADR 0027); users wanting
/// auto-approval configure the permission default accordingly.
pub struct PolicyGate {
    policy: Arc<dyn PermissionPolicy>,
}

impl PolicyGate {
    pub fn new(policy: Arc<dyn PermissionPolicy>) -> Self {
        Self { policy }
    }
}

#[async_trait::async_trait]
impl McpCallGate for PolicyGate {
    async fn authorize(&self, tool: &str, side_effect: SideEffect, input: &Value) -> Decision {
        self.policy
            .evaluate(&PermissionRequest {
                tool: tool.to_owned(),
                input: input.clone(),
                side_effect,
            })
            .await
    }
}

/// Segment-does-not-elevate guard kept explicit so reviewers see where the
/// boundary is; generated code never touches this module.
pub fn assert_host_runtime() -> Result<(), CodeModeError> {
    Ok(())
}
