//! The workflow driver: Planning → Execution → Delivery (v0.10 §4).
//!
//! The engine owns the coordination loop: promote-to-ready scheduling,
//! bounded-rework supervision, controlled integration of task branches,
//! delivery gates backed by real evidence, and durable approvals. All
//! state changes persist through the store *before* acknowledgment
//! (ADR 0033); every automatic action is recorded as a transition with
//! its policy name, so the audit trail is total.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tokio_util::task::JoinMap;

use crate::WorkflowId;
use crate::approvals::{ApprovalDecision, ApprovalHandler, ApprovalRequest};
use crate::comm::{AgentMessage, MessageKind, MessagePayload};
use crate::error::WorkflowError;
use crate::events::{GateVerdict, WorkflowEvent, WorkflowEventBus};
use crate::executor::{
    TaskExecutionArtifacts, TaskOutcome, TaskPrompt, create_task_worktree, ensure_committed,
    remove_worktree,
};
use crate::factory::{FactoryResources, RoleAgentEnhancer, WorkflowAgentFactory};
use crate::gates::{GateRoundResult, ShellGateRunner};
use crate::integrate::{IntegrationAction, IntegrationOutcome, Integrator};
use crate::plan::WorkflowPlan;
use crate::scheduler::{Scheduler, SchedulerLimits};
use crate::spec::TeamConfig;
use crate::state::{TaskState, WorkflowPhase};
use crate::store::{GateResult, TaskRecord, WorkflowRecord, WorkflowStore};
use crate::supervisor::{SupervisionPolicy, Supervisor, SupervisorAction};

/// Builder/execution inputs for the engine.
#[derive(Clone)]
pub struct EngineConfig {
    /// Clean checkout the workflow integrates and delivers into.
    pub workspace: PathBuf,
    /// Approval resolution (default deny).
    pub approvals: Arc<dyn ApprovalHandler>,
    /// Optional durable session store for child conversations.
    pub session_store: Option<Arc<dyn agentos::session::SessionStore>>,
    /// Per-role subsystem enhancer (skills/knowledge/MCP).
    pub enhancer: Arc<dyn RoleAgentEnhancer>,
    /// Live event bus (server surface); the engine creates one when None.
    pub bus: Option<WorkflowEventBus>,
    /// Shared cancellation for the workflow (cancel/pause control):
    /// cancelling unwinds running child agents durably to Cancelled.
    pub cancellation: CancellationToken,
    /// Offline deterministic model scripts (agent → round scripts).
    pub mock_scripts: Option<Arc<HashMap<String, Vec<Vec<agentos_provider::MockTurn>>>>>,
    /// Round counter shared with the factory (script selection).
    pub rounds: Arc<crate::factory::RoundRegistry>,
    /// Configured provider instances registered for all role agents
    /// (the operator's gateways); specs route as `<name>/<model>`.
    pub named_providers: Vec<(String, Arc<dyn agentos_core::provider::Provider>)>,
    /// Fallback models and chains shared with the operator's own agent;
    /// empty (the default) keeps role agents on a single model.
    pub model_fallback: agentos::ModelFallback,
    /// Whether the workflow runs for the owner of the deployment. Off by
    /// default.
    pub owner: bool,
}

impl std::fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineConfig")
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

impl EngineConfig {
    /// Offline defaults for a workspace (deny-all approvals). Subsystem
    /// enhancement (skills/knowledge/MCP) is wired by default through
    /// per-role grants only — roles without grants get nothing.
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self::with_mcp_control(workspace, None)
    }

    /// [`EngineConfig::new`] with runtime MCP control: a disabled
    /// server installs no tools for any role agent in this run.
    pub fn with_mcp_control(
        workspace: impl Into<PathBuf>,
        control: Option<Arc<dyn agentos::mcp_registration::McpRuntimeControl>>,
    ) -> Self {
        let workspace: PathBuf = workspace.into();
        let mut enhancer = crate::enhancers::SubsystemEnhancer::new(
            workspace.clone(),
            crate::enhancers::Subsystems {
                knowledge: true,
                skills: true,
                mcp: true,
            },
        );
        enhancer.mcp_control = control;
        Self {
            enhancer: Arc::new(enhancer),
            workspace,
            approvals: Arc::new(crate::approvals::DenyAllApprovals::default()),
            session_store: None,
            bus: None,
            cancellation: CancellationToken::new(),
            mock_scripts: None,
            rounds: Arc::new(crate::factory::RoundRegistry::default()),
            named_providers: Vec::new(),
            model_fallback: agentos::ModelFallback::default(),
            owner: false,
        }
    }
}

/// Aggregated execution metrics for the delivery report.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct WorkflowMetrics {
    /// Total model turns across all agents.
    pub turns: u64,
    /// Total tool calls.
    pub tool_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Task executions started (including rework).
    pub task_executions: u64,
    /// Bounded rework rounds granted.
    pub rework_rounds: u64,
    /// Integration conflicts detected.
    pub conflicts: u64,
    /// Wall-clock duration in ms.
    pub duration_ms: u64,
}

/// Final deliverable snapshot (§8).
#[derive(Debug, Clone, serde::Serialize)]
pub struct WorkflowReport {
    pub goal: String,
    pub phase: WorkflowPhase,
    /// Files changed between the workflow base and integration tip.
    pub changed_files: Vec<String>,
    /// Diff-stat summary (authoritative git text).
    pub diff_stat: Option<String>,
    /// Per-task end states + summary lines.
    pub tasks: Vec<TaskSummary>,
    /// Gate outcomes (evidence attached).
    pub gates: Vec<GateResult>,
    /// Unresolved issues (escalations, skipped work...).
    pub unresolved: Vec<String>,
    pub metrics: WorkflowMetrics,
    pub integration_tip: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TaskSummary {
    pub task_id: String,
    pub state: TaskState,
    pub attempts: u32,
    pub rework_rounds: u32,
    pub integrated: bool,
    pub detail: String,
}

fn workspace_is_git_repo(workspace: &std::path::Path) -> bool {
    workspace.join(".git").exists()
}

fn head_branch_of(workspace: &std::path::Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .current_dir(workspace)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if name.is_empty() || name == "HEAD" {
        None
    } else {
        Some(name)
    }
}

/// The workflow engine: one driver loop per started/resumed workflow.
pub struct Engine {
    pub id: WorkflowId,
    record: WorkflowRecord,
    store: Arc<dyn WorkflowStore>,
    bus: WorkflowEventBus,
    runtime: Arc<agentos_multi::MultiAgentRuntime>,
    integrator: Integrator,
    runner: ShellGateRunner,
    base_commit: String,
    target_branch: String,
    limits: SchedulerLimits,
    scheduler: Scheduler,
    /// Live per-task artifacts (worktree/branch of the newest round).
    artifacts: HashMap<String, TaskExecutionArtifacts>,
    /// Round registry shared with the factory (script selection).
    rounds: Arc<crate::factory::RoundRegistry>,
    /// Cancellation tokens of running children (supervisor deadlines).
    child_tokens: HashMap<String, CancellationToken>,
    metrics: WorkflowMetrics,
    started_at: u64,
    reports: HashMap<String, String>,
    config: EngineConfig,
}

impl Engine {
    /// Validates + creates + persists a workflow and builds the runtime
    /// machinery. Invalid plans/configs error before anything runs.
    pub async fn start(
        team: TeamConfig,
        plan: WorkflowPlan,
        config: EngineConfig,
        store: Arc<dyn WorkflowStore>,
    ) -> Result<Engine, WorkflowError> {
        team.validate_names()?;
        // Validate before execution (cycle checks + role/gate refs).
        let _ = plan.validate(&team)?;
        let id = WorkflowId(format!("wf-{}", uuid::Uuid::now_v7().simple()));
        Engine::construct(team, plan, config, store, id, false).await
    }

