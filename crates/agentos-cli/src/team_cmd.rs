//! Autonomous-team CLI (v0.10): run/status/events/approve over the
//! durable workflow store. Non-interactive by design, matching the CLI
//! conventions: each invocation performs one action.

use std::path::PathBuf;
use std::sync::Arc;

use clap::Subcommand;

use agentos_team::SqliteWorkflowStore;
use agentos_team::events::WorkflowEvent;
use agentos_team::state::WorkflowPhase;
use agentos_team::store::{WorkflowRecord, WorkflowStore};

#[derive(Subcommand)]
pub enum CommandKind {
    /// Run a workflow: team config + plan files → engine on the workspace.
    Run {
        /// Team configuration (JSONC).
        #[arg(long)]
        team: PathBuf,
        /// Workflow plan (JSON). Deterministically validated before any
        /// agent runs.
        #[arg(long)]
        plan: PathBuf,
        /// Workspace (must be a git repository with a clean checkout).
        #[arg(long)]
        workspace: PathBuf,
        /// Model override applied to roles without their own model.
        #[arg(long)]
        model: Option<String>,
        /// Approval posture for high-impact actions (deliver, retries):
        /// `deny` (default-safe, unattended deny-all) or `approve`
        /// (operator pre-authorized; intentional opt-in).
        #[arg(long, default_value = "deny", value_parser = ["deny", "approve"])]
        approvals: String,
    },
    /// List workflows recorded in the durable store (or one's detail).
    Status {
        /// Durable workflow store (default `<workspace>/.agentos/workflows.sqlite3`).
        #[arg(long)]
        db: Option<PathBuf>,
        /// Workspace for the default store path.
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Detailed record of one workflow.
        #[arg(long)]
        workflow: Option<String>,
    },
    /// Print a workflow's durable event log in order (replay surface).
    Events {
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Workflow id (`agentos/workflows/{id}`); omit = most recent.
        #[arg(long)]
        workflow: Option<String>,
    },
    /// Decide a parked approval: the engine's polling handler picks the
    /// recorded decision up without a restart.
    Approve {
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Workflow id that parked the approval.
        #[arg(long)]
        workflow: String,
        /// Action fingerprint (from `team status --workflow <id>`).
        #[arg(long)]
        fingerprint: String,
        /// Approve (default) or reject the parked action.
        #[arg(long, default_value_t = true)]
        approved: bool,
    },
}

fn store_from(db: Option<PathBuf>, workspace: Option<PathBuf>) -> PathBuf {
    db.unwrap_or_else(|| match workspace {
        Some(workspace) => workspace.join(".agentos").join("workflows.sqlite3"),
        None => PathBuf::from(".agentos").join("workflows.sqlite3"),
    })
}

async fn workflow_of(
    store: &dyn WorkflowStore,
    workflow: Option<String>,
) -> anyhow::Result<WorkflowRecord> {
    match workflow {
        Some(id_text) => {
            let id = agentos_team::WorkflowId(id_text);
            store
                .get_workflow(&id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("unknown workflow {id}"))
        }
        None => store
            .list_workflows()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no workflows recorded in the store")),
    }
}

