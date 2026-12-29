//! Spawning and delegation of subagent runs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentos_core::ids::RunId;
use tokio_util::sync::CancellationToken;

use crate::mailbox::{self, ChildMailbox, Message, OutboxReceiver};
use crate::spec::{AgentRegistry, AgentSpec, Isolation, WorkspaceResolution};
use crate::{ChildOutcome, MultiAgentError};

/// Runtime policy limits.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeLimits {
    /// Maximum concurrent subagent runs; additional delegations wait for
    /// capacity rather than fail.
    pub max_concurrent: usize,
    /// Maximum delegation depth: the delegating context runs at
    /// `parent_depth`; its children run at `parent_depth + 1` and may
    /// delegate further while their depth stays `<= max_depth`.
    pub max_depth: u8,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_concurrent: 4,
            max_depth: 2,
        }
    }
}

/// Everything a factory needs to instantiate one subagent run.
#[derive(Debug)]
pub struct SpawnContext {
    /// Identity being run.
    pub spec: AgentSpec,
    /// Effective workspace root (shared root or a fresh git worktree).
    pub workspace: PathBuf,
    /// Delegation depth of this run (`1` for root-level delegations).
    pub depth: u8,
    /// Cancels when the spawning parent's token is cancelled.
    pub cancellation: CancellationToken,
    /// Inbound/outbound messaging endpoints for this run. The factory
    /// builds [`crate::ReadInboxTool`] with `mailbox.inbound_receiver`
    /// and [`crate::SendMessageTool`] with `mailbox.outbox`; mail not
    /// wired by the factory is dropped silently (bounded by the queues).
    pub mailbox: ChildMailbox,
}

/// Builds agents for delegated runs. Production code builds real agents
/// from the spec (providers, tool subsets, system prompt); tests inject
/// mock agents here.
#[async_trait::async_trait]
pub trait AgentFactory: Send + Sync {
    /// Builds a runnable agent for `ctx`; a failed build cancels only
    /// that delegation and is reported in its outcome.
    async fn build(&self, ctx: &SpawnContext) -> Result<agentos::Agent, MultiAgentError>;
}

/// Internal, fully resolved description of one child run.
struct Invocation<'a> {
    spec: &'a AgentSpec,
    task: &'a str,
    parent_workspace: &'a Path,
    depth: u8,
}

/// The multi-agent runtime: identities + limits + child execution.
#[derive(Clone)]
pub struct MultiAgentRuntime {
    registry: Arc<AgentRegistry>,
    limits: Arc<RuntimeLimits>,
    permits: Arc<tokio::sync::Semaphore>,
    factory: Arc<dyn AgentFactory>,
    detached: Arc<std::sync::Mutex<std::collections::HashMap<RunId, mailbox::DetachedChild>>>,
    /// Whether children started through this handle act for the owner.
    owner: bool,
    /// The hooks of the run that delegates, for the calls of its children.
    hooks: Option<Arc<dyn agentos_core::hooks::Hooks>>,
}

impl MultiAgentRuntime {
    /// A handle on the same runtime whose children act for the owner of the
    /// deployment, or not, like the run that delegates to them. Called in a
    /// tool call of that run, whose hooks also see the calls of the children.
    pub fn acting_for(&self, owner: bool) -> Self {
        Self {
            owner,
            hooks: agentos_core::hooks::current().map(|hooks| hooks.for_subagent()),
            ..self.clone()
        }
    }

    /// Creates a runtime over `registry`; children are built via
    /// `factory` and bounded by `limits`.
    pub fn new(
        registry: AgentRegistry,
        limits: RuntimeLimits,
        factory: Arc<dyn AgentFactory>,
    ) -> Self {
        Self {
            registry: Arc::new(registry),
            limits: Arc::new(limits),
            permits: Arc::new(tokio::sync::Semaphore::new(limits.max_concurrent)),
            factory,
            detached: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            owner: false,
            hooks: None,
        }
    }

    /// Registered identities.
    pub fn registry(&self) -> &AgentRegistry {
        &self.registry
    }

    /// Runtime limits.
    pub fn limits(&self) -> &RuntimeLimits {
        &self.limits
    }

    /// Constructs a runtime over the production [`DefaultAgentFactory`]
    /// (default toolset; nested delegation enabled), linking the runtime
    /// handle into the factory.
    pub fn with_default_factory(
        registry: AgentRegistry,
        limits: RuntimeLimits,
    ) -> (Arc<Self>, Arc<crate::factory::DefaultAgentFactory>) {
        Self::with_default_factory_and_models(
            registry,
            limits,
            crate::factory::ChildModels::default(),
        )
    }

