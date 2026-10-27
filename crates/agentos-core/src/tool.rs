//! The [`Tool`] trait and its execution contract.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

/// How a tool affects the world. Used by permission policies to classify
/// operations without knowing individual tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffect {
    /// The tool only observes state (reads).
    ReadOnly,
    /// The tool mutates files inside the workspace.
    MutatesWorkspace,
    /// The tool spawns or controls external processes.
    ExternalProcess,
    /// The tool reaches the network.
    Network,
}

impl SideEffect {
    /// Whether the built-in default policy asks for approval.
    pub fn requires_approval_default(&self) -> bool {
        !matches!(self, SideEffect::ReadOnly)
    }
}

/// Execution context handed to a tool.
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// Canonical workspace root; tools must not escape it.
    pub workspace: std::path::PathBuf,
    /// Cooperative cancellation signal for this execution.
    ///
    /// Tools that run long operations should poll or select against this
    /// token. Dropping the returned future also aborts execution, so tools
    /// must be cancellation-safe at await points.
    pub cancellation: CancellationToken,
}

/// Successful tool output delivered back to the model.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolOutput {
    /// Text representation of the tool result.
    pub content: String,
    /// Optional structured metadata (not sent to the model by default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

impl ToolOutput {
    /// Builds a text-only output.
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            metadata: None,
        }
    }
}

/// Errors raised while executing a tool.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("execution cancelled")]
    Cancelled,
    #[error("execution timed out after {0:?}")]
    Timeout(Duration),
    #[error("{0}")]
    Execution(String),
}

impl From<std::io::Error> for ToolError {
    fn from(error: std::io::Error) -> Self {
        ToolError::Execution(error.to_string())
    }
}

/// An executable tool available to agents.
///
/// Implementations own their input schema (JSON Schema draft 2020-12) and
/// are responsible for their own workspace containment and cancellation
/// behavior; the runtime additionally validates inputs against the schema
/// and enforces the timeout returned by [`Tool::timeout`].
#[async_trait::async_trait]
pub trait Tool: Send + Sync {
    /// Unique, stable tool name as exposed to the model.
    fn name(&self) -> &str;

    /// Human- and model-facing description.
    fn description(&self) -> &str;

    /// JSON Schema of the input object.
    fn input_schema(&self) -> &serde_json::Value;

    /// Side-effect classification used by permission policies.
    fn side_effect(&self) -> SideEffect;

    /// Performs cheap, side-effect-free semantic validation before the
    /// permission policy runs. Invalid calls are returned to the model as
    /// tool errors and must never produce an approval prompt.
    fn validate_input(&self, _input: &serde_json::Value) -> Result<(), ToolError> {
        Ok(())
    }

    /// Maximum execution duration before the runtime aborts the tool.
    fn timeout(&self) -> Duration {
        Duration::from_secs(120)
    }

    /// Executes the tool.
    ///
    /// Returning `Err` marks the tool result as an error for the model;
    /// tool failures are never silently converted into successes.
    async fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError>;
}
