//! Aggregated server state: settings, the shared agent, durable stores,
//! the execution supervisor and the readiness/shutdown coordination.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio_util::sync::CancellationToken;

use agentos::Agent;
use agentos::auto_mode::{Mode, Reviewer};
use agentos::session::SessionStore;

use crate::ServerSettings;
use crate::auto_log::AutoLog;
use crate::broker::PermissionBroker;
use crate::persist::ExecutionStore;
use crate::providers::ProviderCatalog;
use crate::supervisor::Supervisor;
/// Named provider metadata for `/api/v1/providers` (never credentials).
/// `credential` is a masked *source* description (`env:NAME`, `stored`,
/// or None) — never a secret value.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProviderMeta {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

/// Server construction surface.
pub struct ServerConfig {
    /// The single configured agent (same builder the CLI embeds).
    pub agent: Agent,
    /// Durable store operating the session endpoints.
    pub store: Arc<dyn SessionStore>,
    /// Path of the SQLite database the execution tables join
    /// (typically the same file as the session store).
    pub db_path: PathBuf,
    /// Bearer token; unauthenticated = local development only.
    pub api_key: Option<String>,
    /// Provider metadata for discovery endpoints.
    pub providers: Vec<ProviderMeta>,
    pub settings: ServerSettings,
    /// Skill discovery roots in precedence order (v0.11: read-only
    /// Skills surface). Empty = the endpoint reports no skills.
    pub skill_roots: Vec<(String, PathBuf)>,
    /// Configured provider instances for team workflows (role-agent
    /// model specs route against these). Empty = first-party only.
    pub workflow_providers: Vec<(String, Arc<dyn agentos_core::provider::Provider>)>,
    /// Fallback models and chains of the operator's own agent, shared with
    /// the role agents of team workflows. Empty = no fallback for them.
    pub model_fallback: agentos::ModelFallback,
    /// Identity package directory (contains `SOUL.md` + avatar). `None`
    /// = the built-in neutral identity is used (spec §8).
    pub identity_package: Option<PathBuf>,
    /// The folder whose configuration names the color of the dragon. `None`
    /// = no color.
    pub config_root: Option<PathBuf>,
    /// Conversational memory (`LocalMemory` or `MemoryOsMemory`). `None`
    /// = the deployment runs without memory.
    pub memory: Option<Arc<dyn agentos_memory::Memory>>,
    /// Reminder rows the agent's reminder tools write; the server posts
    /// them to Discord when due. `None` = no reminders.
    pub reminders: Option<Arc<crate::reminders::ReminderStore>>,
    /// Coding workers; the server tells people in chat when a coding job
    /// they started ends. `None` = no coding handoff.
    pub coding: Option<Arc<crate::coding::CodingRouter>>,
    /// Pending `ask_user` questions; the gateway attaches its question
    /// cards to it. `None` = no clarifying questions.
    pub questions: Option<Arc<crate::questions::QuestionBoard>>,
    /// Scheduled SQLite snapshots and the databases they cover. `None` or
    /// `enabled: false` = the server writes no backups.
    pub backup: Option<crate::backup::BackupSettings>,
    /// `permissions.mode`, and the model that reviews unclear calls.
    pub auto_mode: (Mode, Option<Reviewer>),
}

impl ServerConfig {
    /// Construction helper used by tests/CLI.
    pub fn new(
        agent: Agent,
        store: Arc<dyn SessionStore>,
        db_path: PathBuf,
        settings: ServerSettings,
        providers: Vec<ProviderMeta>,
    ) -> Self {
        Self {
            api_key: settings.api_key.clone(),
            agent,
            store,
            db_path,
            providers,
            settings,
            skill_roots: Vec::new(),
            workflow_providers: Vec::new(),
            model_fallback: agentos::ModelFallback::default(),
            identity_package: None,
            config_root: None,
            memory: None,
            reminders: None,
            coding: None,
            questions: None,
            backup: None,
            auto_mode: (Mode::Ask, None),
        }
    }

    /// Sets which calls of the owner need a card (see
    /// [`agentos::auto_mode`]).
    pub fn with_auto_mode(mut self, mode: Mode, reviewer: Option<Reviewer>) -> Self {
        self.auto_mode = (mode, reviewer);
        self
    }