/// Executes one team-pipeline command.
pub async fn run(command: CommandKind) -> anyhow::Result<()> {
    match command {
        CommandKind::Run {
            team,
            plan,
            workspace,
            model,
            approvals,
        } => {
            let mut config_team = agentos_team::TeamConfig::load(&team)?;
            if let Some(model) = model {
                config_team.default_model = Some(model);
            }
            let plan_source = std::fs::read_to_string(&plan)?;
            let plan = agentos_team::WorkflowPlan::parse(&plan_source)?;

            let store: Arc<dyn WorkflowStore> = Arc::new(
                SqliteWorkflowStore::open(
                    store_from(None, Some(workspace.clone()))
                        .to_str()
                        .expect("utf8 path"),
                )
                .await
                .map_err(|e| anyhow::anyhow!("store: {e}"))?,
            );

            let mut engine_config = agentos_team::EngineConfig::new(workspace.clone());
            // Role agents resolve model specs (`<instance>/<model>`)
            // against the same configured provider instances the main
            // agent paths register; without them only first-party
            // providers exist.
            let resolved = crate::config_resolve::ResolvedConfig::resolve(
                Some(workspace.clone()),
                None,
                None,
                false,
                false,
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            engine_config.named_providers = crate::construct_provider_instances(&resolved)?;
            // Only its owner uses the command line.
            engine_config.owner = true;
            engine_config.approvals = match approvals.as_str() {
                "approve" => Arc::new(agentos_team::StaticApprovalStore::approve_all()),
                _ => Arc::new(agentos_team::DenyAllApprovals::default()),
            };
            // Monitor live events while the engine drives the workflow.
            let engine =
                agentos_team::Engine::start(config_team, plan, engine_config, store.clone())
                    .await
                    .map_err(|e| anyhow::anyhow!("engine: {e}"))?;
            let mut watcher = engine.bus().subscribe();
            let handler = tokio::spawn(async move {
                while let Ok((seq, event)) = watcher.recv().await {
                    println!("[event {seq}] {event}");
                }
            });
            let id = engine.id.clone();
            let report = engine
                .run()
                .await
                .map_err(|e| anyhow::anyhow!("workflow: {e}"));
            handler.abort();
            let report = report?;
            println!("\nworkflow {id} terminal: {}", report.phase.name());
            println!(
                "{}",
                serde_json::to_string_pretty(&report).expect("report json")
            );
            if report.phase != WorkflowPhase::Completed {
                std::process::exit(1);
            }
        }
        CommandKind::Status {
            db,
            workspace,
            workflow,
        } => {
            let store =
                SqliteWorkflowStore::open(store_from(db, workspace).to_str().expect("utf8 path"))
                    .await
                    .map_err(|e| anyhow::anyhow!("store: {e}"))?;
            let record = workflow_of(&store, workflow).await?;
            let tasks = store.get_tasks(&record.id).await?;
            let pending = store.pending_approvals(&record.id).await?;
            println!("{} {}", record.id, record.phase.name());
            println!("goal: {}", record.goal);
            for task in tasks {
                println!(
                    "  {} {} (attempts {}, rework {}){}",
                    task.def.id,
                    task.state.name(),
                    task.attempts,
                    task.rework_rounds,
                    if task.integrated { " [integrated]" } else { "" }
                );
            }
            for request in pending {
                println!(
                    "PENDING APPROVAL {} ({}): {}",
                    request.id,
                    request.action_kind,
                    serde_json::to_string(&request.action).unwrap_or_else(|_| "{}".into())
                );
            }
        }
        CommandKind::Events {
            db,
            workspace,
            workflow,
        } => {
            let store =
                SqliteWorkflowStore::open(store_from(db, workspace).to_str().expect("utf8 path"))
                    .await
                    .map_err(|e| anyhow::anyhow!("store: {e}"))?;
            let record = workflow_of(&store, workflow).await?;
            for (seq, event) in store.list_events(&record.id).await? {
                print_event(seq, &event);
            }
        }
        CommandKind::Approve {
            db,
            workspace,
            workflow,
            fingerprint,
            approved,
        } => {
            let store =
                SqliteWorkflowStore::open(store_from(db, workspace).to_str().expect("utf8 path"))
                    .await
                    .map_err(|e| anyhow::anyhow!("store: {e}"))?;
            let id = agentos_team::WorkflowId(workflow);
            let decision = agentos_team::ApprovalDecision {
                approved,
                authority: "operator-over-cli".into(),
                at_ms: agentos_team::now_ms(),
                reason: None,
                cancelled: false,
            };
            store
                .decide_approval(&id, &fingerprint, &decision)
                .await
                .map_err(|e| anyhow::anyhow!("decision: {e}"))?;
            println!("recorded {} for {fingerprint}", decision.authority);
        }
    }
    Ok(())
}

fn print_event(seq: u64, event: &WorkflowEvent) {
    println!("[event {seq}] {event}");
}
