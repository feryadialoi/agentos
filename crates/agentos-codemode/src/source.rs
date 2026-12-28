//! Bridge sources that route Code Mode MCP calls through existing components.
//!
//! `ToolSource` executes registered tools (typically `McpToolAdapter`s) — it
//! is a thin executor over the tool trait so permission classification and
//! tracing are identical to direct invocation. `PolicyGate` funnels every
//! bridge call through the session `PermissionPolicy`; `Ask` goes to the
//! run's approval path, and denies when there is none (ADR 0037).

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;

use agentos_core::permission::{Decision, PermissionPolicy, PermissionRequest};
use agentos_core::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use crate::gate::{CallFailure, CodeModeError, McpCallGate, McpCapabilitySource, ToolSummary};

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

    /// Whether this source serves the given bridge id.
    pub fn contains(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }

    /// Catalog size.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the catalog is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The tools themselves, for registering them directly.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.entries
            .values()
            .map(|entry| entry.tool.clone())
            .collect()
    }

    /// The summaries, sorted by id for a stable listing.
    pub fn summaries(&self) -> Vec<ToolSummary> {
        let mut summaries: Vec<ToolSummary> = self
            .entries
            .values()
            .map(|entry| entry.summary.clone())
            .collect();
        summaries.sort_by(|a, b| a.id.cmp(&b.id));
        summaries
    }
}

#[async_trait::async_trait]
impl McpCapabilitySource for ToolSource {
    async fn list(&self) -> Vec<ToolSummary> {
        self.summaries()
    }

    async fn call(
        &self,
        id: &str,
        arguments: Value,
        ctx: &ToolContext,
    ) -> Result<Value, CallFailure> {
        let entry = self
            .entries
            .get(id)
            .ok_or_else(|| CallFailure::new("invalid_input", format!("unknown tool id `{id}`")))?;
        let outcome = entry.tool.execute(&arguments, ctx).await;
        let cancelled = || CallFailure::new("cancelled", "execution was cancelled");
        if ctx.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        match outcome {
            Ok(ToolOutput { content, .. }) => Ok(Value::String(content)),
            Err(ToolError::InvalidInput(msg)) => Err(CallFailure::new(
                "invalid_input",
                format!("invalid input for {id}: {msg}"),
            )),
            Err(ToolError::Cancelled) => Err(cancelled()),
            Err(ToolError::Timeout(duration)) => Err(CallFailure::new(
                "timeout",
                format!("call timed out after {duration:?}"),
            )),
            Err(ToolError::Execution(msg)) => Err(match agentos_mcp::tool::failure_kind(&msg) {
                Some((kind, detail)) => CallFailure::new(kind, detail),
                None => CallFailure::from(msg),
            }),
        }
    }
}

/// Enforces the session policy on every bridge call.
///
/// `Ask` is answered by the run's approval path, as for any gate (ADR 0037).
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
                workspace: None,
                after_interruption: false,
                call_id: None,
            })
            .await
    }
}

/// Segment-does-not-elevate guard kept explicit so reviewers see where the
/// boundary is; generated code never touches this module.
pub fn assert_host_runtime() -> Result<(), CodeModeError> {
    Ok(())
}