    /// Sets the snapshot schedule and the SQLite files it covers (CLI
    /// `serve` builds it from the `backup` config block).
    pub fn with_backup(mut self, backup: crate::backup::BackupSettings) -> Self {
        self.backup = Some(backup);
        self
    }

    /// Sets the board the agent's `ask_user` tool waits on; the gateway
    /// posts its questions as cards and records the answers.
    pub fn with_questions(mut self, questions: Arc<crate::questions::QuestionBoard>) -> Self {
        self.questions = Some(questions);
        self
    }

    /// Sets the reminder store the agent's reminder tools write to; the
    /// gateway posts due reminders back into their conversations.
    pub fn with_reminders(mut self, reminders: Arc<crate::reminders::ReminderStore>) -> Self {
        self.reminders = Some(reminders);
        self
    }

    /// Sets the coding router whose finished jobs the gateway announces.
    pub fn with_coding(mut self, coding: Arc<crate::coding::CodingRouter>) -> Self {
        self.coding = Some(coding);
        self
    }

    /// Sets the conversational memory the gateway records to and recalls
    /// from (CLI `serve` builds it from the `memory` config block).
    pub fn with_memory(mut self, memory: Arc<dyn agentos_memory::Memory>) -> Self {
        self.memory = Some(memory);
        self
    }

    /// Sets the skill discovery roots (CLI `serve` wires the same
    /// precedence the agent builder uses).
    pub fn with_skill_roots(mut self, roots: Vec<(String, PathBuf)>) -> Self {
        self.skill_roots = roots;
        self
    }

    /// Sets the provider instances team workflows resolve model specs
    /// against (CLI `serve` wires the same instances the agent uses).
    pub fn with_workflow_providers(
        mut self,
        providers: Vec<(String, Arc<dyn agentos_core::provider::Provider>)>,
    ) -> Self {
        self.workflow_providers = providers;
        self
    }

    /// Sets the fallback models and chains team workflow role agents use
    /// (CLI `serve` passes the ones the operator's own agent was built
    /// with, so they share one health state).
    pub fn with_model_fallback(mut self, fallback: agentos::ModelFallback) -> Self {
        self.model_fallback = fallback;
        self
    }

    /// Sets the identity package directory (`identities/orbi`, …). The
    /// package loads (and validates) during [`ServerState::start`]; a
    /// failure falls back to the neutral identity instead of failing the
    /// deployment (spec §5/§10).
    pub fn with_identity_package(mut self, identity_package: PathBuf) -> Self {
        self.identity_package = Some(identity_package);
        self
    }

    /// Sets the folder whose configuration is read for the color of the
    /// dragon, each time Studio asks.
    pub fn with_config_root(mut self, config_root: PathBuf) -> Self {
        self.config_root = Some(config_root);
        self
    }
}