    /// Recovers a workflow snapshot into a live engine: RUNNING tasks
    /// become honest recovery-failures; supervision then reschedules
    /// within bounds. Same machine, durable state.
    pub async fn resume(
        id: &WorkflowId,
        config: EngineConfig,
        store: Arc<dyn WorkflowStore>,
    ) -> Result<Engine, WorkflowError> {
        let record = store
            .get_workflow(id)
            .await?
            .ok_or_else(|| WorkflowError::UnknownWorkflow(id.to_string()))?;
        let _ = record.plan.validate(&record.team)?;
        let mut engine = Engine::construct(
            record.team.clone(),
            record.plan.clone(),
            config,
            store,
            id.clone(),
            true,
        )
        .await?;
        engine.mark_recovery().await?;
        Ok(engine)
    }

    async fn construct(
        team: TeamConfig,
        plan: WorkflowPlan,
        config: EngineConfig,
        store: Arc<dyn WorkflowStore>,
        id: WorkflowId,
        resume_flow: bool,
    ) -> Result<Engine, WorkflowError> {
        // Recovery keeps the durable phase; fresh runs start at Planning.
        let existing = store.get_workflow(&id).await?;
        let mut record = WorkflowRecord::new(id.clone(), plan, team.clone(), crate::now_ms());
        if resume_flow {
            if let Some(stored) = &existing {
                record.phase = stored.phase;
            }
        }
        if existing.is_none() {
            store.create_workflow(&record).await?;
            let tasks: Vec<TaskRecord> = record
                .plan
                .tasks
                .iter()
                .map(|def| TaskRecord::new(def.clone(), crate::now_ms()))
                .collect();
            store.put_tasks(&id, &tasks).await?;
        }

        if !workspace_is_git_repo(&config.workspace) {
            return Err(WorkflowError::Git(format!(
                "{} is not a git repository; workflows require one",
                config.workspace.display()
            )));
        }
        let integrator = Integrator::new(config.workspace.clone(), &id);
        integrator.ensure_integration_branch()?;
        let base_commit = integrator.head_commit()?;
        let target_branch = head_branch_of(&config.workspace).unwrap_or_else(|| "main".to_owned());

        let rounds = Arc::new(crate::factory::RoundRegistry::default());
        let config = EngineConfig {
            rounds: rounds.clone(),
            ..config
        };
        let factory = Arc::new(WorkflowAgentFactory::new(
            id.clone(),
            FactoryResources {
                team: team.clone(),
                session_store: config.session_store.clone(),
                enhancer: config.enhancer.clone(),
                mock_scripts: config.mock_scripts.clone(),
                rounds: rounds.clone(),
                named_providers: config.named_providers.clone(),
                model_fallback: config.model_fallback.clone(),
            },
        ));

        let mut registry = agentos_multi::AgentRegistry::new();
        for agent in &team.agents {
            // Isolation is executor-resolved per round; registry specs
            // are shared by convention (the factory gets the exact
            // worktree path through the SpawnContext workspace).
            registry
                .register(agentos_multi::AgentSpec::new(agent.name.clone()))
                .map_err(|e| WorkflowError::Config(e.to_string()))?;
        }

        let runtime = agentos_multi::MultiAgentRuntime::new(
            registry,
            agentos_multi::RuntimeLimits {
                max_concurrent: team.workflow.max_concurrent,
                max_depth: 2,
            },
            factory,
        );
        let runtime = Arc::new(runtime.acting_for(config.owner));

        let bus = config.bus.clone().unwrap_or_default();
        Ok(Engine {
            id,
            record,
            store,
            bus,
            runtime,
            integrator,
            runner: ShellGateRunner::new(config.workspace.clone()),
            base_commit,
            target_branch,
            limits: SchedulerLimits::from(team.workflow.clone()),
            scheduler: Scheduler,
            artifacts: HashMap::new(),
            child_tokens: HashMap::new(),
            rounds,
            metrics: WorkflowMetrics::default(),
            started_at: crate::now_ms(),
            reports: HashMap::new(),
            config,
        })
    }

    fn policy(&self) -> SupervisionPolicy {
        let wf = &self.record.team.workflow;
        SupervisionPolicy {
            rework_rounds: wf.rework_rounds,
            max_rework_tasks: wf.max_rework_tasks,
            stall_timeout: wf.stall_timeout_secs.map(std::time::Duration::from_secs),
            task_deadline: wf.task_timeout_secs.map(std::time::Duration::from_secs),
        }
    }

    /// Deterministic role→agent binding: all agents registered with the
    /// task's role form the pool; the task id's checksum picks one
    /// (stable across retries — rework returns to the same agent).
    fn agent_for_task(
        &self,
        role: &str,
        task_id: &str,
    ) -> Result<crate::spec::AgentDef, WorkflowError> {
        let pool: Vec<&crate::spec::AgentDef> = self
            .record
            .team
            .agents
            .iter()
            .filter(|a| a.role == role)
            .collect();
        match pool.as_slice() {
            [] => Err(WorkflowError::UnknownAgent(format!("role {role}"))),
            [only] => Ok((*only).clone()),
            many => {
                let checksum: usize = task_id.bytes().map(usize::from).sum();
                Ok(many[checksum % many.len()].clone())
            }
        }
    }

    /// Live event bus (server surface).
    pub fn bus(&self) -> &WorkflowEventBus {
        &self.bus
    }

