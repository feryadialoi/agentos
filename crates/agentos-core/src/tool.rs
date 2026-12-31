//! The [`Tool`] trait and its execution contract.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::ids::RunId;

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

/// [`Tool::timeout`] for tools that enforce their own liveness limits and
/// may legitimately wait on a human or a long-running child (one year, not
/// `Duration::MAX`, so the runtime's timer arithmetic stays well defined).
/// Cancellation still ends such a tool immediately.
pub const NO_TOOL_DEADLINE: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// The field in which the model says in a few words what a command or a
/// script does. It is for the person to read and does nothing.
pub const ABOUT: &str = "about";

/// The input of a call without the words of the model about it. Whatever
/// compares or judges calls takes this one: other words do not make another
/// call, and nobody should trust what a call says about itself.
pub fn without_about<'a>(
    tool: &str,
    input: &'a serde_json::Value,
) -> std::borrow::Cow<'a, serde_json::Value> {
    // A tool of an MCP server may have a field of this name that acts.
    let is_ours = matches!(tool, "shell" | "mcp_execute");
    let mut input = std::borrow::Cow::Borrowed(input);
    if is_ours
        && input.get(ABOUT).is_some()
        && let Some(fields) = input.to_mut().as_object_mut()
    {
        fields.remove(ABOUT);
    }
    input
}

/// Execution context handed to a tool.
#[derive(Clone)]
pub struct ToolContext {
    /// Canonical workspace root; tools must not escape it.
    pub workspace: std::path::PathBuf,
    /// Cooperative cancellation signal for this execution.
    ///
    /// Tools that run long operations should poll or select against this
    /// token. Dropping the returned future also aborts execution, so tools
    /// must be cancellation-safe at await points.
    pub cancellation: CancellationToken,
    /// The run's approval path, for tools that gate their own inner
    /// operations (Code Mode asks per underlying MCP call, ADR 0037).
    /// `None` means no human can be reached: such a tool must fail closed.
    pub approval: Option<std::sync::Arc<dyn crate::permission::ApprovalHandler>>,
    /// Who the run acts for, set by gateways. Tools that keep per-person
    /// state (memory) scope by it. `None` means no caller identity: such a
    /// tool must fail closed rather than guess a scope.
    pub caller: Option<ToolCaller>,
    /// Whether the run acts for the owner of this deployment. A tool that
    /// starts another run (delegation) passes it on.
    pub owner: bool,
}

/// Identity of the person a run acts for.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolCaller {
    pub installation_id: String,
    pub principal_id: String,
    pub guild_id: Option<String>,
    /// The chat platform's own user id for the person, when the run came
    /// from a chat message (for example a Discord user id).
    pub user_id: Option<String>,
    /// Where replies for this run go: the chat channel or thread id.
    /// Tools that answer later (reminders) deliver there.
    pub conversation: Option<String>,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("workspace", &self.workspace)
            .field("cancellation", &self.cancellation)
            .field("approval", &self.approval.is_some())
            .field("caller", &self.caller)
            .field("owner", &self.owner)
            .finish()
    }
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

    /// For a tool that keeps state within a run: the tools that serve the
    /// run `run`, one of them usually in place of this one. They are dropped
    /// when the run ends, and must then let go of everything they started.
    /// Empty, the default, means that all runs share this tool.
    fn for_run(&self, _run: RunId) -> Vec<Arc<dyn Tool>> {
        Vec::new()
    }

    /// Something the model should hear although it did not ask, such as the
    /// end of a background command. Asked after every batch of tool calls
    /// and told once, next to their results.
    fn take_notice(&self) -> Option<String> {
        None
    }

    /// State of this run to repeat to the model after compaction dropped the
    /// messages that held it.
    fn after_compaction(&self) -> Option<String> {
        None
    }

    /// Whether a call waits for an answer of the person. Any other call goes
    /// on beside the model when the person writes while it runs.
    fn waits_for_person(&self) -> bool {
        false
    }

    /// Whether a call that a restart cut off may simply run again, because a
    /// second run does no more than the first. Not the same as
    /// [`SideEffect::ReadOnly`], which also marks tools that act without
    /// approval, such as setting a reminder.
    fn repeatable(&self) -> bool {
        false
    }

    /// The run goes on after a restart, and this call of it had succeeded
    /// before. Called for each such call in order, so that a tool with state
    /// of its own can restore it. It must not act.
    fn resumed(&self, _input: &serde_json::Value) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn other_words_about_a_command_do_not_make_another_call() {
        let input = json!({ "command": "ls", "about": "List the files" });
        assert_eq!(*without_about("shell", &input), json!({ "command": "ls" }));
        // There it may be what the tool works with.
        assert_eq!(*without_about("notes.add", &input), input);
    }
}
