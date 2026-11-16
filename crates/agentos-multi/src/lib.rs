//! AgentOS multi-agent runtime.
//!
//! A coordinator agent leans on this crate to delegate work to registered
//! subagent identities ([`spec::AgentSpec`]): [`runtime::MultiAgentRuntime`]
//! spawns, cancels and bounds child runs, [`mailbox`] provides bounded
//! inbox/outbox messaging, and [`tools`] exposes the runtime to the model
//! loop as regular tools. [`isolation`] optionally gives each child run a
//! throwaway git worktree.
//!
//! Like everything else in AgentOS, delegated subagents are ordinary
//! [`agentos::Agent`]s: they run through the same permission engine and
//! turn budgets as the parent; delegation itself is a tool classified as
//! [`SideEffect::ExternalProcess`], so unattended agents never delegate
//! unless the operator allows it.

pub mod error;
pub mod factory;
pub mod isolation;
pub mod mailbox;
pub mod runtime;
pub mod spec;
pub mod tools;

use agentos_core::Usage;
pub use error::MultiAgentError;
pub use factory::{ChildModels, DefaultAgentFactory, RuntimeCell};
pub use mailbox::{DetachedChild, InboxReceiver, Message, Outbox, SharedInbox};
pub use runtime::{AgentFactory, MultiAgentRuntime, RuntimeLimits, SpawnContext};
pub use spec::{AgentRegistry, AgentSpec, Isolation};
pub use tools::{DelegateStatusTool, DelegateTool, ReadInboxTool, SendMessageTool, delegate_tool};

/// Termination status of a child delegation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChildStatus {
    /// The child run finished within its budget.
    Completed,
    /// The child run failed (build, provider, or internal error).
    Failed {
        /// Error detail surfaced to the delegator.
        error: String,
    },
    /// Cancellation reached the child before it finished.
    Cancelled,
}

/// Structured result of one delegated child run.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChildOutcome {
    /// Identity name of the child.
    pub agent: String,
    /// How the child's run ended.
    pub status: ChildStatus,
    /// The child's final assistant text (empty when it failed early).
    pub text: String,
    /// Model turns the child consumed.
    pub turns: u32,
    /// Tool calls the child made.
    pub tool_calls: u32,
    /// Token usage of the child run.
    pub usage: Usage,
    /// The child's durable session id, when its factory configured a
    /// session store.
    pub session_id: Option<agentos_core::ids::SessionId>,
    /// Everything the child pushed onto its outbox.
    pub outbox: Vec<Message>,
}

impl ChildOutcome {
    pub(crate) fn completed(
        spec: &AgentSpec,
        run: agentos::RunResult,
        outbox: Vec<Message>,
    ) -> Self {
        Self {
            agent: spec.name.clone(),
            status: ChildStatus::Completed,
            text: run.text,
            turns: run.turns,
            tool_calls: run.tool_calls,
            usage: run.usage,
            session_id: run.session_id,
            outbox,
        }
    }

    pub(crate) fn failed(spec: &AgentSpec, error: MultiAgentError) -> Self {
        Self {
            agent: spec.name.clone(),
            status: ChildStatus::Failed {
                error: error.to_string(),
            },
            text: String::new(),
            turns: 0,
            tool_calls: 0,
            usage: Usage::default(),
            session_id: None,
            outbox: Vec::new(),
        }
    }

    pub(crate) fn cancelled(spec: &AgentSpec, outbox: Vec<Message>) -> Self {
        Self {
            agent: spec.name.clone(),
            status: ChildStatus::Cancelled,
            text: String::new(),
            turns: 0,
            tool_calls: 0,
            usage: Usage::default(),
            session_id: None,
            outbox,
        }
    }
}