    async fn tasks(&self) -> Result<Vec<TaskRecord>, WorkflowError> {
        let mut tasks = self.store.get_tasks(&self.id).await?;
        let order = self.record.plan.topological_order().unwrap_or_else(|_| {
            self.record
                .plan
                .tasks
                .iter()
                .map(|t| t.id.clone())
                .collect()
        });
        let rank: HashMap<&str, usize> = order
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i))
            .collect();
        tasks.sort_by_key(|t| {
            (
                rank.get(t.def.id.as_str()).copied().unwrap_or(usize::MAX),
                t.def.id.clone(),
            )
        });
        Ok(tasks)
    }

    /// Records a durable transition (persist-before-ack), then emits its
    /// observability event.
    async fn transition(
        &mut self,
        task_id: &str,
        to: TaskState,
        agent: Option<String>,
        reason: String,
        evidence: Option<String>,
    ) -> Result<(), WorkflowError> {
        let from = self
            .tasks()
            .await?
            .into_iter()
            .find(|t| t.def.id == task_id)
            .map(|t| t.state)
            .ok_or_else(|| WorkflowError::UnknownTask(task_id.to_owned()))?;
        self.store
            .record_transition(&self.id, task_id, to, agent, reason.clone(), evidence)
            .await?;
        self.emit_event(WorkflowEvent::TaskTransition {
            workflow_id: self.id.clone(),
            task_id: task_id.to_owned(),
            from,
            to,
            reason: reason.clone(),
        })
        .await?;
        Ok(())
    }

    /// Persists + publishes one event (ordering proof via seq).
    async fn emit_event(&self, event: WorkflowEvent) -> Result<(), WorkflowError> {
        let seq = self.store.record_event(&self.id, &event).await?;
        self.bus.publish(seq, event);
        Ok(())
    }

    /// Records a structured coordination message + its event.
    async fn record_message(&mut self, message: AgentMessage) -> Result<(), WorkflowError> {
        self.store.record_message(&message).await?;
        self.emit_event(WorkflowEvent::MessageRecorded {
            workflow_id: self.id.clone(),
            message,
        })
        .await?;
        Ok(())
    }

    /// Persists parsed coordination envelopes (deduplicated by message
    /// id; the comm tool may already have persisted some).
    async fn account_outbox(
        &mut self,
        agent: &str,
        task_id: Option<String>,
        envelopes: &[AgentMessage],
    ) -> Result<(), WorkflowError> {
        let known: std::collections::HashSet<String> = self
            .store
            .list_messages(&self.id, task_id.as_deref())
            .await?
            .into_iter()
            .map(|m| m.id)
            .collect();
        for mut message in envelopes.iter().cloned() {
            if message.workflow_id.0.is_empty() {
                message.workflow_id = self.id.clone();
            }
            if message.task_id.is_none() {
                message.task_id = task_id.clone();
            }
            if message.from.is_empty() {
                message.from = agent.to_owned();
            }
            if !known.contains(&message.id) {
                self.record_message(message).await?;
            }
        }
        Ok(())
    }

    async fn set_phase(&mut self, to: WorkflowPhase, reason: String) -> Result<(), WorkflowError> {
        let from = self.record.phase;
        crate::state::check_phase(from, to)?;
        self.record.phase = to;
        self.store.set_phase(&self.id, to, None).await?;
        self.emit_event(WorkflowEvent::WorkflowPhaseChanged {
            workflow_id: self.id.clone(),
            from,
            to,
            reason,
        })
        .await?;
        Ok(())
    }

    /// Recovery sweep over a resumed snapshot: honest interruption.
    async fn mark_recovery(&mut self) -> Result<(), WorkflowError> {
        for task in self.tasks().await? {
            match task.state {
                TaskState::Running => {
                    self.transition(
                        &task.def.id,
                        TaskState::Failed,
                        None,
                        "lost mid-run; recorded interrupted_by_recovery".into(),
                        Some("interrupted_by_recovery".into()),
                    )
                    .await?;
                    self.emit_event(WorkflowEvent::RecoveryInterrupted {
                        workflow_id: self.id.clone(),
                        task_id: task.def.id.clone(),
                    })
                    .await?;
                }
                TaskState::Assigned => {
                    // Assignment without a start gets rescheduled.
                    self.transition(
                        &task.def.id,
                        TaskState::Ready,
                        None,
                        "assignment superseded by recovery".into(),
                        Some("interrupted_by_recovery".into()),
                    )
                    .await?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Runs the workflow to a terminal phase; the returned report is the
    /// delivery artifact (metrics, files, gate evidence, unresolved).
    pub async fn run(mut self) -> Result<WorkflowReport, WorkflowError> {
        let mut joins: JoinMap<String, TaskOutcome> = JoinMap::new();
        let mut supervisor = Supervisor::new(self.policy());
        let mut delivery_round = 0u32;

        if self.record.phase == WorkflowPhase::Planning {
            self.set_phase(WorkflowPhase::Execution, "workflow launched".into())
                .await?;
        }
        self.emit_event(WorkflowEvent::WorkflowStarted {
            workflow_id: self.id.clone(),
            goal: self.record.goal.clone(),
        })
        .await?;

        loop {
            if self.config.cancellation.is_cancelled() {
                self.unwind(&mut joins).await?;
                return self
                    .finish(WorkflowPhase::Cancelled, "workflow cancelled".into())
                    .await;
            }

            // -- reap finished children -------------------------------
            while let Some((_task, result)) = joins.try_join_next() {
                match result {
                    Ok(outcome) => self.apply_outcome(outcome).await?,
                    Err(join_error) => {
                        return Err(WorkflowError::Run(format!(
                            "task join failed: {join_error}"
                        )));
                    }
                }
            }

            // -- supervision sweeps (stall & deadline) -----------------
            let now = crate::now_ms();
            let sweep = supervisor.running_decisions(&self.tasks().await?, now);
            self.apply_supervision_sweep(sweep, &mut joins).await?;

            // -- promote: Pending → Ready when deps are satisfied ------
            self.promote_ready(&mut supervisor).await?;

            // -- supervision rework & escalations ----------------------
            // A cancel that interrupts a task-retry approval wait loops
            // back to the cancellation check above (unwind + Cancelled).
            match self.apply_rework_decisions(&mut supervisor).await {
                Err(error) if self.cancelled_by(&error) => continue,
                other => other?,
            }

            // -- integrate completed isolated tasks --------------------
            let completed = self.tasks().await?;
            for task in &completed {
                if task.state == TaskState::Completed && !task.integrated {
                    if let Some(outcome) = self.integrate_completed(task).await? {
                        self.apply_integration(task, outcome).await?;
                    }
                }
            }

            // -- dispatch ready tasks ---------------------------------
            let tasks = self.tasks().await?;
            let dispatch = self
                .scheduler
                .dispatchable(&tasks, joins.len(), self.limits)
                .clone();
            for task_id in dispatch {
                self.start_task(&mut joins, &tasks, &task_id).await?;
            }

            // -- delivery evaluation ----------------------------------
            let tasks = self.tasks().await?;
            let all_terminal = tasks
                .iter()
                .all(|t| t.state == TaskState::Completed || t.state == TaskState::Cancelled);
            let all_integrated = tasks
                .iter()
                .all(|t| t.integrated || t.state == TaskState::Cancelled);
            let any_failure = tasks
                .iter()
                .any(|t| matches!(t.state, TaskState::Failed | TaskState::Blocked));

            if joins.is_empty() && all_terminal && all_integrated {
                if all_terminal && !any_failure {
                    // Delivery: final gates + approval + integrate.
                    self.set_phase(WorkflowPhase::Delivery, "all tasks integrated".into())
                        .await?;
                    let round = delivery_round + 1;
                    let gate_result = self.run_delivery_gates(round).await?;
                    delivery_round = round;
                    if gate_result.passed() {
                        match self.deliver().await {
                            Ok(()) => {
                                return self
                                    .finish(WorkflowPhase::Completed, "delivered".into())
                                    .await;
                            }
                            Err(WorkflowError::ApprovalRequired { fingerprint, .. }) => {
                                // Approval parked; resolve via handler.
                                let approved = self.resolve_approval(&fingerprint).await?;
                                if approved {
                                    self.deliver().await?;
                                    return self
                                        .finish(
                                            WorkflowPhase::Completed,
                                            "delivered (approved)".into(),
                                        )
                                        .await;
                                }
                                return self
                                    .finish(
                                        WorkflowPhase::Failed,
                                        "delivery denied by approval decision".into(),
                                    )
                                    .await;
                            }
                            // Cancel interrupted the delivery approval wait.
                            Err(error) if self.cancelled_by(&error) => continue,
                            Err(error) => {
                                return self
                                    .finish(
                                        WorkflowPhase::Failed,
                                        format!("delivery failed: {error}"),
                                    )
                                    .await;
                            }
                        }
                    }
                    // Bounded rework on gate failure.
                    delivery_round += 1;
                    let escalated = self
                        .handle_gate_failure(&gate_result, &mut supervisor)
                        .await?;
                    if escalated {
                        return self
                            .finish(
                                WorkflowPhase::Failed,
                                format!(
                                    "quality gates failed after bounded rounds: {}",
                                    gate_result.summary()
                                ),
                            )
                            .await;
                    }
                    self.set_phase(
                        WorkflowPhase::Execution,
                        "quality gate rework round started".into(),
                    )
                    .await?;
                } else {
                    // Completed-with-cancellations only; deliver only if
                    // the integration branch advanced.
                    let changed = self
                        .integrator
                        .changed_files(&self.base_commit)
                        .unwrap_or_default();
                    if !changed.is_empty() && all_terminal && self.deliver_safe().await? {
                        return self
                            .finish(
                                WorkflowPhase::Completed,
                                "delivered (cancellation-only workflow)".into(),
                            )
                            .await;
                    }
                    return self
                        .finish(
                            WorkflowPhase::Cancelled,
                            "workflow delivered nothing (cancellations)".into(),
                        )
                        .await;
                }
            } else if joins.is_empty() {
                let tasks = self.tasks().await?;
                let progressing = tasks.iter().any(|t| {
                    matches!(
                        t.state,
                        TaskState::Ready | TaskState::Assigned | TaskState::Running
                    ) || (t.state == TaskState::Completed && !t.integrated)
                }) || self
                    .store
                    .list_gate_results(&self.id)
                    .await
                    .map(|gates| gates.is_empty())
                    .unwrap_or(true)
                    && tasks.iter().any(|t| t.state == TaskState::Completed);
                if !progressing {
                    return self
                        .finish(
                            WorkflowPhase::Failed,
                            "workflow stalled: no schedulable work and unfinished tasks remain"
                                .into(),
                        )
                        .await;
                }
            }

            // -- bounded wait for the next event -----------------------
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        }
    }

    async fn apply_supervision_sweep(
        &mut self,
        actions: Vec<SupervisorAction>,
        joins: &mut JoinMap<String, TaskOutcome>,
    ) -> Result<(), WorkflowError> {
        for action in actions {
            let name = action.policy_name().to_owned();
            match action {
                SupervisorAction::MarkStalled { task_id, idle_for } => {
                    self.transition(
                        &task_id,
                        TaskState::Blocked,
                        None,
                        format!("stalled (no activity for {idle_for:?}) [{name}]"),
                        Some(name.clone()),
                    )
                    .await?;
                }
                SupervisorAction::FailTask { task_id, reason } => {
                    // Stop the child first; then record the failure.
                    if let Some(token) = self.child_tokens.get(&task_id) {
                        token.cancel();
                    }
                    joins.abort(&task_id);
                    self.child_tokens.remove(&task_id);
                    self.transition(
                        &task_id,
                        TaskState::Failed,
                        None,
                        format!("{reason} [{name}]"),
                        Some(name.clone()),
                    )
                    .await?;
                }
                SupervisorAction::ScheduleRework { .. }
                | SupervisorAction::Escalate { .. }
                | SupervisorAction::CancelWorkflow { .. } => {}
            }
        }
        Ok(())
    }

    /// Pending → Ready promotion + upstream-failure bounded rework.
    async fn promote_ready(&mut self, supervisor: &mut Supervisor) -> Result<(), WorkflowError> {
        let tasks = self.tasks().await?;
        for task in &tasks {
            if task.state != TaskState::Pending {
                continue;
            }
            let mut deps_satisfied = true;
            let mut failed_dep = None;
            for dep in task.deps() {
                let dep_state = tasks
                    .iter()
                    .find(|t| &t.def.id == dep)
                    .map(|t| t.state)
                    .unwrap_or(TaskState::Pending);
                match dep_state {
                    TaskState::Completed => {}
                    TaskState::Failed if failed_dep.is_none() => {
                        deps_satisfied = false;
                        failed_dep = Some(dep.clone());
                    }
                    TaskState::Cancelled => {
                        deps_satisfied = false;
                    }
                    _ => deps_satisfied = false,
                }
            }
            if deps_satisfied {
                self.transition(
                    &task.def.id,
                    TaskState::Ready,
                    None,
                    "deps satisfied; queued".into(),
                    None,
                )
                .await?;
            } else if let Some(dep) = failed_dep {
                // Upstream failure: bounded rework of this task (recorded
                // durably), so the loop can re-run it after the dep's own
                // bounded rework or escalation.
                if supervisor.rework_granted < supervisor.policy.max_rework_tasks
                    && task.rework_rounds < supervisor.policy.rework_rounds
                {
                    supervisor.rework_granted += 1;
                    self.metrics.rework_rounds += 1;
                    let reason = format!("upstream task {dep} failed; scheduled bounded rework");
                    let mut tasks = self.tasks().await?;
                    {
                        let target = tasks
                            .iter_mut()
                            .find(|t| t.def.id == task.def.id)
                            .expect("task iterated above");
                        target.rework_rounds += 1;
                    }
                    self.store.put_tasks(&self.id, &tasks).await?;
                    self.transition(
                        &task.def.id,
                        TaskState::Ready,
                        None,
                        reason.clone(),
                        Some("bounded_rework".into()),
                    )
                    .await?;
                    self.emit_event(WorkflowEvent::ReworkScheduled {
                        workflow_id: self.id.clone(),
                        task_id: task.def.id.clone(),
                        round: task.rework_rounds + 1,
                        reason,
                    })
                    .await?;
                }
            }
        }
        Ok(())
    }

    /// Blocked/Failed tasks: bounded rework grants (rework_decisions),
    /// escalations beyond the budget.
    async fn apply_rework_decisions(
        &mut self,
        supervisor: &mut Supervisor,
    ) -> Result<(), WorkflowError> {
        let tasks = self.tasks().await?;
        let decisions = supervisor.rework_decisions(&tasks);
        for action in decisions {
            match action {
                SupervisorAction::ScheduleRework {
                    task_id, reason, ..
                } => {
                    self.grant_rework(&task_id, &reason).await?;
                    supervisor.rework_granted += 1;
                    self.metrics.rework_rounds += 1;
                }
                SupervisorAction::Escalate { task_id, reason } => {
                    // The rework budget as the supervisor saw it, stored
                    // with the request so every surface shows the same
                    // numbers without recomputing them.
                    let rounds_used = tasks
                        .iter()
                        .find(|task| task.def.id == task_id)
                        .map(|task| task.rework_rounds)
                        .unwrap_or_default();
                    let budget = serde_json::json!({
                        "roundsUsed": rounds_used,
                        "roundsAllowed": supervisor.policy.rework_rounds,
                        "reworkTasksUsed": supervisor.rework_granted,
                        "reworkTasksAllowed": supervisor.policy.max_rework_tasks,
                    });
                    let approved = self.request_task_retry(&task_id, &reason, budget).await?;
                    if approved {
                        self.grant_rework(&task_id, &format!("human approved retry: {reason}"))
                            .await?;
                    } else {
                        self.transition(
                            &task_id,
                            TaskState::Cancelled,
                            None,
                            format!("retry denied; cancelled: {reason}"),
                            Some("retry_denied".into()),
                        )
                        .await?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Durable approval request for one task's retry (§3G). `budget`
    /// carries the rework counts at escalation time (`roundsUsed`,
    /// `roundsAllowed`, `reworkTasksUsed`, `reworkTasksAllowed`).
    async fn request_task_retry(
        &mut self,
        task_id: &str,
        reason: &str,
        budget: serde_json::Value,
    ) -> Result<bool, WorkflowError> {
        let request = ApprovalRequest::new(
            self.id.clone(),
            "task_retry",
            serde_json::json!({
                "taskId": task_id.to_owned(),
                "reason": reason.to_owned(),
                "budget": budget,
            }),
        );
        let exists = self
            .store
            .get_approval(&self.id, &request.id)
            .await?
            .is_some();
        if !exists {
            self.store.upsert_approval(&request).await?;
            self.emit_event(WorkflowEvent::ApprovalRequested {
                workflow_id: self.id.clone(),
                fingerprint: request.id.clone(),
                action: format!("task retry {task_id}: {reason}"),
            })
            .await?;
        }
        self.resolve_approval(&request.id).await
    }

    async fn grant_rework(&mut self, task_id: &str, reason: &str) -> Result<(), WorkflowError> {
        let mut tasks = self.tasks().await?;
        let round = {
            let target = tasks
                .iter_mut()
                .find(|t| t.def.id == task_id)
                .ok_or_else(|| WorkflowError::UnknownTask(task_id.to_owned()))?;
            target.rework_rounds += 1;
            target.integrated = false;
            target.started_at_ms = None;
            target.rework_rounds
        };
        self.store.put_tasks(&self.id, &tasks).await?;
        self.transition(
            task_id,
            TaskState::Ready,
            None,
            format!("bounded rework: {reason} [round {round}]"),
            Some("bounded_rework".into()),
        )
        .await?;
        self.emit_event(WorkflowEvent::ReworkScheduled {
            workflow_id: self.id.clone(),
            task_id: task_id.to_owned(),
            round,
            reason: reason.to_owned(),
        })
        .await?;
        Ok(())
    }

    /// Assigns + runs one task: resolves the round workspace (new task
    /// worktree per round), spawns through the multi-agent runtime,
    /// persists both state transitions first.
    async fn start_task(
        &mut self,
        joins: &mut JoinMap<String, TaskOutcome>,
        tasks: &[TaskRecord],
        task_id: &str,
    ) -> Result<(), WorkflowError> {
        let task = tasks
            .iter()
            .find(|t| t.def.id == task_id)
            .ok_or_else(|| WorkflowError::UnknownTask(task_id.to_owned()))?;
        let def = task.def.clone();
        let round = task.rework_rounds + 1;
        let agent_def = self.agent_for_task(&def.role, task_id)?;
        let agent_name = agent_def.name.clone();
        let isolated = matches!(agent_def.isolation, crate::spec::IsolationDef::GitWorktree);
        // Round base: fresh work is cut from integration tip so rework
        // resolves on top of what already merged (ADR 0032).
        let round_base = if round > 1 {
            self.integrator.integration_branch.clone()
        } else {
            self.base_commit.clone()
        };
        let artifact = if isolated {
            // A new round supersedes the previous round's worktree (its
            // artifacts live on the round branch already).
            if let Some(previous) = self.artifacts.get(&def.id) {
                if let Some(worktree) = &previous.worktree {
                    crate::executor::remove_worktree(worktree);
                }
            }
            create_task_worktree(&self.config.workspace, &def.id, round, &round_base)?
        } else {
            TaskExecutionArtifacts {
                task_id: def.id.clone(),
                round: 1,
                branch: None,
                worktree: None,
                base: Some(self.base_commit.clone()),
            }
        };
        self.artifacts.insert(def.id.clone(), artifact.clone());
        self.rounds.set(&agent_name, round);

        let notes = if round > 1 {
            Some(
                self.reports
                    .get(&def.id)
                    .cloned()
                    .unwrap_or_else(|| "previous round details in workflow history".into()),
            )
        } else {
            None
        };
        let mut dep_reports = Vec::new();
        for dep in &def.deps {
            let report = self.reports.get(dep).cloned().unwrap_or_default();
            dep_reports.push((dep.clone(), report));
        }
        let prompt = TaskPrompt::render(&def, &dep_reports, &artifact, notes.as_deref());

        // Persist-before-ack: assignment + start records, then spawn.
        self.transition(
            task_id,
            TaskState::Assigned,
            Some(agent_name.clone()),
            format!("assigned to {agent_name} (round {round})"),
            None,
        )
        .await?;
        self.emit_event(WorkflowEvent::TaskAssigned {
            workflow_id: self.id.clone(),
            task_id: task_id.to_owned(),
            agent: agent_name.clone(),
            role: def.role.clone(),
        })
        .await?;
        self.transition(
            task_id,
            TaskState::Running,
            Some(agent_name.clone()),
            "agent started".into(),
            None,
        )
        .await?;

        let runtime = self.runtime.clone();
        let workspace = artifact
            .worktree
            .clone()
            .unwrap_or_else(|| self.config.workspace.clone());
        let token = self.config.cancellation.child_token();
        self.child_tokens.insert(def.id.clone(), token.clone());

        let task_state_id = def.id.clone();
        let workflow_id = self.id.clone();
        let agent_for_closure = agent_name.clone();
        let _isolated = isolated;
        joins.spawn(task_state_id, async move {
            let child = runtime
                .delegate(&agent_for_closure, &prompt, &workspace, token, 0)
                .await;
            match child {
                Ok(child) => TaskOutcome::from_child(workflow_id, child, &artifact),
                Err(error) => TaskOutcome {
                    task_id: artifact.task_id.clone(),
                    agent_name: Some(agent_for_closure.clone()),
                    status: agentos_multi::ChildStatus::Failed {
                        error: error.to_string(),
                    },
                    text: String::new(),
                    usage: agentos_core::Usage::default(),
                    turns: 0,
                    tool_calls: 0,
                    messages: Vec::new(),
                    artifacts: artifact,
                },
            }
        });
        self.metrics.task_executions += 1;
        Ok(())
    }

    /// Turns one child run into durable outcome handling.
    async fn apply_outcome(&mut self, outcome: TaskOutcome) -> Result<(), WorkflowError> {
        let task_id = outcome.task_id.clone();
        self.account_outbox(
            outcome.agent_name.as_deref().unwrap_or("agent"),
            Some(task_id.clone()),
            &outcome.messages,
        )
        .await?;

        self.metrics.turns += u64::from(outcome.turns);
        self.metrics.tool_calls += u64::from(outcome.tool_calls);
        self.metrics.input_tokens += outcome.usage.input_tokens;
        self.metrics.output_tokens += outcome.usage.output_tokens;
        if !outcome.text.trim().is_empty() {
            self.reports.insert(task_id.clone(), outcome.text.clone());
        }

        match outcome.status {
            agentos_multi::ChildStatus::Completed => {
                // Worktree integrity: an isolated completion must have
                // committed artifacts on its task branch (honest
                // failure — never a silent "nothing happened").
                if let Some(worktree) = &outcome.artifacts.worktree {
                    if let Err(error) =
                        ensure_committed(worktree, &task_id, outcome.artifacts.round)
                    {
                        self.transition(
                            &task_id,
                            TaskState::Failed,
                            None,
                            format!("artifact commit failed: {error}"),
                            Some("worktree_commit_check".into()),
                        )
                        .await?;
                        return Ok(());
                    }
                    if let Some(base) = &outcome.artifacts.base {
                        if let Some(branch) = &outcome.artifacts.branch {
                            if !self.integrator.branch_has_work(branch, base) {
                                self.transition(
                                    &task_id,
                                    TaskState::Failed,
                                    None,
                                    "agent finished without publishing any \
                                     artifact on its task branch"
                                        .into(),
                                    Some("worktree_commit_check".into()),
                                )
                                .await?;
                                return Ok(());
                            }
                        }
                    }
                }
                self.transition(
                    &task_id,
                    TaskState::Completed,
                    None,
                    "completed".into(),
                    None,
                )
                .await?;
            }
            agentos_multi::ChildStatus::Failed { error } => {
                self.transition(
                    &task_id,
                    TaskState::Failed,
                    None,
                    format!("failed: {error}"),
                    Some("agent_failed".into()),
                )
                .await?;
            }
            agentos_multi::ChildStatus::Cancelled => {
                // Supervisor cancellation races record as Failed (budget
                // is enforced); user-facing cancel unwinds separately.
                if self.config.cancellation.is_cancelled() {
                    self.transition(
                        &task_id,
                        TaskState::Cancelled,
                        None,
                        "cancelled".into(),
                        None,
                    )
                    .await?;
                } else {
                    self.transition(
                        &task_id,
                        TaskState::Failed,
                        None,
                        "agent run cancelled by supervisor".into(),
                        Some("supervisor_cancel".into()),
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    /// Integration of one newly-completed task round.
    async fn integrate_completed(
        &mut self,
        task: &TaskRecord,
    ) -> Result<Option<IntegrationOutcome>, WorkflowError> {
        let Some(artifact) = self.artifacts.get(&task.def.id).cloned() else {
            return Ok(Some(IntegrationOutcome::NothingToMerge {
                detail: format!(
                    "task {} ran in the shared workspace (no branch to merge)",
                    task.def.id
                ),
            }));
        };
        let Some(branch) = artifact.branch.clone() else {
            return Ok(Some(IntegrationOutcome::NothingToMerge {
                detail: format!(
                    "task {} ran in the shared workspace (no branch to merge)",
                    task.def.id
                ),
            }));
        };
        if let Some(worktree) = &artifact.worktree {
            if let Err(e) = ensure_committed(worktree, &task.def.id, artifact.round) {
                return Err(WorkflowError::Integration(e.to_string()));
            }
        }
        let base = artifact
            .base
            .clone()
            .unwrap_or_else(|| self.base_commit.clone());
        if !self.integrator.branch_has_work(&branch, &base) {
            return Ok(Some(IntegrationOutcome::NothingToMerge {
                detail: format!("task {} produced no commits", task.def.id),
            }));
        }
        let action = IntegrationAction {
            task_branch: branch,
            integration_branch: self.integrator.integration_branch.clone(),
            task_id: task.def.id.clone(),
        };
        Ok(Some(self.integrator.merge_task_branch(&action)?))
    }

    async fn apply_integration(
        &mut self,
        task: &TaskRecord,
        outcome: IntegrationOutcome,
    ) -> Result<(), WorkflowError> {
        self.emit_event(WorkflowEvent::IntegrationOutcome {
            workflow_id: self.id.clone(),
            task_id: task.def.id.clone(),
            detail: match &outcome {
                IntegrationOutcome::Merged { commit } => format!("merged {commit}"),
                IntegrationOutcome::FastForward { commit } => format!("fast-forward {commit}"),
                IntegrationOutcome::NothingToMerge { detail } => {
                    format!("nothing to merge: {detail}")
                }
                IntegrationOutcome::Conflict { paths, .. } => {
                    format!("conflict paths: {}", paths.join(", "))
                }
            },
        })
        .await?;

        match outcome {
            IntegrationOutcome::Merged { .. } | IntegrationOutcome::FastForward { .. } => {
                self.mark_integrated(&task.def.id, outcome.commit().map(str::to_owned))
                    .await?;
                if let Some(artifact) = self.artifacts.get(&task.def.id).cloned() {
                    if let Some(worktree) = artifact.worktree {
                        remove_worktree(&worktree);
                    }
                }
            }
            IntegrationOutcome::NothingToMerge { detail } => {
                // Shared-workspace task or empty branch: integration is
                // vacuously complete for this task.
                self.mark_integrated(&task.def.id, None).await?;
                let _ = detail;
            }
            IntegrationOutcome::Conflict { paths, detail } => {
                self.metrics.conflicts += 1;
                self.metrics.rework_rounds += 1;
                let mut tasks = self.tasks().await?;
                let round = {
                    let record = tasks
                        .iter_mut()
                        .find(|t| t.def.id == task.def.id)
                        .ok_or_else(|| WorkflowError::UnknownTask(task.def.id.clone()))?;
                    record.rework_rounds += 1;
                    record.integrated = false;
                    record.rework_rounds
                };
                self.store.put_tasks(&self.id, &tasks).await?;
                self.transition(
                    &task.def.id,
                    TaskState::Ready,
                    None,
                    format!(
                        "integration rework: {detail} (paths: {}) [round {}]",
                        paths.join(", "),
                        round
                    ),
                    Some("integration_conflict".into()),
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Marks a task's artifacts as merged (completion evidence) without
    /// breaking the terminal state rule.
    async fn mark_integrated(
        &mut self,
        task_id: &str,
        commit: Option<String>,
    ) -> Result<(), WorkflowError> {
        let mut tasks = self.tasks().await?;
        {
            let record = tasks
                .iter_mut()
                .find(|t| t.def.id == task_id)
                .ok_or_else(|| WorkflowError::UnknownTask(task_id.to_owned()))?;
            record.integrated = true;
            record.detail = format!(
                "integrated {}",
                commit.as_deref().unwrap_or("(shared workspace)")
            );
        }
        self.store.put_tasks(&self.id, &tasks).await?;
        self.reports.insert(
            task_id.to_owned(),
            format!(
                "integrated {}; artifacts live on {}",
                commit.as_deref().unwrap_or("(shared implementation)"),
                self.integrator.integration_branch
            ),
        );
        Ok(())
    }

    async fn run_delivery_gates(&mut self, round: u32) -> Result<GateRoundResult, WorkflowError> {
        let mut results = Vec::new();
        let names = self.delivery_gate_names();
        for name in names {
            let gate = self
                .record
                .team
                .gate(&name)
                .ok_or_else(|| WorkflowError::UnknownGate(name.clone()))?
                .clone();
            let result = match &gate.kind {
                crate::spec::GateKind::Shell { .. } => {
                    let mut result = self.runner.run(&name, &gate.kind, None).await?;
                    result.round = round;
                    result
                }
                crate::spec::GateKind::AgentReview { .. } => {
                    self.run_review_gate(&name, round).await?
                }
            };
            self.store.record_gate_result(&self.id, &result).await?;
            self.emit_event(WorkflowEvent::GateEvaluated {
                workflow_id: self.id.clone(),
                gate: name.clone(),
                verdict: result.verdict,
                round,
                evidence: result.evidence.clone(),
            })
            .await?;
            results.push(result);
        }
        Ok(GateRoundResult { results })
    }

    fn delivery_gate_names(&self) -> Vec<String> {
        if self.record.team.workflow.delivery_gates.is_empty() {
            self.record
                .team
                .gates
                .iter()
                .map(|g| g.name.clone())
                .collect()
        } else {
            self.record.team.workflow.delivery_gates.clone()
        }
    }

    /// Reviewer-role agent reviews the integration diff; verdict must be
    /// strict JSON (missing/malformed = evidence-backed FAIL, honest).
    async fn run_review_gate(
        &mut self,
        name: &str,
        round: u32,
    ) -> Result<GateResult, WorkflowError> {
        let gate = self
            .record
            .team
            .gate(name)
            .ok_or_else(|| WorkflowError::UnknownGate(name.to_owned()))?
            .clone();
        let agent = (match &gate.kind {
            crate::spec::GateKind::AgentReview { agent } => agent.clone(),
            _ => None,
        })
        .or_else(|| {
            self.record
                .team
                .agents
                .iter()
                .find(|a| a.role == "reviewer")
                .map(|a| a.name.clone())
        })
        .ok_or_else(|| WorkflowError::GateError {
            gate: name.to_owned(),
            detail: "no reviewer agent registered".into(),
        })?;

        let diff_stat = self
            .integrator
            .diff_stat(&self.base_commit)
            .unwrap_or_default();
        let changed = self
            .integrator
            .changed_files(&self.base_commit)
            .unwrap_or_default();
        let prompt = format!(
            "Review the integrated changes for workflow {} (integration \
             branch `{}`).\nChanged files:\n{}\n\nDiff summary:\n{}\n\n\
             Respond with EXACTLY ONE JSON object and nothing else: \
             {{\"verdict\":\"pass\"|\"fail\", \"findings\":[\"...\"]}}. \
             Fail for anything violating the tasks' acceptance criteria, \
             correctness, security, or style.",
            self.id,
            self.integrator.integration_branch,
            changed.join("\n"),
            diff_stat
        );
        let workspace = self.config.workspace.clone();
        // Bounded resilience: a gateway may license-throttle a request
        // into an empty completion; retry the review once (policy, not
        // model judgment) so the gate's FAIL is earned, not accidental.
        let mut child = self
            .runtime
            .delegate(
                &agent,
                &prompt,
                &workspace,
                self.config.cancellation.child_token(),
                0,
            )
            .await;
        let empty = matches!(
            &child,
            Ok(child) if child.text.trim().is_empty()
        );
        if empty {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            child = self
                .runtime
                .delegate(
                    &agent,
                    &prompt,
                    &workspace,
                    self.config.cancellation.child_token(),
                    0,
                )
                .await;
        }
        let mut evidence = serde_json::json!({
            "agent": agent,
            "changedFiles": changed,
            "diffStat": diff_stat,
        });
        let verdict = match child {
            Ok(child) => {
                // Convert raw frames; dedup happens in persistence.
                let mut envelopes: Vec<AgentMessage> = Vec::new();
                for frame in &child.outbox {
                    match AgentMessage::from_mailbox_frame(frame) {
                        Some(mut envelope) => {
                            if envelope.workflow_id.0.is_empty() {
                                envelope.workflow_id = self.id.clone();
                            }
                            envelopes.push(envelope);
                        }
                        None => {
                            envelopes.push(AgentMessage::new(
                                self.id.clone(),
                                MessageKind::ProgressUpdate,
                                child.agent.clone(),
                                "supervisor",
                                None,
                                format!("{}/{}/review", self.id, name),
                                MessagePayload::Text {
                                    text: frame.body.clone(),
                                },
                            ));
                        }
                    }
                }
                self.account_outbox(&child.agent, None, &envelopes).await?;
                self.metrics.turns += u64::from(child.turns);
                self.metrics.tool_calls += u64::from(child.tool_calls);
                match parse_review_verdict(&child.text) {
                    Ok(verdict) => {
                        evidence["response"] = serde_json::json!(child.text);
                        verdict
                    }
                    Err(detail) => {
                        evidence["responseError"] =
                            serde_json::json!(format!("{detail}: text={:?}", child.text));
                        GateVerdict::Fail
                    }
                }
            }
            Err(error) => {
                evidence["runError"] = serde_json::json!(error.to_string());
                GateVerdict::Fail
            }
        };
        Ok(GateResult {
            gate: name.to_owned(),
            verdict,
            round,
            evidence,
            at_ms: crate::now_ms(),
        })
    }

    /// Delivery: advance the working branch to the integration tip,
    /// honoring a `deliver` approval gate (parked durably first).
    async fn deliver(&mut self) -> Result<(), WorkflowError> {
        let tip = self
            .integrator
            .rev(&self.integrator.integration_branch.clone())?;
        if self.record.team.workflow.requires_approval("deliver") {
            let request = ApprovalRequest::new(
                self.id.clone(),
                "deliver",
                serde_json::json!({
                    "branch": self.target_branch,
                    "tip": tip,
                    "integrationBranch": self.integrator.integration_branch,
                }),
            );
            let exists = self
                .store
                .get_approval(&self.id, &request.id)
                .await?
                .is_some();
            if !exists {
                self.store.upsert_approval(&request).await?;
                self.emit_event(WorkflowEvent::ApprovalRequested {
                    workflow_id: self.id.clone(),
                    fingerprint: request.id.clone(),
                    action: format!("deliver to {}: {tip}", self.target_branch),
                })
                .await?;
            }
            let approved = self.resolve_approval(&request.id).await?;
            if !approved {
                return Err(WorkflowError::ApprovalRequired {
                    action: "deliver".into(),
                    fingerprint: request.id,
                });
            }
        }
        self.integrator
            .deliver_to_branch(&self.target_branch.clone())?;
        Ok(())
    }

    /// Delivery without a working-branch move (cancellation-only path).
    async fn deliver_safe(&mut self) -> Result<bool, WorkflowError> {
        // Only deliver when the integration branch moved beyond the base.
        let tip = self.integrator.rev(&self.integrator.integration_branch)?;
        Ok(tip != self.base_commit)
    }

    async fn resolve_approval(&mut self, fingerprint: &str) -> Result<bool, WorkflowError> {
        let record = self
            .store
            .get_approval(&self.id, fingerprint)
            .await?
            .ok_or_else(|| WorkflowError::Store(format!("approval {fingerprint} vanished")))?;
        if let Some(decision) = &record.decision {
            return Ok(decision.approved);
        }
        // Every approval wait (delivery, task retry) parks here, so this
        // is where a cancel must land: the wait races the workflow's
        // cancellation token instead of blocking until someone decides.
        let approvals = self.config.approvals.clone();
        let cancellation = self.config.cancellation.clone();
        let decision = tokio::select! {
            biased;
            () = cancellation.cancelled() => None,
            decided = approvals.decide(&record) => Some(decided?),
        };
        let Some(decision) = decision else {
            self.close_cancelled_approval(fingerprint).await?;
            return Err(WorkflowError::Cancelled(format!(
                "approval {fingerprint} closed by workflow cancel"
            )));
        };
        self.store
            .decide_approval(&self.id, fingerprint, &decision)
            .await?;
        // The HTTP surface records ApprovalDecided the moment the operator
        // decides (authority `operator-over-http`) so UIs see it instantly;
        // emitting again here would duplicate the audit trail. Only
        // engine-internal decisions emit their own event.
        if decision.authority != "operator-over-http" {
            self.emit_event(WorkflowEvent::ApprovalDecided {
                workflow_id: self.id.clone(),
                fingerprint: fingerprint.to_owned(),
                approved: decision.approved,
                authority: decision.authority.clone(),
                cancelled: decision.cancelled,
            })
            .await?;
        }
        Ok(decision.approved)
    }

    /// True when `error` is an approval wait that the workflow's own
    /// cancel interrupted (the run loop then unwinds to Cancelled).
    fn cancelled_by(&self, error: &WorkflowError) -> bool {
        error.is_cancellation() && self.config.cancellation.is_cancelled()
    }

    /// Durably closes a parked approval as cancelled (neither approved
    /// nor rejected) after a workflow cancel interrupted its wait. A
    /// decision that landed first is kept. The check and the write run
    /// under the same write lock the HTTP decide path holds, so a late
    /// operator decision and the close cannot both win.
    async fn close_cancelled_approval(&mut self, fingerprint: &str) -> Result<(), WorkflowError> {
        let closed = {
            let _guard = agentos_session::sqlite::global_write_lock().lock().await;
            let pending = self
                .store
                .get_approval(&self.id, fingerprint)
                .await?
                .is_some_and(|record| record.decision.is_none());
            if pending {
                self.store
                    .decide_approval(&self.id, fingerprint, &ApprovalDecision::cancelled())
                    .await?;
            }
            pending
        };
        if closed {
            self.emit_event(WorkflowEvent::ApprovalDecided {
                workflow_id: self.id.clone(),
                fingerprint: fingerprint.to_owned(),
                approved: false,
                authority: ApprovalDecision::CANCELLED_AUTHORITY.into(),
                cancelled: true,
            })
            .await?;
        }
        Ok(())
    }

    /// Bounded rework after gate failure: grant one more round to
    /// implementation tasks until supervision budgets run out. Returns
    /// `true` when escalation is required (nothing left to grant).
    async fn handle_gate_failure(
        &mut self,
        gate_result: &GateRoundResult,
        supervisor: &mut Supervisor,
    ) -> Result<bool, WorkflowError> {
        let mut granted = false;
        let candidates: Vec<(String, u32)> = self
            .tasks()
            .await?
            .into_iter()
            .filter(|t| t.state == TaskState::Completed)
            .map(|t| (t.def.id, t.rework_rounds))
            .collect();
        for (task_id, rounds) in candidates {
            if rounds >= supervisor.policy.rework_rounds
                || supervisor.rework_granted >= supervisor.policy.max_rework_tasks
            {
                continue;
            }
            supervisor.rework_granted += 1;
            granted = true;
            self.grant_rework(
                &task_id,
                &format!("delivery gate failed: {}", gate_result.summary()),
            )
            .await?;
        }
        Ok(!granted)
    }

    /// User-facing cancel: stop children, record Cancelled states.
    async fn unwind(
        &mut self,
        joins: &mut JoinMap<String, TaskOutcome>,
    ) -> Result<(), WorkflowError> {
        for token in self.child_tokens.values() {
            token.cancel();
        }
        joins.abort_all();
        for artifact in self.artifacts.values() {
            if let Some(worktree) = &artifact.worktree {
                remove_worktree(worktree);
            }
        }
        for task in self.tasks().await? {
            if !task.state.is_terminal() {
                self.store
                    .record_transition(
                        &self.id,
                        &task.def.id,
                        TaskState::Cancelled,
                        None,
                        "workflow cancelled".into(),
                        Some("operator".into()),
                    )
                    .await
                    .ok();
            }
        }
        Ok(())
    }

    async fn finish(
        mut self,
        phase: WorkflowPhase,
        detail: String,
    ) -> Result<WorkflowReport, WorkflowError> {
        for artifact in self.artifacts.values() {
            if let Some(worktree) = &artifact.worktree {
                remove_worktree(worktree);
            }
        }
        if !self.record.phase.is_terminal() {
            self.record.phase = phase;
            let _ = self
                .store
                .set_phase(&self.id, phase, Some(detail.clone()))
                .await;
        }
        self.metrics.duration_ms = crate::now_ms().saturating_sub(self.started_at);
        self.emit_event(WorkflowEvent::WorkflowTerminal {
            workflow_id: self.id.clone(),
            phase,
            detail: detail.clone(),
        })
        .await?;

        let tasks = self.tasks().await?;
        let changed_files = self
            .integrator
            .changed_files(&self.base_commit)
            .unwrap_or_default();
        let diff_stat = self.integrator.diff_stat(&self.base_commit).ok();
        let integration_tip = self
            .integrator
            .rev(&self.integrator.integration_branch)
            .ok();
        let gates = self
            .store
            .list_gate_results(&self.id)
            .await
            .unwrap_or_default();
        let mut unresolved: Vec<String> = tasks
            .iter()
            .filter(|t| matches!(t.state, TaskState::Failed | TaskState::Blocked))
            .map(|t| format!("task {}: {}", t.def.id, t.detail))
            .collect();
        if !detail.is_empty() && self.record.phase != WorkflowPhase::Completed {
            unresolved.push(detail);
        }
        if let Ok(parked) = self.store.pending_approvals(&self.id).await {
            for request in parked {
                unresolved.push(format!(
                    "pending approval {} ({})",
                    &request.id[..16.min(request.id.len())],
                    request.action_kind
                ));
            }
        }
        Ok(WorkflowReport {
            goal: self.record.goal.clone(),
            phase: self.record.phase,
            changed_files,
            diff_stat,
            tasks: tasks
                .iter()
                .map(|t| TaskSummary {
                    task_id: t.def.id.clone(),
                    state: t.state,
                    attempts: t.attempts,
                    rework_rounds: t.rework_rounds,
                    integrated: t.integrated,
                    detail: t.detail.clone(),
                })
                .collect(),
            gates,
            unresolved,
            metrics: self.metrics.clone(),
            integration_tip,
        })
    }
}

/// Parses strict reviewer JSON: {"verdict":"pass"|"fail","findings":[...]}.
pub fn parse_review_verdict(text: &str) -> Result<GateVerdict, String> {
    let trimmed = text.trim();
    let start = trimmed
        .find('{')
        .ok_or_else(|| "no JSON in reviewer text".to_owned())?;
    let end = trimmed
        .rfind('}')
        .ok_or_else(|| "no JSON end in reviewer text".to_owned())?;
    if start >= end {
        return Err("empty JSON in reviewer text".to_owned());
    }
    let value: serde_json::Value = serde_json::from_str(&trimmed[start..=end])
        .map_err(|e| format!("reviewer JSON parse error: {e}"))?;
    match value.get("verdict").and_then(|v| v.as_str()) {
        Some("pass") => Ok(GateVerdict::Pass),
        Some("fail") => Ok(GateVerdict::Fail),
        other => Err(format!("unknown verdict {other:?}")),
    }
}