/// Assembled server state.
pub struct ServerState {
    pub settings: ServerSettings,
    pub agent: Agent,
    pub store: Arc<dyn SessionStore>,
    /// Scoped conversational memory, whichever backend is configured.
    pub memory: Option<Arc<dyn agentos_memory::Memory>>,
    pub executions: Arc<ExecutionStore>,
    /// Token budgets over the usage ledger in `executions`.
    pub budgets: Arc<crate::budgets::Budgets>,
    /// The mode of the configuration, and what auto mode decided.
    pub auto_mode: Mode,
    pub auto_log: Arc<AutoLog>,
    pub supervisor: Arc<Supervisor>,
    /// Provider-neutral runtime control boundary used by gateways.
    pub runtime: Arc<dyn crate::runtime_control::ConversationRuntime>,
    pub broker: Arc<PermissionBroker>,
    /// Workflow API (v0.10): durable store + bus + engine handles.
    pub workflows: Arc<crate::workflows::WorkflowApi>,
    pub providers: Vec<ProviderMeta>,
    /// Live provider instances (config + registry) shared with the
    /// workflow API so runtime-added providers reach new workflows.
    pub providers_catalog: Arc<ProviderCatalog>,
    /// Durable provider + model registry (v0.12).
    pub provider_registry: Arc<crate::providers::ProviderRegistry>,
    /// MCP server runtime control: status / toggle / reconnect state for
    /// every configured server, consulted by upcoming agent builds.
    pub mcp: Arc<crate::mcp_status::McpManager>,
    /// The workflow SQLite pool when one exists (registry + audit
    /// persistence); `None` in memory-store deployments.
    pub workflow_pool: Option<sqlx::SqlitePool>,
    /// Skill discovery roots in precedence order (`(source, path)`).
    pub skill_roots: Vec<(String, PathBuf)>,
    /// Active companion identity (v0.12): parsed profile + content hash
    /// + avatar asset, ready for the read-only API and Agent Studio.
    pub identity: Arc<dyn agentos_identity::IdentityService>,
    /// Where the color of the dragon is configured.
    pub config_root: Option<PathBuf>,
    /// Message Gateway runtime (v0.13): set once during `start` when
    /// a provider adapter (Discord) is configured. `OnceLock` because
    /// other handles may already hold the state Arc by then.
    pub gateway: Arc<std::sync::OnceLock<Arc<crate::gateway::GatewayApp>>>,
    /// Pending `ask_user` questions (answer buttons resolve here).
    pub questions: Option<Arc<crate::questions::QuestionBoard>>,
    /// Every bot of the process (the main one and the extra personas),
    /// for health and owner alerts.
    pub gateway_bots: Arc<std::sync::OnceLock<Arc<crate::gateway::BotRouter>>>,
    /// Scheduled SQLite snapshots; `None` when backups are off.
    pub backup: Option<Arc<crate::backup::BackupMonitor>>,
    /// Reminder rows; the owner digest counts them. `None` = no reminders.
    pub reminders: Option<Arc<crate::reminders::ReminderStore>>,
    ready: Arc<AtomicBool>,
    /// Gauge for live WebSocket subscriptions.
    pub ws_connections: Arc<AtomicU64>,
    shutdown: CancellationToken,
}

impl ServerState {
    /// Origin of a model request an HTTP handler makes outside a run. With
    /// an API key configured, the middleware let only its holder, the
    /// owner, get this far.
    pub(crate) fn request_origin(&self) -> agentos_core::model::RequestOrigin {
        agentos_core::model::RequestOrigin {
            run: None,
            owner: self.settings.api_key.is_some(),
        }
    }

