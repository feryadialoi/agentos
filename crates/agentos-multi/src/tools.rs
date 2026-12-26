//! Tools that expose the multi-agent runtime to the model loop.
//!
//! - [`DelegateTool`] spawns and optionally awaits subagent runs.
//! - [`SendMessageTool`] pushes an entry into the *run's* outbox; the
//!   delegating party reads these in the structured outcome.
//! - [`ReadInboxTool`] drains messages addressed to this run.
//!
//! All three are model-facing wrappers: they cannot widen permissions —
//! delegation uses the child's own, factory-built agent.

use std::sync::Arc;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::mailbox::{self, Outbox, SharedInbox};
use crate::runtime::MultiAgentRuntime;

/// The `delegate` tool: hand a task to a registered subagent.
#[derive(Debug, Deserialize, JsonSchema)]
struct DelegateInput {
    /// Name of the registered subagent identity.
    agent: String,
    /// The task, phrased for the subagent.
    task: String,
    /// When true, wait for completion and return its structured result;
    /// when false, start the run and return its id immediately.
    #[serde(default)]
    wait: Option<bool>,
}

/// Spawns subagent runs from the model loop.
pub struct DelegateTool {
    runtime: Arc<MultiAgentRuntime>,
    /// Depth of the caller; children run at `own_depth + 1`.
    own_depth: u8,
    schema: Value,
}

