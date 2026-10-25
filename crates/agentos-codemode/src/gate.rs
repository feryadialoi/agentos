//! Security boundary types for Code Mode (ADR 0027).

use std::sync::Arc;

use thiserror::Error;

use agentos_core::SideEffect;
use agentos_core::permission::Decision;

/// Shape of a listed MCP tool as surfaced to generated code.
#[derive(Debug, Clone)]
pub struct ToolSummary {
    /// Stable identifier: `"<server>.<tool>"`.
    pub id: String,
    /// MCP server that provides the tool (`""` when the bridge is single-server).
    pub server: String,
    /// Server-local tool name.
    pub name: String,
    /// Human-readable description.
    pub description: String,
    /// Coarse side-effect class, used for permission mapping.
    pub side_effect: SideEffect,
    /// JSON Schema of the input object.
    pub input_schema: serde_json::Value,
}

/// Enforced by the host on every underlying MCP invocation.
///
/// The isolate can never reach MCP directly; every call funnels through this
/// gate. `Decision::Ask` resolves to **deny** (fail closed) because generated
/// code cannot take an interactive approval in-flight; sessions that want
/// auto-approval must configure policy accordingly.
#[async_trait::async_trait]
pub trait McpCallGate: Send + Sync {
    /// Authorize one invocation.
    async fn authorize(
        &self,
        tool: &str,
        side_effect: SideEffect,
        input: &serde_json::Value,
    ) -> Decision;
}

/// Gate that allows everything — for trusted in-process hosts and tests.
#[derive(Debug, Default, Copy, Clone)]
pub struct AllowAllGate;

#[async_trait::async_trait]
impl McpCallGate for AllowAllGate {
    async fn authorize(
        &self,
        _tool: &str,
        _side: SideEffect,
        _input: &serde_json::Value,
    ) -> Decision {
        Decision::Allow
    }
}

/// Gate that denies everything — fail-closed default.
#[derive(Debug, Default, Copy, Clone)]
pub struct DenyAllGate;

#[async_trait::async_trait]
impl McpCallGate for DenyAllGate {
    async fn authorize(
        &self,
        _tool: &str,
        _side: SideEffect,
        _input: &serde_json::Value,
    ) -> Decision {
        Decision::Deny
    }
}

/// Host-handled entry point to the capability catalog.
#[async_trait::async_trait]
pub trait McpCapabilitySource: Send + Sync {
    /// Full tool catalog for connected servers.
    async fn list(&self) -> Vec<ToolSummary>;
    /// Underlying tool calls made by the runtime.
    async fn call(
        &self,
        global_tool_id: &str,
        arguments: serde_json::Value,
        ctx: &agentos_core::ToolContext,
    ) -> Result<serde_json::Value, String>;
}

#[derive(Error, Debug)]
pub enum CodeModeError {
    #[error("execution exceeded time limit of {limit_ms}ms")]
    Timeout { limit_ms: u64 },
    #[error("script hit the runtime memory limit of {limit_bytes} bytes")]
    MemoryLimit { limit_bytes: usize },
    #[error("script was cancelled")]
    Cancelled,
    #[error("script error: {0}")]
    Script(String),
    #[error("output exceeded {max_bytes} bytes")]
    OutputLimit { max_bytes: usize },
    #[error("mcp permission denied for {tool}: {reason}")]
    PermissionDenied { tool: String, reason: String },
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl CodeModeError {
    /// Error class recorded in traces; keeps redaction concerns out of enum
    /// variants.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Timeout { .. } => "timeout",
            Self::MemoryLimit { .. } => "memory_limit",
            Self::Cancelled => "cancelled",
            Self::Script(_) => "script_error",
            Self::OutputLimit { .. } => "output_limit",
            Self::PermissionDenied { .. } => "permission_denied",
            Self::InvalidInput(_) => "invalid_input",
            Self::Internal(_) => "internal",
        }
    }
}

pub type GateRef = Arc<dyn McpCallGate>;

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_core::SideEffect;
    use serde_json::json;

    #[tokio::test]
    async fn deny_all_gate_denies() {
        let d = DenyAllGate
            .authorize("github.search", SideEffect::ReadOnly, &json!({}))
            .await;
        assert!(matches!(d, Decision::Deny));
    }

    #[test]
    fn error_kinds_are_stable() {
        assert_eq!(CodeModeError::Timeout { limit_ms: 1 }.kind(), "timeout");
        assert_eq!(
            CodeModeError::PermissionDenied {
                tool: "t".into(),
                reason: "x".into()
            }
            .kind(),
            "permission_denied"
        );
    }
}