    /// Whether the process has begun its shutdown.
    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.is_cancelled()
    }

    /// Starts the full state machine: validates settings, opens the
    /// durable execution store, runs startup recovery + retention, then
    /// starts the execution supervisor.
    pub async fn start(config: ServerConfig) -> Result<Arc<Self>, String> {
        let mut settings = config.settings.clone();
        // The legacy bearer field feeds settings when only it is provided.
        if settings.api_key.is_none() {
            settings.api_key = config.api_key.clone();
        }
        settings.validate().map_err(|error| error.to_string())?;

        let shutdown = CancellationToken::new();
        let memory = config.memory.clone();
        let executions = match config.store.sqlite_pool_handle() {
            Some(pool) => Arc::new(ExecutionStore::with_pool(pool).await?),
            // Non-SQLite session stores (memory, future Postgres) get their
            // own execution pool; the shared-pool guarantee is SQLite-only.
            None => Arc::new(ExecutionStore::open(&config.db_path).await?),
        };

        // Runs that were cut off go on where that is switched on and safe
        // (ADR 0055); the others become explicit failures.
        let mut going_on = Vec::new();
        let mut uncertain = Vec::new();
        if settings.execution.resume_after_restart {
            let discord = settings.gateway.discord.as_ref();
            for run in executions.unfinished_runs().await? {
                let id = run.row.id.clone();
                let decision =
                    crate::run_record::goes_on(&run, crate::persist::now_ms(), |conversation| {
                        crate::gateway::serves_conversation(discord, conversation)
                    });
                match decision {
                    Ok(run) => going_on.push(run),
                    Err(why) => {
                        tracing::warn!(execution = %id, %why, "this run does not go on");
                        if crate::run_record::is_chat(&run.principal) {
                            let calls = crate::run_record::uncertain_calls(
                                &run,
                                &executions,
                                config.store.as_ref(),
                                |tool| {
                                    let tool = config.agent.registry_tool(tool);
                                    tool.is_some_and(|tool| tool.repeatable())
                                },
                            );
                            uncertain.push((id, calls.await?));
                        }
                    }
                }
            }
        }
        // Before the runs that end are closed, so that a crash in between
        // finds the same runs again.
        let chats: Vec<_> = going_on
            .iter()
            .filter_map(|on| Some((on.run.row.id.clone(), on.saved.delivery.clone()?)))
            .collect();
        let turns = executions.recover_gateway(&chats, &uncertain).await?;
        let ids: Vec<&str> = going_on.iter().map(|on| on.run.row.id.as_str()).collect();
        let recovered = executions.recover_interrupted(&ids).await?;
        if !recovered.is_empty() {
            tracing::warn!(
                count = recovered.len(),
                "recovered interrupted executions after restart"
            );
        }
        executions.prune_run_records().await?;

        let supervisor = Supervisor::start(
            settings.clone(),
            config.agent.clone(),
            config.store.clone(),
            executions.clone(),
            shutdown.clone(),
        )
        .await;
        let auto_log = Arc::new(match config.store.sqlite_pool_handle() {
            Some(pool) => AutoLog::with_pool(pool).await?,
            None => AutoLog::open(&config.db_path).await?,
        });
        let (auto_mode, reviewer) = config.auto_mode;
        if auto_mode != Mode::Ask {
            let auto = agentos::auto_mode::AutoMode {
                mode: auto_mode,
                reviewer,
                journal: auto_log.clone(),
                // Its grants cover every call of a command.
                exact_grants: false,
            };
            let _ = supervisor.auto.set((Arc::new(auto), auto_log.clone()));
        }

        // Workflows bind a durable store on the same pool when the
        // sessions store is SQLite (one writer serialization point),
        // otherwise their own memory surface. Both get the configured
        // provider instances so team model specs resolve.
        let workflow_pool = config.store.sqlite_pool_handle();
        let workflow_providers = config.workflow_providers.clone();
        let providers_catalog = Arc::new(ProviderCatalog::default());
        for (name, provider) in &workflow_providers {
            providers_catalog.upsert(name, provider.clone());
        }
        let provider_registry = crate::providers::ProviderRegistry::open(workflow_pool.clone())
            .await
            .map_err(|e| format!("provider registry: {e}"))?;
        for meta in &config.providers {
            provider_registry.seed_config_provider(
                &meta.name,
                &meta.kind,
                meta.base_url.clone(),
                meta.credential.clone(),
            );
        }
        // UI-added providers survive restarts: construct + load them.
        provider_registry
            .load_into_catalog(&providers_catalog)
            .await;
        // MCP runtime control: config inventory + toggle/reconnect state
        // consulted at each agent build (a disabled server installs no
        // tools; config edits land on the next build anyway).
        let mcp_manager = {
            let loaded =
                agentos::config::Config::load(config.agent.workspace()).unwrap_or_default();
            crate::mcp_status::McpManager::from_config(&loaded)
        };
        let workflows = Arc::new(crate::workflows::WorkflowApi {
            store: match &workflow_pool {
                Some(pool) => Arc::new(
                    agentos_team::SqliteWorkflowStore::from_pool(pool.clone())
                        .await
                        .map_err(|e| e.to_string())?,
                ),
                None => Arc::new(agentos_team::store::MemoryWorkflowStore::new()),
            },
            bus: agentos_team::WorkflowEventBus::new(),
            active: std::sync::Mutex::new(std::collections::HashMap::new()),
            finished: std::sync::Mutex::new(std::collections::HashMap::new()),
            providers: providers_catalog.clone(),
            mcp_control: Some(mcp_manager.control()),
            model_fallback: config.model_fallback.clone(),
            owner: settings.api_key.is_some(),
        });

        // Identity loads at startup and never fails the deployment: a
        // missing or refused package degrades to the neutral built-in
        // (spec §5). Startup logs pin the active id + content hash.
        let identity: Arc<dyn agentos_identity::IdentityService> = match &config.identity_package {
            Some(package_dir) => Arc::new(agentos_identity::FileIdentityService::load(package_dir)),
            None => Arc::new(agentos_identity::FileIdentityService::unconfigured()),
        };
        let identity_profile = identity.active_identity();
        tracing::info!(
            identity_id = %identity_profile.id,
            identity_version = %identity.active_version().content_hash,
            identity_status = identity.load_status().as_str(),
            "active identity loaded"
        );

        let backup = match config.backup.clone().filter(|backup| backup.enabled) {
            Some(backup) => {
                backup.validate()?;
                Some(Arc::new(crate::backup::BackupMonitor::new(
                    backup,
                    crate::persist::now_ms(),
                )))
            }
            None => None,
        };

        let state = Arc::new(Self {
            settings: settings.clone(),
            agent: config.agent.clone(),
            store: config.store.clone(),
            memory,
            budgets: Arc::new(crate::budgets::Budgets::new(
                settings.budgets.clone(),
                executions.clone(),
            )),
            executions,
            auto_mode,
            auto_log,
            supervisor: supervisor.clone(),
            runtime: supervisor.clone(),
            broker: supervisor.broker.clone(),
            workflows,
            providers: config.providers,
            providers_catalog,
            provider_registry: Arc::new(provider_registry),
            mcp: mcp_manager,
            workflow_pool,
            skill_roots: config.skill_roots,
            identity,
            config_root: config.config_root,
            gateway: Arc::new(std::sync::OnceLock::new()),
            questions: config.questions.clone(),
            gateway_bots: Arc::new(std::sync::OnceLock::new()),
            backup: backup.clone(),
            reminders: config.reminders.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            ws_connections: Arc::new(AtomicU64::new(0)),
            shutdown,
        });

        // Message Gateway (v0.13): the runtime binds right after the
        // state exists (it reads settings + stores, nothing else). With
        // an attention channel configured, the notifier pump starts on
        // the final state.
        let gateway_app = crate::gateway::GatewayApp::from_state(&state);
        if let Some(app) = gateway_app {
            let app: Arc<crate::gateway::GatewayApp> = Arc::new(app);
            let _ = state.gateway.set(app.clone());
            // Every bot, so what one bot queues or schedules is posted by
            // that bot, not by the main one.
            let bots = Arc::new(crate::gateway::BotRouter {
                main: app.clone(),
                extras: crate::gateway::GatewayApp::extra_bots(&state, &app.outbox)
                    .into_iter()
                    .map(Arc::new)
                    .collect(),
            });
            // Outbound queue worker (ADR 0038): rows left `pending` by a
            // previous process are sent on its first pass, and rows held
            // through a quiet window that ended while it was down go out
            // as a digest. One worker drains the shared queue and sends
            // each row through the bot named in its address.
            crate::outbox::spawn_worker(app.outbox.clone(), bots.clone(), state.shutdown.clone());
            if app.settings.notify_channel.is_some() {
                tokio::spawn(crate::gateway::run_notifier(app.clone(), state.clone()));
            }
            if let Some(questions) = &config.questions {
                // Each question card is posted by the bot whose turn asks.
                questions.attach(
                    Arc::new(crate::gateway::DiscordQuestionCards { bots: bots.clone() }),
                    state.settings.permissions.question_timeout,
                );
            }
            // Owner alerts: a bot that stopped or a failing model provider
            // is posted to the notify channel.
            if let Some(channel) = app.settings.notify_channel.clone() {
                tokio::spawn(crate::alerts::run_watchdog(
                    bots.clone(),
                    state.executions.clone(),
                    state.agent.clone(),
                    state.budgets.clone(),
                    state.backup.clone(),
                    channel.clone(),
                    state.shutdown.clone(),
                ));
                // The daily digest of the previous UTC day, in the same channel.
                if state.settings.digest.enabled {
                    tokio::spawn(crate::digest::run_scheduler(
                        crate::digest::DigestSources::from_state(&state),
                        state.settings.digest,
                        bots.clone(),
                        channel,
                        Arc::new(crate::quiet_hours::SystemClock),
                        state.shutdown.clone(),
                    ));
                }
            }
            let _ = state.gateway_bots.set(bots.clone());
            if let Some(reminders) = config.reminders.clone() {
                tokio::spawn(crate::reminders::run_dispatcher(
                    reminders,
                    state.shutdown.clone(),
                    Arc::new(crate::gateway::ReminderDelivery {
                        bots: bots.clone(),
                        state: state.clone(),
                    }),
                ));
            }
            if let Some(coding) = config.coding.clone() {
                let bots = bots.clone();
                tokio::spawn(crate::coding::run_watcher(
                    coding,
                    state.shutdown.clone(),
                    move |bot, conversation, payload| {
                        let api = bots.app(&bot).api.clone();
                        async move {
                            match api.create_message(&conversation, &payload).await {
                                Ok(_) => true,
                                Err(error) => {
                                    tracing::warn!(%error, "coding notice post failed");
                                    false
                                }
                            }
                        }
                    },
                ));
            }
        }

        // SQLite snapshots: a set per interval, off the request path.
        if let Some(backup) = state.backup.clone() {
            tokio::spawn(crate::backup::run_scheduler(backup, state.shutdown.clone()));
        }

        // Retention sweep: at startup and hourly.
        state.run_retention_sweep().await;
        let state_for_sweep = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                state_for_sweep.run_retention_sweep().await;
            }
        });

        // When everything a run uses is there, and before a bot hears
        // anything: a new message finds the turns of its conversation.
        let turns = crate::gateway::take_up_turns(
            &state.settings,
            state.store.as_ref(),
            &state.executions,
            turns,
            &mut going_on,
        )
        .await?;
        state.supervisor.go_on(going_on).await?;
        if let Some(bots) = state.gateway_bots.get() {
            crate::gateway::resume_turns(bots, &state, turns);
            for app in bots.all() {
                tracing::info!(
                    application_id = app.settings.application_id.as_deref().unwrap_or("-"),
                    "starting discord bot"
                );
                crate::gateway::spawn_discord_socket(
                    app.clone(),
                    state.clone(),
                    state.shutdown.clone(),
                );
            }
        }

        Ok(state)
    }

    /// Prunes replayable events older than the retention window.
    pub async fn run_retention_sweep(&self) {
        let older_than = crate::persist::now_ms()
            .saturating_sub(self.settings.events.retention_hours * 3600 * 1000);
        match self.executions.prune_events(older_than).await {
            Ok(count) if count > 0 => {
                tracing::debug!(count, "event retention sweep pruned rows");
            }
            Ok(_) => {}
            Err(message) => tracing::error!(%message, "event retention sweep failed"),
        }
        // Audit rows and resolved/unresolved permission requests age out on
        // the same window: the audit trail is a bounded diagnostic ring, not
        // an accounting system. Execution rows themselves are kept (one row
        // per execution, answers GET + idempotency replay after pruning).
        match self.executions.prune_audit_log(older_than).await {
            Ok(count) if count > 0 => {
                tracing::debug!(count, "audit retention sweep pruned rows");
            }
            Ok(_) => {}
            Err(message) => tracing::error!(%message, "audit retention sweep failed"),
        }
        match self.executions.prune_permission_requests(older_than).await {
            Ok(count) if count > 0 => {
                tracing::debug!(count, "permission retention sweep pruned rows");
            }
            Ok(_) => {}
            Err(message) => tracing::error!(%message, "permission retention sweep failed"),
        }
        // What auto mode decided is kept longer: the trial run needs it.
        if let Err(message) = self.auto_log.prune().await {
            tracing::error!(%message, "auto mode retention sweep failed");
        }
        // Delivered and digested gateway outbox rows age out on the same
        // window; dead rows stay until an operator retries or deletes
        // them, and held rows until quiet hours end.
        match self.executions.prune_outbox_delivered(older_than).await {
            Ok(count) if count > 0 => {
                tracing::debug!(count, "gateway outbox retention sweep pruned rows");
            }
            Ok(_) => {}
            Err(message) => tracing::error!(%message, "gateway outbox retention sweep failed"),
        }
        // The usage ledger keeps its own, longer window
        // (`budgets::RETENTION_DAYS`).
        match self.budgets.prune().await {
            Ok(count) if count > 0 => {
                tracing::debug!(count, "usage ledger retention sweep pruned rows");
            }
            Ok(_) => {}
            Err(message) => tracing::error!(%message, "usage ledger retention sweep failed"),
        }
    }

    /// Readiness = process alive, accepting work; an unavailable model
    /// provider does NOT flip readiness (brief §8.1).
    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst) && self.supervisor.accepting.load(Ordering::SeqCst)
    }

    /// Begins the graceful-shutdown sequence (brief §17).
    pub async fn shutdown(&self) {
        self.ready.store(false, Ordering::SeqCst);
        self.supervisor.shutdown().await;
        self.shutdown.cancel();
    }
}