impl DelegateTool {
    fn make(runtime: Arc<MultiAgentRuntime>, own_depth: u8) -> Self {
        Self {
            runtime,
            own_depth,
            schema: serde_json::to_value(schemars::schema_for!(DelegateInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        }
    }

    /// Tool for the top-level agent (depth 0).
    pub fn root(runtime: Arc<MultiAgentRuntime>) -> Self {
        Self::make(runtime, 0)
    }

    /// Tool for a run at `depth` (built by factories for nested
    /// delegation); children run at `depth + 1`, bounded by the runtime's
    /// `max_depth`.
    pub fn at_depth(runtime: Arc<MultiAgentRuntime>, depth: u8) -> Self {
        Self::make(runtime, depth)
    }

    /// The runtime this tool delegates through.
    pub fn runtime(&self) -> &MultiAgentRuntime {
        &self.runtime
    }
}

#[async_trait::async_trait]
impl Tool for DelegateTool {
    fn name(&self) -> &str {
        "delegate"
    }

    fn description(&self) -> &str {
        "Hand a task to a registered subagent and optionally wait for its \
         structured result. Subagents run under their own permissions and \
         turn budget."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        // A subagent can do anything its own toolset allows:
        // the strictest classification.
        SideEffect::ExternalProcess
    }

    fn timeout(&self) -> std::time::Duration {
        // A waited delegation runs a whole subagent, bounded by its own turn
        // budget and tool limits; the default 120 s would kill most of them.
        agentos_core::tool::NO_TOOL_DEADLINE
    }

    async fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let parsed: DelegateInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        let wait = parsed.wait.unwrap_or(true);
        let child_token = ctx.cancellation.child_token();
        let runtime = self.runtime.acting_for(ctx.owner);

        if wait {
            let outcome = runtime
                .delegate(
                    &parsed.agent,
                    &parsed.task,
                    &ctx.workspace,
                    child_token,
                    self.own_depth,
                )
                .await
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            let value =
                serde_json::to_value(&outcome).map_err(|e| ToolError::Execution(e.to_string()))?;
            let content = format!("delegation result for agent {}: {value}", parsed.agent);
            Ok(ToolOutput {
                content,
                metadata: Some(value),
            })
        } else {
            let child = runtime
                .spawn_detached(
                    &parsed.agent,
                    &parsed.task,
                    &ctx.workspace,
                    child_token,
                    self.own_depth,
                )
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            let child_id = child.id().to_string();
            self.runtime.track_detached(child);
            let content = format!(
                "subagent {} started; child_id {child_id}; \
                 collect its result later with delegate_status",
                parsed.agent
            );
            Ok(ToolOutput::text(content))
        }
    }
}

/// The `delegate_status` tool: check a detached child's outcome (completed,
/// running, or finished-and-collected).
#[derive(Debug, Deserialize, JsonSchema)]
struct StatusInput {
    /// child_id as returned by a `wait: false` delegation.
    child_id: String,
}

/// Queries detached runs tracked by the runtime.
pub struct DelegateStatusTool {
    runtime: Arc<MultiAgentRuntime>,
    schema: Value,
    // Cache so a single tool instance can rebuild summaries cheaply.
    _inbox: Option<SharedInbox>,
}

impl DelegateStatusTool {
    /// Status tool over `runtime` (depth 0 instance).
    pub fn new(runtime: Arc<MultiAgentRuntime>) -> Self {
        Self {
            runtime,
            schema: serde_json::to_value(schemars::schema_for!(StatusInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
            _inbox: None,
        }
    }
}

#[async_trait::async_trait]
impl Tool for DelegateStatusTool {
    fn name(&self) -> &str {
        "delegate_status"
    }

    fn description(&self) -> &str {
        "Check the status of a subagent you started with delegate(wait: \
         false). Once finished, collects the structured result; repeated \
         queries return 'already collected'."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    async fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let parsed: StatusInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        let id = agentos_core::ids::RunId::from_uuid(
            uuid::Uuid::parse_str(&parsed.child_id)
                .map_err(|e| ToolError::InvalidInput(format!("invalid child_id: {e}")))?,
        );
        let outcome = self
            .runtime
            .collect_detached(id)
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        match outcome {
            Some(result) => {
                let value = serde_json::to_value(&result)
                    .map_err(|e| ToolError::Execution(e.to_string()))?;
                let content = format!("collected result for child {id}: {value}");
                Ok(ToolOutput {
                    content,
                    metadata: Some(value),
                })
            }
            None => Ok(ToolOutput::text(format!(
                "child {id}: already collected or unknown"
            ))),
        }
    }
}

/// The `send_message` tool: a run pushes a message onto its outbox; the
/// delegating party reads these in the structured outcome.
#[derive(Debug, Deserialize, JsonSchema)]
struct SendMessageInput {
    /// Free-form body (JSON strongly encouraged for structure).
    body: String,
}

/// Outbound messaging for one agent run; instantiated per child run by
/// the factory.
pub struct SendMessageTool {
    outbox: Outbox,
    from: String,
    schema: Value,
}

impl SendMessageTool {
    /// Tool sending on behalf of `from` into `outbox`.
    pub fn new(outbox: Outbox, from: impl Into<String>) -> Self {
        Self {
            outbox,
            from: from.into(),
            schema: serde_json::to_value(schemars::schema_for!(SendMessageInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        }
    }
}

#[async_trait::async_trait]
impl Tool for SendMessageTool {
    fn name(&self) -> &str {
        "send_message"
    }

    fn description(&self) -> &str {
        "Send a structured message to your delegator; the message appears \
         in the collected result for this run."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    async fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let parsed: SendMessageInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        self.outbox
            .send(crate::mailbox::Message::new(self.from.clone(), parsed.body))
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        Ok(ToolOutput::text("message sent to the delegator"))
    }
}

/// The `read_inbox` tool: drains messages addressed to this run.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadInboxInput {}

/// Inbound messaging for one agent run; instantiated per child run by
/// the factory with that run's inbox receiver.
pub struct ReadInboxTool {
    receiver: std::sync::Mutex<mailbox::InboxReceiver>,
    schema: Value,
}

impl ReadInboxTool {
    /// Tool draining `receiver`.
    pub fn new(receiver: mailbox::InboxReceiver) -> Self {
        Self {
            receiver: std::sync::Mutex::new(receiver),
            schema: serde_json::to_value(schemars::schema_for!(ReadInboxInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        }
    }
}

#[async_trait::async_trait]
impl Tool for ReadInboxTool {
    fn name(&self) -> &str {
        "read_inbox"
    }

    fn description(&self) -> &str {
        "Read messages sent to you by your delegator or other agents. \
         Returns all currently queued messages and empties the queue."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    async fn execute(
        &self,
        _input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let drained = self
            .receiver
            .lock()
            .map_err(|_| ToolError::Execution("inbox lock poisoned".into()))?
            .drain_available();
        if drained.is_empty() {
            return Ok(ToolOutput::text("inbox empty"));
        }
        let rendered: Vec<String> = drained.iter().map(mailbox::render).collect();
        Ok(ToolOutput::text(rendered.join("\n")))
    }
}

/// Convenience constructor: model-facing delegate tool at `depth` with
/// the runtime's detached tracker built in.
pub fn delegate_tool(runtime: Arc<MultiAgentRuntime>, depth: u8) -> Arc<dyn Tool> {
    Arc::new(if depth == 0 {
        DelegateTool::root(runtime)
    } else {
        DelegateTool::at_depth(runtime, depth)
    })
}
