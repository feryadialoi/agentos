//! AgentOS — a Rust-native coding agent SDK.
//!
//! Build agents that inspect and modify repositories under explicit
//! permission control:
//!
//! ```no_run
//! use agentos::prelude::*;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let agent = Agent::builder()
//!         .name("coding-agent")
//!         .model("anthropic/claude-sonnet-4-5")
//!         .workspace("./")
//!         .with_default_tools()
//!         .build()?;
//!
//!     let result = agent
//!         .run("Inspect this repository and explain its architecture")
//!         .await?;
//!     println!("{}", result.text());
//!     Ok(())
//! }
//! ```
//!
//! The crate is a facade over [`agentos_core`] (contracts),
//! [`agentos_provider`] (model providers), [`agentos_tools`] (built-in
//! tools) and [`agentos_runtime`] (the execution loop). All building blocks
//! are public and re-exported here so custom tools, providers and policies
//! can be composed from the same vocabulary the runtime uses.

pub mod auto_mode;
pub mod builder;
pub mod config;
pub mod extensions;
pub mod hooks;
pub mod knowledge_registration;
pub mod mcp_hub;
pub mod mcp_policy;
pub mod mcp_registration;
pub mod policies;
pub mod providers;
pub mod wraps;

use std::sync::Arc;

pub use agentos_core::permission::ApprovalHandler;
pub use agentos_core::prelude::*;
pub use agentos_runtime::{
    AgentError, COMPACTED, ContextParts, ExecutionConfig, LATE_RESULT, OutputView, RunResult,
    RunToolPolicy, STEERED_PREFIX, SteerQueue, Steered,
};
pub use agentos_session::{RunSummary, SessionError, SessionStore, SessionSummary};
pub use agentos_tools::ToolRegistry;

/// Re-export of the session subsystem (stores + SQLite backend).
pub mod session {
    pub use agentos_session::memory;
    pub use agentos_session::postgres;
    pub use agentos_session::sqlite;
    pub use agentos_session::{RunSummary, SessionError, SessionStore, SessionSummary, UsageSlice};
}

pub use crate::builder::{AgentBuilder, ModelFallback};
pub use crate::config::Config;
pub use crate::providers::ProviderRegistry;
pub use agentos_provider::FallbackStatus;
pub use agentos_provider::MockProvider;
pub use agentos_provider::MockTurn;

/// The embedding surface: run or stream agents from Rust code.
#[derive(Clone)]
pub struct Agent {
    executor: Arc<agentos_runtime::Executor>,
    name: String,
    model: String,
    workspace: std::path::PathBuf,
    tool_registry: Arc<ToolRegistry>,
    mcp_hub: Option<Arc<mcp_hub::McpHub>>,
    /// The model chain, when fallback models are configured.
    fallback: Option<Arc<agentos_provider::FallbackProvider>>,
    /// Every run is made for the owner ([`AgentBuilder::owner_runs`]).
    owner_runs: bool,
}

impl Agent {
    /// Starts a builder for an agent.
    pub fn builder() -> AgentBuilder {
        AgentBuilder::default()
    }

    /// Agent display name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Resolved model identifier (for example `claude-sonnet-4-5`).
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Whether a fallback model is answering in place of the primary.
    /// `None` when no fallback models are configured.
    pub fn fallback_status(&self) -> Option<FallbackStatus> {
        self.fallback.as_ref().map(|chain| chain.status())
    }

    /// Canonical workspace root.
    pub fn workspace(&self) -> &std::path::Path {
        &self.workspace
    }

    /// The live MCP connections behind this agent's tools, when it was
    /// assembled through `mcp_registration::register_configured`.
    pub fn mcp_hub(&self) -> Option<&Arc<mcp_hub::McpHub>> {
        self.mcp_hub.as_ref()
    }

    /// LLM-facing definitions of the agent's registered tools.
    pub fn tool_definitions(&self) -> Vec<agentos_core::model::ToolDefinition> {
        self.tool_registry.definitions()
    }

    /// Looks up one registered tool by name (diagnostics and hosted
    /// invocation; the registry also validates inputs against schemas).
    pub fn registry_tool(&self, name: &str) -> Option<Arc<dyn agentos_core::Tool>> {
        self.tool_registry.get(name)
    }