    /// Like [`MultiAgentRuntime::with_default_factory`], with children that
    /// use the operator's providers, default model and fallback chains.
    pub fn with_default_factory_and_models(
        registry: AgentRegistry,
        limits: RuntimeLimits,
        models: crate::factory::ChildModels,
    ) -> (Arc<Self>, Arc<crate::factory::DefaultAgentFactory>) {
        let factory = Arc::new(crate::factory::DefaultAgentFactory::with_models(models));
        let runtime = Arc::new(Self::new(registry, limits, factory.clone()));
        factory.set_runtime(runtime.clone());
        (runtime, factory)
    }

    /// Keeps a detached child's handle so its outcome can be collected
    /// later (used by the `delegate_status` tool).
    pub fn track_detached(&self, child: mailbox::DetachedChild) {
        self.detached
            .lock()
            .expect("detached registry")
            .insert(*child.id(), child);
    }

    /// Removes a detached child's handle and awaits its outcome.
    /// `Ok(None)` when the child is unknown or was already collected.
    pub async fn collect_detached(
        &self,
        id: RunId,
    ) -> Result<Option<ChildOutcome>, MultiAgentError> {
        let child = {
            let mut guard = self.detached.lock().expect("detached registry");
            guard.remove(&id)
        };
        match child {
            Some(child) => Ok(Some(child.collect().await?)),
            None => Ok(None),
        }
    }

    /// Sends a message to a tracked detached child by id.
    pub async fn send_to(&self, id: RunId, message: Message) -> Result<(), MultiAgentError> {
        let child = self
            .detached
            .lock()
            .expect("detached registry")
            .get(&id)
            .map(|child| child.inbox().clone());
        match child {
            Some(inbox) => inbox.send(message).await,
            None => Err(MultiAgentError::UnknownChild(id)),
        }
    }

    /// Delegation depth a child of a `parent_depth` run would get.
    pub fn child_depth(parent_depth: u8) -> u8 {
        parent_depth + 1
    }

    fn depth_allowed(&self, child_depth: u8) -> Result<(), MultiAgentError> {
        if child_depth > self.limits.max_depth {
            return Err(MultiAgentError::DepthExceeded {
                depth: child_depth,
                max: self.limits.max_depth,
            });
        }
        Ok(())
    }