    /// Registered tool names.
    pub fn tool_names(&self) -> Vec<String> {
        self.tool_registry.names()
    }

    /// Runs the agent to completion and returns the final result.
    ///
    /// With a session store configured, this creates and persists a fresh
    /// session; see [`Agent::run_resuming`] to continue one. No events are
    /// emitted to observers; use [`Agent::stream`] for observable runs.
    pub async fn run(&self, prompt: &str) -> Result<RunResult, AgentError> {
        self.executor
            .run_with_images_and_policy(
                prompt,
                Vec::new(),
                tokio_util::sync::CancellationToken::new(),
                None,
                None,
                self.default_policy(),
            )
            .await
    }

    /// The policy of a run started without per-run overrides.
    fn default_policy(&self) -> RunToolPolicy {
        RunToolPolicy::default().with_owner(self.owner_runs)
    }

    /// Continues an existing durable session owned by this agent's store.
    pub async fn run_resuming(
        &self,
        session: SessionId,
        prompt: &str,
    ) -> Result<RunResult, AgentError> {
        self.executor
            .run_in_session_with_images_and_policy(
                session,
                prompt,
                Vec::new(),
                tokio_util::sync::CancellationToken::new(),
                None,
                None,
                self.default_policy(),
            )
            .await
    }

    /// Puts a summary in the place of the conversation so far, for the owner
    /// who asked for it: what it took before, and what it takes now. `None`
    /// when a summary would save next to nothing.
    pub async fn compact_for_owner(
        &self,
        session: SessionId,
    ) -> Result<Option<(ContextParts, ContextParts)>, AgentError> {
        self.executor.compact_session(session, true).await
    }

    /// What fills the context of the next request in this session.
    pub async fn context_parts(
        &self,
        session: Option<SessionId>,
    ) -> Result<ContextParts, AgentError> {
        self.executor.context_parts(session).await
    }

    /// Streams a run that continues an existing durable session.
    pub async fn stream_resuming(
        &self,
        session: SessionId,
        prompt: &str,
    ) -> Result<EventStream, AgentError> {
        let token = tokio_util::sync::CancellationToken::new();
        Ok(self.stream_inner(Some(session), prompt, token))
    }