    async fn acquire_permit(
        &self,
        token: &CancellationToken,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, MultiAgentError> {
        let permit_fut = self.permits.clone().acquire_owned();
        tokio::select! {
            result = permit_fut => result
                .map_err(|_| MultiAgentError::Cancelled),
            _ = token.cancelled() => Err(MultiAgentError::Cancelled),
        }
    }

    /// Blocking delegation: resolves the identity, runs it to completion
    /// under the child token derived from `parent_token`, and returns the
    /// structured outcome. Used by the `delegate` tool with `wait: true`.
    pub async fn delegate(
        &self,
        spec_name: &str,
        task: &str,
        parent_workspace: &Path,
        parent_token: CancellationToken,
        parent_depth: u8,
    ) -> Result<ChildOutcome, MultiAgentError> {
        let spec = self.registry.get(spec_name)?.clone();
        let depth = Self::child_depth(parent_depth);
        self.depth_allowed(depth)?;

        let invocation = Invocation {
            spec: &spec,
            task,
            parent_workspace,
            depth,
        };

        let permit = self.acquire_permit(&parent_token).await?;
        let outcome = self.run_child(&invocation, &parent_token).await;
        drop(permit);
        Ok(outcome)
    }

    /// Fire-and-forget delegation. The child starts immediately, has a
    /// derived cancellation token, and exposes inbox/outbox via the
    /// returned handle. Messages the parent sends before the child starts
    /// building are seeded into its build context.
    pub fn spawn_detached(
        &self,
        spec_name: &str,
        task: &str,
        parent_workspace: &Path,
        parent_token: CancellationToken,
        parent_depth: u8,
    ) -> Result<mailbox::DetachedChild, MultiAgentError> {
        let spec = self.registry.get(spec_name)?.clone();
        let depth = Self::child_depth(parent_depth);
        self.depth_allowed(depth)?;

        let (inbox, inbox_rx) = mailbox::inbox_pair(&spec.name);
        let (outbox, mut outbox_rx) = mailbox::outbox_pair();
        let child_token = parent_token.child_token();
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let id = RunId::new();

        let runtime = self.clone();
        let build_spec = spec.clone();
        let task = task.to_owned();
        let workspace = parent_workspace.to_path_buf();
        let boot_token = child_token.clone();
        let run_child_token = child_token.clone();
        let inbox_for_child = inbox.clone();

        tokio::spawn(async move {
            let outcome = match runtime.acquire_permit(&boot_token).await {
                Ok(permit) => {
                    let mut inbox_rx = inbox_rx;
                    let child_mailbox = ChildMailbox::new(
                        build_spec.name.clone(),
                        inbox_rx.drain_available(),
                        inbox_for_child,
                        inbox_rx,
                        outbox,
                    );
                    let child_run = Invocation {
                        spec: &build_spec,
                        task: &task,
                        parent_workspace: &workspace,
                        depth,
                    };
                    let outcome = runtime
                        .run_child_with(&child_run, run_child_token, child_mailbox, &mut outbox_rx)
                        .await;
                    drop(permit);
                    outcome
                }
                Err(error) => ChildOutcome::failed(&build_spec, error),
            };
            let _ = result_tx.send(outcome);
        });

        Ok(mailbox::DetachedChild::new(
            id,
            inbox,
            child_token,
            result_rx,
        ))
    }

    /// Spawns detached and immediately awaits the outcome (fork/join).
    pub async fn spawn_and_collect(
        &self,
        spec_name: &str,
        task: &str,
        parent_workspace: &Path,
        parent_token: CancellationToken,
        parent_depth: u8,
    ) -> Result<ChildOutcome, MultiAgentError> {
        self.spawn_detached(
            spec_name,
            task,
            parent_workspace,
            parent_token,
            parent_depth,
        )?
        .collect()
        .await
    }

    async fn run_child(
        &self,
        invocation: &Invocation<'_>,
        parent_token: &CancellationToken,
    ) -> ChildOutcome {
        let spec = invocation.spec;
        let (inbox, mut inbox_rx) = mailbox::inbox_pair(&spec.name);
        let (outbox, mut outbox_rx) = mailbox::outbox_pair();
        let child_token = parent_token.child_token();
        let mail = ChildMailbox::new(
            spec.name.clone(),
            inbox_rx.drain_available(),
            inbox,
            inbox_rx,
            outbox.clone(),
        );
        self.run_child_with(invocation, child_token, mail, &mut outbox_rx)
            .await
    }

    async fn run_child_with(
        &self,
        invocation: &Invocation<'_>,
        child_token: CancellationToken,
        mailbox: ChildMailbox,
        outbox_rx: &mut OutboxReceiver,
    ) -> ChildOutcome {
        let spec = invocation.spec;
        let resolution =
            match resolve_workspace(invocation.parent_workspace, spec.isolation, &spec.name) {
                Ok(resolution) => resolution,
                Err(error) => return ChildOutcome::failed(spec, error),
            };

        let spawn_context = SpawnContext {
            spec: spec.clone(),
            workspace: resolution.path.clone(),
            depth: invocation.depth,
            cancellation: child_token.clone(),
            mailbox,
        };

        let outcome = match self.factory.build(&spawn_context).await {
            Ok(agent) => self.drive(agent, invocation, &child_token, outbox_rx).await,
            Err(error) => ChildOutcome::failed(spec, error),
        };

        resolution.cleanup();
        outcome
    }

    async fn drive(
        &self,
        agent: agentos::Agent,
        invocation: &Invocation<'_>,
        child_token: &CancellationToken,
        outbox_rx: &mut OutboxReceiver,
    ) -> ChildOutcome {
        let mut tool_policy = agentos::RunToolPolicy::default().with_owner(self.owner);
        tool_policy.hooks = self.hooks.clone();
        let options = agentos::RunOptions {
            tool_policy,
            ..agentos::RunOptions::default()
        };
        let started =
            agent.stream_with_options(None, invocation.task, child_token.clone(), options);
        let result = match started {
            Ok(stream) => stream.result().await,
            Err(e) => Err(e),
        };
        let spec = invocation.spec;

        let outbox = outbox_rx.try_drain();
        match result {
            Ok(run) => ChildOutcome::completed(spec, run, outbox),
            Err(e) if e.is_cancellation() => ChildOutcome::cancelled(spec, outbox),
            Err(e) => ChildOutcome::failed(spec, MultiAgentError::RunFailed(e.to_string())),
        }
    }
}

fn resolve_workspace(
    parent: &Path,
    isolation: Isolation,
    name: &str,
) -> Result<WorkspaceResolution, MultiAgentError> {
    match isolation {
        Isolation::Shared => Ok(WorkspaceResolution {
            path: parent.to_path_buf(),
            worktree: None,
        }),
        Isolation::GitWorktree => {
            crate::spec::ensure_git_repo(parent)?;
            let worktree = crate::isolation::create_worktree(parent, name)?;
            Ok(WorkspaceResolution {
                path: worktree.clone(),
                worktree: Some(worktree),
            })
        }
    }
}