    /// Like [`Agent::stream_resuming`], with a caller-owned cancel token so
    /// external controllers (e.g. the HTTP server) can cancel the run.
    pub fn stream_with_cancel(
        &self,
        session: Option<SessionId>,
        prompt: &str,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<EventStream, AgentError> {
        self.stream_with_options(session, prompt, cancel, RunOptions::default())
    }

    /// Starts a stream with per-run overrides.
    ///
    /// [`RunOptions`] supports replacing the approval handler for this
    /// run and attaching image content blocks to the user turn
    /// (multimodal input from message gateways).
    pub fn stream_with_options(
        &self,
        session: Option<SessionId>,
        prompt: &str,
        cancel: tokio_util::sync::CancellationToken,
        options: RunOptions,
    ) -> Result<EventStream, AgentError> {
        let (sender, receiver) = tokio::sync::mpsc::channel::<AgentEvent>(256);
        let run_token = cancel.clone();
        let executor = self.executor.clone();
        let prompt = prompt.to_owned();
        let approval = options.approval;
        let images = options.images;
        let mut tool_policy = options.tool_policy;
        tool_policy.owner |= self.owner_runs;

        let handle = tokio::spawn(async move {
            match (session, options.resume) {
                (Some(session), Some(saved)) => {
                    executor
                        .resume_in_session(
                            session,
                            &prompt,
                            images,
                            saved,
                            run_token,
                            Some(sender),
                            approval,
                            tool_policy,
                        )
                        .await
                }
                (None, Some(_)) => Err(AgentError::Internal(
                    "a run goes on only in its session".into(),
                )),
                (Some(session), None) => {
                    executor
                        .run_in_session_with_images_and_policy(
                            session,
                            &prompt,
                            images,
                            run_token,
                            Some(sender),
                            approval,
                            tool_policy,
                        )
                        .await
                }
                (None, None) => {
                    executor
                        .run_with_images_and_policy(
                            &prompt,
                            images,
                            run_token,
                            Some(sender),
                            approval,
                            tool_policy,
                        )
                        .await
                }
            }
        });

        Ok(EventStream {
            inner: Some(StreamInner {
                receiver,
                handle,
                token: cancel,
            }),
        })
    }

    /// Runs the agent and yields every runtime event as it happens.
    ///
    /// The stream owns the run: dropping it cancels execution. After (or
    /// while) consuming events, call [`EventStream::result`] for the run
    /// outcome. Note that [`EventStream::result`] closes the event channel,
    /// so an unconsumed event backlog does not block the run from finishing.
    pub async fn stream(&self, prompt: &str) -> Result<EventStream, AgentError> {
        let token = tokio_util::sync::CancellationToken::new();
        Ok(self.stream_inner(None, prompt, token))
    }

    fn stream_inner(
        &self,
        session: Option<SessionId>,
        prompt: &str,
        cancel: tokio_util::sync::CancellationToken,
    ) -> EventStream {
        self.stream_with_options(session, prompt, cancel, RunOptions::default())
            .expect("default run options cannot fail to construct a stream")
    }
}

/// Per-run overrides for [`Agent::stream_with_options`].
#[derive(Default)]
pub struct RunOptions {
    /// Replaces the agent-wide approval handler for this run only. External
    /// controllers use this to correlate `ask` resolutions with the
    /// execution identity that triggered the run.
    pub approval: Option<Arc<dyn ApprovalHandler>>,
    /// Image content blocks attached to the user turn (multimodal
    /// input; empty for plain-text runs).
    pub images: Vec<agentos_core::message::ContentBlock>,
    /// Restricts which tools are exposed to and executable by the model for
    /// this run. The restriction is enforced again at dispatch time.
    pub tool_policy: RunToolPolicy,
    /// Goes on with a run of this session that a restart cut off, from what
    /// its journal saved. The prompt and `images` are those it started with.
    pub resume: Option<agentos_core::run_journal::Resumption>,
}

/// An observable agent run: a stream of [`AgentEvent`] plus the eventual
/// [`RunResult`].
///
/// Dropping the stream cancels the run.
pub struct EventStream {
    inner: Option<StreamInner>,
}

struct StreamInner {
    receiver: tokio::sync::mpsc::Receiver<AgentEvent>,
    handle: tokio::task::JoinHandle<Result<RunResult, AgentError>>,
    token: tokio_util::sync::CancellationToken,
}

impl Drop for EventStream {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            // Nobody is watching anymore; cancel the run instead of letting
            // it continue unobserved.
            inner.token.cancel();
        }
    }
}

impl EventStream {
    /// Waits for the run to finish and returns its outcome.
    ///
    /// The event channel is closed first so an unconsumed backlog does not
    /// block the run from finishing.
    pub async fn result(mut self) -> Result<RunResult, AgentError> {
        let mut inner = match self.inner.take() {
            Some(inner) => inner,
            None => return Err(AgentError::Internal("event stream already consumed".into())),
        };
        inner.receiver.close();
        match inner.handle.await {
            Ok(result) => result,
            Err(join) => Err(AgentError::Internal(format!("run task failed: {join}"))),
        }
    }

    /// Cancels the run cooperatively.
    pub fn cancel(&self) {
        if let Some(inner) = self.inner.as_ref() {
            inner.token.cancel();
        }
    }
}

impl futures::Stream for EventStream {
    type Item = AgentEvent;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.as_mut() {
            Some(inner) => inner.receiver.poll_recv(cx),
            None => std::task::Poll::Ready(None),
        }
    }
}

/// Re-exports for building custom integrations.
pub mod prelude {
    pub use crate::Agent;
    pub use crate::AgentBuilder;
    pub use crate::EventStream;
    pub use crate::RunResult;
    pub use crate::providers::{ProviderRegistry, RegistryError};
    pub use agentos_core::permission::{
        ApprovalHandler, Decision, PermissionPolicy, PermissionRequest,
    };
    pub use agentos_core::provider::{Provider, ProviderError};
    pub use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
    pub use agentos_core::{AgentEvent, ContentBlock, Message, Usage};
    pub use agentos_provider::MockProvider;
    pub use agentos_provider::MockTurn;
    pub use agentos_provider::RetryingProvider;
    pub use agentos_runtime::AgentError;
    pub use agentos_tools::ReadFileTool;
    pub use agentos_tools::ShellTool;
    pub use agentos_tools::ToolRegistry;
}
