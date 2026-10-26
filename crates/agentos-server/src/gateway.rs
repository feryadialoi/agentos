//! Message Gateway server integration (v0.13): the Discord interaction
//! endpoint, gateway assembly over the workflow store, audit writing
//! into the server audit log, and the attention-notification pump.
//!
//! Everything Discord lives in `agentos-gateway-discord`; this module
//! is glue: settings -> gateway core ports, interaction verification,
//! typed commands, and delivery. The gateway never owns workflow state.

use std::sync::Arc;

use agentos_gateway as gw;
use agentos_gateway_discord as discord;
use agentos_team::{WorkflowEvent, WorkflowId, events::GateVerdict};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::state::ServerState;

use agentos_gateway::adapter::MessageAdapter;
use agentos_gateway::audit::{GatewayAudit, GatewayAuditRecord};
use agentos_gateway::authorize::AuthorizationService;
use agentos_gateway::domain::{
    ConversationAddress, ExternalPrincipal, GatewayCommand, InboundCommand, MessageProvider,
    Severity,
};
use agentos_gateway::identity::{DiscordPresentation, IdentitySnapshot, IdentitySource};
use agentos_gateway::pipeline::GatewayOutcome;
use agentos_gateway::render;
use agentos_gateway::{
    ApprovalSummary, LinkKind, ProviderReadiness, StatusReport, TaskSummary, WorkflowActions,
    WorkflowDetail, WorkflowSummary,
};

/// Assembled gateway runtime held in `ServerState`.
pub struct GatewayApp {
    pub core: gw::GatewayCore,
    /// Interaction signature verifier; interactions are refused
    /// (`404`, logged) until a public key is configured.
    pub verifier: Option<discord::SignatureVerifier>,
    /// Outbound deliverer (attention notifications, later phases).
    pub delivery: Arc<dyn MessageAdapter>,
    /// Raw Discord REST surface (WS-transport callbacks + command
    /// registration); the delivery adapter shares this client.
    pub api: Arc<dyn discord::DiscordApi>,
    /// Expiring single-use confirmation tokens (approvals and, later,
    /// workflow starts). Provider-neutral: only the custom-id scheme is
    /// Discord-side.
    pub confirmations: Arc<gw::ConfirmationRegistry>,
    /// Active identity port (snapshot source, shared with the core).
    pub identity: Arc<ServerIdentitySource>,
    pub settings: crate::config::DiscordGatewaySettings,
}

impl GatewayApp {
    /// Builds the gateway runtime from settings + server state, or
    /// `None` when the Discord adapter is disabled. A broken public
    /// key only disables interaction handling (startup logs loudly).
    pub fn from_state(state: &Arc<ServerState>) -> Option<Self> {
        let config = state.settings.gateway.discord.clone()?;
        tracing::info!(
            bindings = config.user_bindings.len(),
            "binding gateway config"
        );
        let mut table = gw::authorize::BindingTable::new();
        for (installation_id, user_id, principal) in &config.user_bindings {
            // A row without an installation id binds the user across
            // the provider's installations for this deployment; a row
            // with one binds that installation only.
            let exact = format!(
                "Discord/{}:{}",
                if installation_id.is_empty() {
                    "-"
                } else {
                    installation_id
                },
                user_id
            );
            table.bind_user(exact.clone(), principal.clone());
            if !installation_id.is_empty() {
                table.bind_user(format!("Discord/-:{user_id}"), principal.clone());
            }
        }
        for guild in &config.guild_allowlist {
            table.allow_scope(guild.clone());
        }
        for channel in &config.channel_allowlist {
            table.allow_channel(channel.clone());
        }
        let authorizer: Arc<dyn AuthorizationService> = Arc::new(table);

        let actions: Arc<dyn WorkflowActions> = Arc::new(ServerWorkflowActions {
            state: state.clone(),
        });
        let audit: Arc<dyn GatewayAudit> = Arc::new(ServerAudit {
            state: state.clone(),
        });
        let identity: Arc<ServerIdentitySource> = Arc::new(ServerIdentitySource {
            identity: state.identity.clone(),
        });

        let core = match gw::GatewayCore::builder()
            .authorizer(authorizer)
            .identity(identity.clone() as Arc<dyn IdentitySource>)
            .actions(actions)
            .audit(audit)
            .build()
        {
            Ok(core) => core,
            Err(error) => {
                tracing::error!("gateway core build failed: {error}");
                return None;
            }
        };

        let verifier = config.public_key.as_deref().and_then(|key| {
            match discord::SignatureVerifier::from_public_key_hex(key) {
                Ok(verifier) => Some(verifier),
                Err(reason) => {
                    tracing::error!("gateway discord public key invalid: {reason}");
                    None
                }
            }
        });

        // Base-URL override: dev/test-only (a local Discord REST stand-in
        // under AGENTOS_DISCORD_API_URL); production uses discord.com.
        let api: Arc<dyn discord::DiscordApi> =
            discord::shared(match std::env::var("AGENTOS_DISCORD_API_URL") {
                Ok(base_url) => {
                    discord::HttpDiscordApi::new(config.bot_token.clone()).with_base_url(base_url)
                }
                Err(_) => discord::HttpDiscordApi::new(config.bot_token.clone()),
            });
        let delivery: Arc<dyn MessageAdapter> =
            Arc::new(discord::DiscordAdapter::new(api.clone(), identity.clone()));

        Some(Self {
            core,
            verifier,
            delivery,
            api,
            identity,
            confirmations: gw::confirmation::shared(),
            settings: config,
        })
    }

    fn conversation(&self, interaction: &discord::DiscordInteraction) -> ConversationAddress {
        ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: self
                .settings
                .application_id
                .clone()
                .unwrap_or_else(|| "-".into()),
            scope_id: interaction.guild_id.clone(),
            channel_id: interaction.channel_id.clone(),
            thread_id: interaction.thread_id.clone(),
        }
    }
}

// -------------------------------------------------------------- identity

/// Identity bridge. No identity fields are invented here; snapshot
/// data comes straight from the identity subsystem, and the neutral
/// fallback keeps commands usable without weakening anything.
#[derive(Clone)]
pub struct ServerIdentitySource {
    identity: Arc<dyn agentos_identity::IdentityService>,
}

impl ServerIdentitySource {
    /// Snapshot with an absolute avatar URL (operator base URL).
    pub fn snapshot_with(&self, base_url: &str) -> IdentitySnapshot {
        let mut snapshot = self.snapshot();
        snapshot.avatar_url = Some(format!("{base_url}/api/v1/identity/avatar"));
        snapshot
    }
}

impl IdentitySource for ServerIdentitySource {
    fn snapshot(&self) -> IdentitySnapshot {
        let profile = self.identity.active_identity();
        let discord = profile.channels.discord.as_ref();
        IdentitySnapshot {
            display_name: profile.display_name.clone(),
            role: profile.role.clone(),
            accent_color: Some(profile.appearance.accent_color.clone()),
            avatar_url: None, // absolute URLs only; see `snapshot_with`
            version: self.identity.active_version().content_hash.clone(),
            degraded: !matches!(
                self.identity.load_status(),
                agentos_identity::LoadStatus::Active
            ),
            discord: DiscordPresentation {
                display_name: discord.map(|d| d.display_name.clone()),
                username: discord.map(|d| d.username.clone()),
                status: discord.map(|d| d.status.clone()),
                use_embeds: discord.map(|d| d.use_embeds).unwrap_or(true),
                use_buttons: discord.map(|d| d.use_buttons).unwrap_or(true),
                use_threads: discord.map(|d| d.use_threads).unwrap_or(true),
                maximum_detail: discord.map(|d| format!("{:?}", d.maximum_detail)),
            },
        }
    }
}

// --------------------------------------------------------------- actions

/// Provider-neutral commands execute against the team workflow store.
struct ServerWorkflowActions {
    state: Arc<ServerState>,
}

fn upstream(error: impl std::fmt::Display) -> gw::GatewayError {
    gw::GatewayError::Upstream(error.to_string())
}

/// Builds an operator summary; never invents ids or truncates reasons.
fn summarize(
    record: &agentos_team::WorkflowRecord,
    tasks: &[agentos_team::TaskRecord],
) -> WorkflowSummary {
    use agentos_team::TaskState;
    let completed = tasks
        .iter()
        .filter(|task| task.state == TaskState::Completed)
        .count();
    let failed = tasks
        .iter()
        .filter(|task| task.state == TaskState::Failed)
        .count();
    let blocked = tasks
        .iter()
        .filter(|task| task.state == TaskState::Blocked)
        .map(|task| format!("{}: {}", task.def.id, task.detail))
        .next();
    WorkflowSummary {
        id: record.id.to_string(),
        goal: record.goal.clone(),
        phase: record.phase.name().to_owned(),
        tasks_completed: completed,
        tasks_total: tasks.len(),
        tasks_failed: failed,
        blocked_reason: blocked,
        started_ms: record.created_at_ms,
    }
}

async fn summarize_limited(
    state: &ServerState,
    limit: usize,
) -> Result<Vec<WorkflowSummary>, gw::GatewayError> {
    let store = state.workflows.store.clone();
    let records = store.list_workflows().await.map_err(upstream)?;
    let mut summaries = Vec::new();
    for record in records.iter().take(limit.max(1)) {
        let tasks = store.get_tasks(&record.id).await.map_err(upstream)?;
        summaries.push(summarize(record, &tasks));
    }
    Ok(summaries)
}

#[async_trait::async_trait]
impl WorkflowActions for ServerWorkflowActions {
    async fn status(&self) -> Result<StatusReport, gw::GatewayError> {
        let store = self.state.workflows.store.clone();
        let records = store.list_workflows().await.map_err(upstream)?;
        let mut active = 0;
        let mut failed = 0;
        let mut blocked = 0;
        let mut pending_approvals = 0;
        for record in &records {
            match record.phase {
                agentos_team::WorkflowPhase::Completed | agentos_team::WorkflowPhase::Cancelled => {
                }
                agentos_team::WorkflowPhase::Failed => failed += 1,
                _ => active += 1,
            }
            let tasks = store.get_tasks(&record.id).await.map_err(upstream)?;
            if tasks
                .iter()
                .any(|task| task.state == agentos_team::TaskState::Blocked)
            {
                blocked += 1;
            }
            pending_approvals += store
                .pending_approvals(&record.id)
                .await
                .map_err(upstream)?
                .len();
        }
        Ok(StatusReport {
            workflows_total: records.len(),
            active_count: active,
            failed_count: failed,
            blocked_count: blocked,
            pending_approvals,
            providers: Some(
                // Instance presence only — deeper readiness is the
                // provider registry's job (`/api/v1/providers`).
                self.state
                    .providers
                    .iter()
                    .map(|meta| ProviderReadiness {
                        name: meta.name.clone(),
                        ready: true,
                    })
                    .collect(),
            ),
        })
    }

    async fn list_workflows(&self, limit: usize) -> Result<Vec<WorkflowSummary>, gw::GatewayError> {
        summarize_limited(&self.state, limit).await
    }

    async fn get_workflow(&self, workflow_id: &str) -> Result<WorkflowDetail, gw::GatewayError> {
        let store = self.state.workflows.store.clone();
        let id = WorkflowId(workflow_id.to_owned());
        let record = store
            .get_workflow(&id)
            .await
            .map_err(upstream)?
            .ok_or_else(|| {
                gw::GatewayError::Invalid(format!("workflow {workflow_id} not found"))
            })?;
        let tasks = store.get_tasks(&id).await.map_err(upstream)?;
        Ok(WorkflowDetail {
            summary: summarize(&record, &tasks),
            tasks: tasks
                .iter()
                .map(|task| TaskSummary {
                    id: task.def.id.clone(),
                    title: task.def.title.clone(),
                    state: task.state.name().to_owned(),
                    assigned_to: task.assigned_to.clone(),
                    attempts: task.attempts,
                    detail: (!task.detail.is_empty()).then(|| task.detail.clone()),
                })
                .collect(),
        })
    }

    async fn list_approvals(
        &self,
        workflow_id: Option<&str>,
    ) -> Result<Vec<ApprovalSummary>, gw::GatewayError> {
        let store = self.state.workflows.store.clone();
        let records = match workflow_id {
            Some(workflow_id) => vec![
                store
                    .get_workflow(&WorkflowId(workflow_id.to_owned()))
                    .await
                    .map_err(upstream)?
                    .ok_or_else(|| {
                        gw::GatewayError::Invalid(format!("workflow {workflow_id} not found"))
                    })?,
            ],
            None => store.list_workflows().await.map_err(upstream)?,
        };
        let mut approvals = Vec::new();
        for record in &records {
            for pending in store
                .pending_approvals(&record.id)
                .await
                .map_err(upstream)?
            {
                approvals.push(ApprovalSummary {
                    workflow_id: record.id.to_string(),
                    fingerprint: pending.id.clone(),
                    action_kind: pending.action_kind.clone(),
                    action_display: serde_json::to_string_pretty(&pending.action)
                        .unwrap_or_default(),
                    requested_at_ms: pending.requested_at_ms,
                    decision: pending.decision.as_ref().map(|decision| decision.approved),
                });
            }
        }
        Ok(approvals)
    }

    async fn studio_link(&self, kind: LinkKind, target: &str) -> Option<String> {
        let config = self.state.settings.gateway.discord.as_ref()?;
        let base = config.studio_base_url.clone()?;
        Some(match kind {
            LinkKind::Workflow => format!("{base}/workflows?workflow={target}"),
            LinkKind::Approval => format!("{base}/approvals?workflow={target}"),
            LinkKind::Studio => base,
        })
    }
}

// ----------------------------------------------------------------- audit

/// Audit sink into the server audit log (category `gateway`).
#[derive(Clone)]
struct ServerAudit {
    state: Arc<ServerState>,
}

impl ServerAudit {
    async fn write(&self, actor: &str, action: &str, detail: Value) {
        // Best effort: audit loss is logged, never fatal to user flow.
        if let Err(error) = self
            .state
            .executions
            .audit("gateway", actor, None, None, action, Some(&detail))
            .await
        {
            tracing::warn!(%error, "gateway audit write failed");
        }
    }
}

#[async_trait::async_trait]
impl GatewayAudit for ServerAudit {
    async fn record(&self, record: &GatewayAuditRecord) {
        self.write(
            record.principal.as_deref().unwrap_or("unverified"),
            record.command.as_str(),
            json!({
                "channel": record.channel_id,
                "scope": record.scope_id,
                "external_user": record.external_user_id,
                "authorized": record.authorized,
                "result": record.result,
                "idempotency": record.idempotency_key,
                "correlation": record.correlation_id,
                "identity_version": record.identity_version,
            }),
        )
        .await;
    }
}

// ---------------------------------------------------------- interactions

/// `POST /api/v1/gateway/discord/interactions` — the one public gateway
/// endpoint. Interaction signature verification replaces the bearer
/// token; every other route stays authenticated as before.
pub async fn discord_interactions(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(app) = state.gateway.get().cloned() else {
        return (StatusCode::NOT_FOUND, "gateway not configured").into_response();
    };
    let Some(verifier) = app.verifier.as_ref() else {
        tracing::error!("discord interaction refused: no public key configured");
        return (StatusCode::NOT_FOUND, "gateway not configured").into_response();
    };

    let signature = headers
        .get(discord::SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok());
    let timestamp = headers
        .get(discord::TIMESTAMP_HEADER)
        .and_then(|value| value.to_str().ok());
    if let Err(error) = verifier.verify(&body, signature, timestamp, std::time::SystemTime::now()) {
        tracing::info!(%error, "discord interaction rejected");
        return (StatusCode::UNAUTHORIZED, "invalid signature").into_response();
    }

    let payload: Value = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(_) => return (StatusCode::BAD_REQUEST, "malformed payload").into_response(),
    };

    let interaction = match discord::DiscordInteraction::parse(&payload) {
        Ok(interaction) => interaction,
        Err(error) => {
            tracing::info!(%error, "discord interaction unparsable");
            return (StatusCode::BAD_REQUEST, error.to_string()).into_response();
        }
    };

    match &interaction.request {
        // Health handshake answers immediately; commands do the work.
        discord::ParsedRequest::Ping => axum::Json(json!({ "type": 1 })).into_response(),
        discord::ParsedRequest::SlashCommand { command, options } => {
            slash_command(&app, &interaction, command, options.clone(), !state.ready()).await
        }
        discord::ParsedRequest::ComponentClick { custom_id } => {
            // The HTTP response body IS the interaction reply here.
            let reply = component_click_reply(&app, &state, &interaction, custom_id).await;
            axum::Json(reply).into_response()
        },
        discord::ParsedRequest::Autocomplete { .. } => {
            // Autocomplete is conversational; the HTTP interactions
            // surface keeps it WS-side in this phase.
            axum::Json(json!({ "type": 8, "data": { "choices": [] } })).into_response()
        }
    }
}

/// Reads the interaction options into a typed read-only command.
fn parse_command(command: &str, options: &[(String, String)]) -> Result<GatewayCommand, String> {
    let find = |name: &str| {
        options
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    match command {
        "status" | "health" => Ok(GatewayCommand::Status),
        "workflows" | "missions" => Ok(GatewayCommand::ListWorkflows { limit: 10 }),
        "workflow" | "inspect" => {
            let workflow_id = find("workflow").ok_or("pass `workflow: <workflow id>`")?;
            Ok(GatewayCommand::GetWorkflow { workflow_id })
        }
        "approvals" => Ok(GatewayCommand::ListApprovals {
            workflow_id: find("workflow"),
        }),
        "help" => Err(help_text()),
        // A bare `/agentos` group (nothing typed yet) answers with help.
        "agentos" => Err(help_text()),        other => Err(format!(
            "unknown command `{other}` — state-changing commands land in later phases"
        )),
    }
}

/// Autocomplete (handoff §5): the focused option's candidates. Only
/// resources present in the workflow store are proposed; filtering to
/// resources by user is the binding-table's scope (shared deployments
/// expose the same workflow set to all bound principals in phase 1).
async fn autocomplete_choices(
    app: &GatewayApp,
    state: &Arc<ServerState>,
    command: &str,
    option: &str,
    value: &str,
    interaction: &discord::DiscordInteraction,
) -> Vec<Value> {
    let _ = (app, interaction); // user-scoped filtering widens with permission phases
    let needle = value.to_lowercase();
    let is_workflow_option = matches!(
        (command, option),
        ("workflow", "id") | ("workflow" | "approvals", "workflow")
    );
    if !is_workflow_option {
        return Vec::new();
    }
    let workflows = match state.workflows.store.list_workflows().await {
        Ok(workflows) => workflows,
        Err(_) => return Vec::new(), // empty choices beat an interaction error
    };
    let mut choices: Vec<(String, String)> = workflows
        .into_iter()
        .filter_map(|workflow| {
            let id = workflow.id.to_string();
            let title = workflow.goal.clone();
            if !needle.is_empty()
                && !title.to_lowercase().contains(&needle)
                && !id.to_lowercase().contains(&needle)
            {
                return None; // typed prefix matches neither id nor goal
            }
            Some((id.clone(), format!("{id} — {title}")))
        })
        .collect();
    // Discord shows at most 25 choices.
    choices.truncate(25);
    choices
        .into_iter()
        .map(|(id, label)| json!({ "name": label, "value": id }))
        .collect()
}

fn help_text() -> String {
    "AgentOS gateway commands (phase 1, read-only): /agentos status, /agentos \
     workflows, /agentos workflow <id>, /agentos approvals [workflow], /agentos \
     help. Starting, approving, retrying and cancelling land with the \
     intervention phase."
        .into()
}

/// Click dispatch. Single-use expiring token, owner = bound principal;
/// the decision lands through the audited WorkflowApi (same path as the
/// HTTP endpoint, so events + audit + idempotency rules hold).
async fn component_click_reply(
    app: &GatewayApp,
    state: &Arc<ServerState>,
    interaction: &discord::DiscordInteraction,
    custom_id: &str,
) -> Value {
    let Some((kind, token)) = parse_custom_id(custom_id) else {
        return sticky_response(
            "That button is not part of the gateway command set.",
        );
    };
    // Permission-grant buttons rejoin the approval flow code-wise below
    // (approval cards decide a workflow; these decide a tool gate).
    let permission_flow = matches!(kind.as_str(), "pmallow" | "pmsession" | "pmdeny");

    // Click-time authorization (the mint is not the grant): the
    // binding table resolves the principal; an unbound user is refused
    // before the token is even looked at.
    let authorized = match app
        .core
        .authorizer
        .resolve_principal(&gw::domain::ExternalPrincipal {
            provider: MessageProvider::Discord,
            installation_id: app
                .settings
                .application_id
                .clone()
                .unwrap_or_default(),
            external_user_id: interaction.user_id.clone(),
        })
        .await
    {
        Ok(gw::authorize::AuthorizationDecision::Allowed(_)) => true,
        _ => false,
    };
    if !authorized {
        return sticky_response("Not authorized for approval actions.");
    }
    let Some(entry) = app
        .confirmations
        .consume(&token, APPROVALS_OWNER, std::time::SystemTime::now())
    else {
        // Expired, reused, or minted for another owner: uniform.
        return sticky_response(
            "That action expired or was already used — ask for a fresh status with /agentos approvals.",
        );
    };
    let payload: Value = match serde_json::from_str(&entry.payload) {
        Ok(payload) => payload,
        Err(_) => return sticky_response("That action's context is unreadable."),
    };

    if permission_flow {
        // Tool-gate decision: registered PermissionBroker decides (the
        // broker itself is idempotent on decided permissions).
        let Some(execution) = payload.get("execution").and_then(Value::as_str) else {
            return sticky_response("That action's context is unreadable.");
        };
        let Some(permission) = payload.get("permission").and_then(Value::as_str) else {
            return sticky_response("That action's context is unreadable.");
        };
        let decision = if kind == "pmallow" {
            crate::broker::Decision::AllowOnce
        } else if kind == "pmsession" {
            crate::broker::Decision::AllowSession
        } else {
            crate::broker::Decision::Deny
        };
        let outcome = state
            .broker
            .decide(execution, permission, decision)
            .await;
        return match outcome {
            Ok(_) => permission_update(app, &kind),
            Err(_) => sticky_response(
                "That permission decision did not record — it may have \
                 timed out; ask again and I'll re-request.",
            ),
        };
    }

    let Some(workflow) = payload.get("workflow").and_then(Value::as_str) else {
        return sticky_response("That action's context is unreadable; use /agentos approvals.");
    };
    let Some(fingerprint) = payload.get("fingerprint").and_then(Value::as_str) else {
        return sticky_response("That action's context is unreadable; use /agentos approvals.");
    };
    let approved = kind == "apr";
    // The decision lands through the audited WorkflowApi (same path as
    // the HTTP approval endpoint, so events + audit rules hold).
    let workflow_id = agentos_team::WorkflowId(workflow.to_owned());
    match state
        .workflows
        .decide(&workflow_id, fingerprint, approved)
        .await
    {
        Ok(_) => decision_update(app, approved, workflow),
        Err(_) => sticky_response("The decision did not record cleanly; use /agentos approvals."),
    }
}

/// Custom-id scheme (Discord component ids): `gw:<apr|rej>:<token>`.
fn parse_custom_id(custom_id: &str) -> Option<(String, String)> {
    let rest = custom_id.strip_prefix("gw:")?;
    let (kind, token) = rest.split_once(':')?;
    (!token.is_empty()).then(|| (kind.to_owned(), token.to_owned()))
}

/// Owner key minted on approval tokens: any clicker may consume AFTER
/// the binding table authorizes their principal (§17: two users must
/// never double-execute — the first authorized click wins).
const APPROVALS_OWNER: &str = "gw:approvals";

/// The chat turn hit the tool-permission gate: tell the clicker in
/// Discord and attach Allow-once/Deny buttons (same expiring
/// single-use token machinery as approval cards).
async fn send_permission_notice(
    app: &GatewayApp,
    state: &Arc<ServerState>,
    surface: &str,
    execution_id: &str,
) {
    let pending = state.broker.pending_permission_ids(execution_id).await;
    if pending.is_empty() {
        send_chat_reply(
            app,
            surface,
            "I need a tool approval to continue — decide in Agent \
             Studio's Approvals inbox and I'll finish the turn here."
                .to_owned(),
        )
        .await;
        return;
    }
    let mut actions = Vec::new();
    for (index, permission_id) in pending.iter().take(4).enumerate() {
        let allow_payload = json!({
            "execution": execution_id,
            "permission": permission_id,
            "decision": "allow_once",
        })
        .to_string();
        let allow_session_payload = json!({
            "execution": execution_id,
            "permission": permission_id,
            "decision": "allow_session",
        })
        .to_string();
        let deny_payload = json!({
            "execution": execution_id,
            "permission": permission_id,
            "decision": "deny",
        })
        .to_string();
        let allow = app.confirmations.mint(allow_payload, APPROVALS_OWNER).token;
        let allow_session = app
            .confirmations
            .mint(allow_session_payload, APPROVALS_OWNER)
            .token;
        let deny = app.confirmations.mint(deny_payload, APPROVALS_OWNER).token;
        let ordinal =
            if pending.len() > 1 { format!(" (1 of {})", pending.len()) } else { String::new() };
        actions.push(gw::domain::MessageAction {
            label: format!("Allow once{ordinal}"),
            action: format!("gw:pmallow:{allow}"),
            style: gw::domain::ActionStyle::Primary,
        });
        actions.push(gw::domain::MessageAction {
            label: "Always allow".into(),
            action: format!("gw:pmsession:{allow_session}"),
            style: gw::domain::ActionStyle::Secondary,
        });
        if index == 0 {
            actions.push(gw::domain::MessageAction {
                label: "Deny".into(),
                action: format!("gw:pmdeny:{deny}"),
                style: gw::domain::ActionStyle::Danger,
            });
        }
    }
    let message = gw::domain::OutboundMessage {
        conversation: gw::domain::ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: app.settings.application_id.clone().unwrap_or_default(),
            scope_id: None,
            channel_id: surface.to_owned(),
            thread_id: None,
        },
        kind: gw::domain::MessageKind::Notice,
        severity: Severity::Attention,
        title: Some("Tool permission needed".into()),
        body: "Allowing runs the pending tool (once, or for the rest of \
               this session). You can also decide in Agent Studio's \
               Approvals inbox."
            .into(),
        fields: Vec::new(),
        actions,
        link: None,
        replaces: None,
        reply_to: None,
    };
    match app.delivery.send(message).await {
        Ok(_receipt) => {}
        Err(error) => tracing::warn!(%error, "permission notice delivery failed"),
    }
}

/// Ephemeral (only-clicker-visible) type-4 response.
fn sticky_response(text: &str) -> Value {
    json!({ "type": 4, "data": { "content": text, "flags": 64 } })
}

/// Updates the approval message in place (type 7): verdict headline,
/// buttons removed. The state change itself is durably recorded by the
/// WorkflowApi decision path; the edit is delivery UX.
fn decision_update(app: &GatewayApp, approved: bool, workflow_id: &str) -> Value {
    let renderer = discord::DiscordRenderer::from_snapshot(app.identity.snapshot());
    let (title, body) = if approved {
        (format!("Approved — {workflow_id}"), "The decision is recorded in AgentOS audit history.")
    } else {
        (format!("Rejected — {workflow_id}"), "The decision is recorded in AgentOS audit history.")
    };
    decision_card(app, &renderer, &title, body)
}

/// Tool-gate resolution card (Allow once / Always allow / Deny).
fn permission_update(app: &GatewayApp, kind: &str) -> Value {
    let renderer = discord::DiscordRenderer::from_snapshot(app.identity.snapshot());
    let (title, body) = if kind == "pmsession" {
        (
            "Always allowed in this session".to_owned(),
            "This tool no longer asks for the rest of the session; the \
             turn continues and I'll report when the answer is ready."
                .to_owned(),
        )
    } else if kind == "pmallow" {
        (
            "Granted — continuing".to_owned(),
            "The tool runs once in this turn; I'll report when the answer is ready."
                .to_owned(),
        )
    } else {
        (
            "Denied".to_owned(),
            "I'll wrap up the turn without that tool.".to_owned(),
        )
    };
    decision_card(app, &renderer, &title, &body)
}

/// Shared type-7 update: headline + cleared buttons.
fn decision_card(
    app: &GatewayApp,
    renderer: &discord::DiscordRenderer,
    title: &str,
    body: &str,
) -> Value {
    let message = gw::domain::OutboundMessage {
        conversation: gw::domain::ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: app.settings.application_id.clone().unwrap_or_default(),
            scope_id: None,
            channel_id: String::new(),
            thread_id: None,
        },
        kind: gw::domain::MessageKind::Notice,
        severity: Severity::Information,
        title: Some(title.to_owned()),
        body: body.to_owned(),
        fields: Vec::new(),
        actions: Vec::new(),
        link: None,
        replaces: None,
        reply_to: None,
    };
    let mut payload = renderer.interaction_reply(&message);
    payload["type"] = json!(7); // UPDATE_MESSAGE: edit the notice in place
    payload["data"]["components"] = json!([]); // buttons gone once decided
    payload
}

async fn slash_command(
    app: &GatewayApp,
    interaction: &discord::DiscordInteraction,
    command: &str,
    options: Vec<(String, String)>,
    degraded: bool,
) -> Response {
    let payload = slash_reply(app, interaction, command, options, degraded).await;
    axum::Json(payload).into_response()
}

/// Builds the interaction-response envelope (`{"type":4,"data":…}`).
/// Shared with the gateway-WebSocket transport: the WS feed answers
/// the same commands through the REST callback instead of the HTTP
/// response body (same payload shape, different route).
pub(crate) async fn slash_reply(
    app: &GatewayApp,
    interaction: &discord::DiscordInteraction,
    command: &str,
    options: Vec<(String, String)>,
    degraded: bool,
) -> Value {
    let renderer = discord::DiscordRenderer::from_snapshot(app.identity.snapshot());

    let message = match parse_command(command, &options) {
        Err(text) => {
            return json!({
                "type": 4,
                "data": { "content": text },
            });
        }
        Ok(command) => {
            let inbound = inbound_command(app, interaction, command);
            match app.core.handle(inbound, degraded).await {
                Ok(GatewayOutcome::Reply(message)) => *message,
                Ok(GatewayOutcome::Duplicate) => {
                    gw::pipeline::duplicate_notice(&app.conversation(interaction))
                }
                Ok(GatewayOutcome::Rejected(reason)) => render::render_error(
                    &app.conversation(interaction),
                    &app.identity.snapshot(),
                    "Not authorized",
                    &reason,
                ),
                Err(error) => render::render_error(
                    &app.conversation(interaction),
                    &app.identity.snapshot(),
                    "Command failed",
                    &error.to_string(),
                ),
            }
        }
    };
    renderer.interaction_reply(&message)
}

fn inbound_command(
    app: &GatewayApp,
    interaction: &discord::DiscordInteraction,
    command: GatewayCommand,
) -> InboundCommand {
    InboundCommand {
        principal: ExternalPrincipal {
            provider: MessageProvider::Discord,
            installation_id: app
                .settings
                .application_id
                .clone()
                .unwrap_or_else(|| "-".into()),
            external_user_id: interaction.user_id.clone(),
        },
        conversation: app.conversation(interaction),
        command,
        // Discord's interaction id is idempotent per delivery retry.
        idempotency_key: format!("discord:{}", interaction.interaction_id),
        correlation_id: interaction.interaction_id.clone(),
    }
}

// ------------------------------------------------------- websocket feed

/// Message-gateway WebSocket transport (v0.13 phase 2): the bot
/// connects outbound to Discords gateway socket, so no public
/// interactions URL is required. Plain-text messages starting with `/`
/// and application-command interactions reuse the same command parser,
/// authorization, dedup, and delivery as the HTTP endpoint.
pub fn spawn_discord_socket(
    app: Arc<GatewayApp>,
    state: Arc<ServerState>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let Some(token) = app.settings.bot_token.clone() else {
        tracing::info!("discord gateway transport disabled: no bot token");
        return;
    };
    if app.settings.transport.as_deref() != Some("ws") {
        return; // default remains the public interactions endpoint
    }
    let gateway_url = std::env::var("AGENTOS_DISCORD_GATEWAY_URL").ok();
    let config = discord::GatewaySocketConfig {
        bot_token: token,
        gateway_url,
    };

    spawn_slash_registration(app.clone());

    let app_for_handler = app.clone();
    let state_for_handler = state.clone();
    let handler: discord::GatewayEventHandler = Arc::new(move |event| {
        // Infallible sync handler: park async work on the runtime.
        let app = app_for_handler.clone();
        let state = state_for_handler.clone();
        tokio::spawn(async move {
            handle_socket_event(app, state, event).await;
        });
    });
    tokio::spawn(discord::run_gateway_socket(config, handler, shutdown));
}

/// Guild registration diff-sync: whether the currently registered
/// commands diverge from the registry's canonical shape. Extra Discord
/// platform fields (ids, permissions, contexts) never participate.
fn needs_registration(registered: &[serde_json::Value], desired: &serde_json::Value) -> bool {
    let canonical_command = |command: &serde_json::Value| {
        let subcommands = command
            .get("options")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter(|option| option.get("type").and_then(Value::as_u64) == Some(1))
            .map(|sub| {
                json!({
                    "name": sub.get("name").and_then(Value::as_str).unwrap_or_default(),
                    "description": sub.get("description").and_then(Value::as_str).unwrap_or_default(),
                    "options": sub.get("options").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
                        .iter()
                        .map(|option| {
                            json!({
                                "name": option.get("name").and_then(Value::as_str).unwrap_or_default(),
                                "autocomplete": option.get("autocomplete").and_then(Value::as_bool).unwrap_or(false),
                            })
                        })
                        .collect::<Vec<_>>(),
                })
            });
        Some(json!({
            "name": command.get("name").and_then(Value::as_str)?,
            "description": command.get("description").and_then(Value::as_str)?,
            "subcommands": subcommands.collect::<Vec<_>>(),
        }))
    };
    let mut registered_canonical: Vec<Value> =
        registered.iter().filter_map(canonical_command).collect();
    // Exact name match, order-insensitive (Discord preserves our order;
    // sorting only removes false diffs from reordering noise).
    let desired_name = desired["name"].as_str().unwrap_or_default();
    registered_canonical.retain(|command| command["name"] == desired_name);
    match registered_canonical.first() {
        Some(found) => found != desired,
        None => true, // the agentos group is absent: register it
    }
}

/// Registers the read-only command set for each allowlisted guild,
/// best-effort (Discord may deliver commands for old registrations;
/// failures never block the socket). Diff-sync: current registrations
/// are fetched first and the desired set is only PUT when changed, so
/// repeated boot storms don't churn Discord's caches.
fn spawn_slash_registration(app: Arc<GatewayApp>) {
    let Some(application_id) = app.settings.application_id.clone() else {
        return;
    };
    let commands = [gw::commands_spec::agentos_group().to_discord_json()];
    // Global registration first: the Discord client's mention-command
    // search indexes global commands (guild-scoped references lag or
    // fail to surface "/"-queries in mention completion).
    {
        let app = app.clone();
        let application_id = application_id.clone();
        let commands = commands.clone();
        tokio::spawn(async move {
            // Registration retries through Discord/network blips: the
            // boot-time attempt alone left commands unregistered when
            // the traffic died mid-outage. Idempotent full-set PUTs.
            for attempt in 0..10u32 {
                match app
                    .api
                    .register_global_commands(&application_id, &commands)
                    .await
                {
                    Ok(_) => {
                        tracing::debug!("discord global commands registered");
                        return;
                    }
                    Err(error) => {
                        if attempt == 9 {
                            tracing::warn!(%error, "discord global command registration failed");
                            return;
                        }
                        tracing::debug!(attempt, %error, "global registration retrying");
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    }
                }
            }
        });
    }
    for guild in app.settings.guild_allowlist.clone() {
        let app = app.clone();
        let application_id = application_id.clone();
        let commands = commands.clone();
        let desired = gw::commands_spec::agentos_group().canonical();
        tokio::spawn(async move {
            // Diff-synced registration with bounded retries: the diff
            // gates the PUT; failure retries until Discord accepts.
            for attempt in 0..10u32 {
                let current = match app
                    .api
                    .list_guild_commands(&application_id, &guild)
                    .await
                {
                    Ok(current) => current,
                    Err(error) if attempt < 9 => {
                        tracing::debug!(attempt, %error, "guild registration listing retrying");
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        continue;
                    }
                    Err(_) => break,
                };
                if !needs_registration(&current, &desired) {
                    tracing::debug!(%guild, "discord guild commands already current");
                    return;
                }
                match app
                    .api
                    .register_guild_commands(&guild, &application_id, &commands)
                    .await
                {
                    Ok(_) => {
                        tracing::debug!(%guild, "discord guild commands registered");
                        return;
                    }
                    Err(error) => {
                        if attempt == 9 {
                            tracing::warn!(
                                %error, %guild, "discord guild command registration failed"
                            );
                        } else {
                            tracing::debug!(attempt, %error, "guild registration retrying");
                            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        }
                    }
                }
            }
        });
    }
}
/// WS-side event -> command mapping. Same pipeline, same authorization
/// and dedup; only the transport differs from the HTTP endpoint.
async fn handle_socket_event(
    app: Arc<GatewayApp>,
    state: Arc<ServerState>,
    event: discord::GatewayEvent,
) {
    match event.kind.as_str() {
        "INTERACTION_CREATE" => handle_socket_interaction(app, state, event.payload).await,
        "MESSAGE_CREATE" => handle_socket_message(app, state, event.payload).await,
        _ => {}
    }
}

async fn handle_socket_interaction(app: Arc<GatewayApp>, state: Arc<ServerState>, payload: Value) {
    let interaction = match discord::DiscordInteraction::parse(&payload) {
        Ok(interaction) => interaction,
        Err(error) => {
            tracing::debug!("discord socket interaction unparsable: {error}");
            return;
        }
    };
    match &interaction.request {
        // Autocomplete answers as callback type 8: the focused option's
        // candidates only, from store resources the caller may already
        // reach (allowlists governed entry).
        discord::ParsedRequest::Autocomplete { command, option, value } => {
            let choices = autocomplete_choices(
                &app,
                &state,
                command,
                option,
                value,
                &interaction,
            )
            .await;
            let reply = json!({ "type": 8, "data": { "choices": choices } });
            if let Err(error) = app
                .api
                .interaction_callback(&interaction.interaction_id, &interaction.token, &reply)
                .await
            {
                tracing::warn!(%error, "discord autocomplete reply failed");
            }
        }
        discord::ParsedRequest::SlashCommand { .. } => {
            let (command, options) = match &interaction.request {
                discord::ParsedRequest::SlashCommand { command, options } => {
                    (command.clone(), options.clone())
                }
                _ => unreachable!("matched above"),
            };
            let degraded = !state.ready();
            let reply = slash_reply(&app, &interaction, &command, options, degraded).await;
            if let Err(error) = app
                .api
                .interaction_callback(&interaction.interaction_id, &interaction.token, &reply)
                .await
            {
                tracing::warn!(%error, "discord socket interaction reply failed");
            }
        }
        discord::ParsedRequest::ComponentClick { custom_id } => {
            // The WS transport answers through the REST callback (the
            // socket stream itself is not a reply surface).
            let reply = component_click_reply(&app, &state, &interaction, custom_id).await;
            if let Err(error) = app
                .api
                .interaction_callback(&interaction.interaction_id, &interaction.token, &reply)
                .await
            {
                tracing::warn!(%error, "discord socket component reply failed");
            }
        }
        _ => { /* pings are HTTP-only; components land in a later phase */ }
    }
}

async fn handle_socket_message(app: Arc<GatewayApp>, state: Arc<ServerState>, payload: Value) {
    // Never react to the bot itself.
    if payload
        .pointer("/author/bot")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return;
    }
    let bot_id = app.settings.application_id.clone().unwrap_or_default();
    if let Some(id) = payload.pointer("/author/id").and_then(Value::as_str) {
        if Some(id) == Some(bot_id.as_str()) {
            return;
        }
    }
    let Some(content) = payload
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    // Addressing rules (spec §3). Detection happens on the RAW content
    // and payload before any stripping; everything unprompted else is
    // bystander traffic.
    let mentioned =
        content.contains(&format!("<@{bot_id}>")) || content.contains(&format!("<@!{bot_id}>"));
    // The `mentions` array also covers replies to Orbi and inline pings
    // delivered without matching raw `<@id>` text.
    let bots_mentioned = mentioned
        || payload
            .pointer("/mentions")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter().any(|u| {
                    u.get("id").and_then(Value::as_str) == Some(bot_id.as_str())
                })
            })
            .unwrap_or(false);
    let is_dm = payload.get("guild_id").is_none();
    // A leading user mention precedes the command when the message was
    // typed with the bot pinged; Discord delivers it as raw `<@id>`
    // text. Skip it, then require the command slash.
    let mut code = content.trim_start();
    if code.starts_with('<') {
        if let Some(end) = code.find('>') {
            code = &code[end + 1..];
        }
    }
    let command_tail = code.trim_start().strip_prefix('/').map(str::trim_start);
    let Some(command_tail) = command_tail else {
        // Not a command: chat when addressed, or in a surface where
        // free conversation is permitted (DMs, configured Orbi
        // channels, and thread continuations). Normal channels keep
        // requiring a mention; bystander chatter is never answered.
        let raw_channel = payload
            .get("channel_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let is_thread = resolve_surface(&app, &raw_channel).await.1.is_some();
        let chat_channel = app
            .settings
            .chat_channels
            .iter()
            .any(|id| *id == raw_channel);
        if !bots_mentioned && !is_dm && !chat_channel && !is_thread {
            return;
        }
        let text = code.trim_start();
        if text.is_empty() {
            return;
        }
        run_discord_chat(app, state, payload, text.to_owned()).await;
        return;
    };
    let mut words = command_tail
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let Some(command_name) = (!words.is_empty()).then(|| words.remove(0)) else {
        return;
    };
    let message_id = payload
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let author_id = payload
        .pointer("/author/id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    // Threads must reach the allowlist through their parent channel.
    let raw_channel = payload
        .get("channel_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    // Message commands stay positional-less: exactly the no-arg set.
    let (command, _options): (Result<GatewayCommand, String>, Vec<(String, String)>) =
        match command_name.as_str() {
            "status" | "health" => (Ok(GatewayCommand::Status), Vec::new()),
            "tasks" | "workflows" | "missions" => {
                (Ok(GatewayCommand::ListWorkflows { limit: 10 }), Vec::new())
            }
            // Conversation reset (spec §4): the surface's chat session
            // starts fresh; operational data is untouched. Deliberately
            // a parse-Err reply (the registry question isn't asked).
            "reset" | "new" => {
                let outcome = reset_chat_session(app.clone(), state.clone(), payload.clone()).await;
                (Err(outcome), Vec::new())
            }
            "help" => (Err(help_text()), Vec::new()),
            _ => (
                Err(format!(
                    "unknown command `{command_name}` — /status, /tasks and /help are the message commands"
                )),
                Vec::new(),
            ),
        };
    let (parent_channel, thread_id) = resolve_surface(&app, &raw_channel).await;
    let conversation = ConversationAddress {
        provider: MessageProvider::Discord,
        installation_id: app
            .settings
            .application_id
            .clone()
            .unwrap_or_else(|| "-".into()),
        scope_id: payload
            .get("guild_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        channel_id: parent_channel,
        thread_id,
    };

    // Chat "typing…" bubble while the command is handled.
    let typing_surface = conversation
        .thread_id
        .clone()
        .unwrap_or_else(|| conversation.channel_id.clone());
    if let Err(error) = app.api.trigger_typing(&typing_surface).await {
        tracing::debug!(%error, "typing indicator unavailable");
    }

    if let Err(text) = &command {
        // Local parse failures (/help, unknown command) answer inline
        // without touching the pipeline: no authorization question is
        // being asked, the command is not actionable.
        let rendered =
            render::render_error(&conversation, &app.identity.snapshot(), text, &help_text());
        if let Err(error) = app.delivery.send(rendered).await {
            tracing::warn!(%error, "discord socket command reply failed");
        }
        return;
    }
    let Ok(command) = command else {
        return; // handled above
    };
    let inbound = InboundCommand {
        principal: ExternalPrincipal {
            provider: MessageProvider::Discord,
            installation_id: conversation.installation_id.clone(),
            external_user_id: author_id,
        },
        conversation: conversation.clone(),
        command,
        idempotency_key: format!("discord:msg:{message_id}"),
        correlation_id: message_id.clone(),
    };

    let rendered = match app.core.handle(inbound, !state.ready()).await {
        Ok(GatewayOutcome::Reply(message)) => *message,
        Ok(GatewayOutcome::Duplicate) => {
            tracing::debug!("discord socket message dedup");
            gw::pipeline::duplicate_notice(&conversation)
        }
        Ok(GatewayOutcome::Rejected(reason)) => render::render_error(
            &conversation,
            &app.identity.snapshot(),
            "Not authorized",
            &reason,
        ),
        Err(error) => render::render_error(
            &conversation,
            &app.identity.snapshot(),
            "Command failed",
            &error.to_string(),
        ),
    };
    // Chat-style reply: every message-command answer quotes the
    // operator's command message.
    let mut rendered = rendered;
    rendered.reply_to = Some(gw::domain::InteractionIdRef(message_id.clone()));
    if let Err(error) = app.delivery.send(rendered).await {
        tracing::warn!(%error, "discord socket command reply failed");
    }
}

/// Thread-surface cache: raw Discord channel → (parent-or-self, thread).
type SurfaceCache = std::sync::Mutex<std::collections::HashMap<String, (String, Option<String>)>>;

/// Resolves a raw Discord channel id into its conversation surface:
/// threads (channel types 11/12) re-home under the parent channel so
/// allowlists govern per channel, while the thread stays the reply
/// destination. Results are cached (channel membership is stable for
/// the life of the process).
async fn resolve_surface(app: &GatewayApp, raw_channel: &str) -> (String, Option<String>) {
    fn cache() -> &'static SurfaceCache {
        static CACHE: std::sync::OnceLock<SurfaceCache> = std::sync::OnceLock::new();
        CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
    }
    if let Some(hit) = cache().lock().expect("surface cache").get(raw_channel) {
        return hit.clone();
    }
    let resolved = match app.api.channel_info(raw_channel).await {
        Ok(info) => {
            let is_thread = matches!(info.get("type").and_then(Value::as_u64), Some(11 | 12));
            if is_thread {
                (
                    info.get("parent_id")
                        .and_then(Value::as_str)
                        .unwrap_or(raw_channel)
                        .to_owned(),
                    Some(raw_channel.to_owned()),
                )
            } else {
                (raw_channel.to_owned(), None)
            }
        }
        Err(_) => (raw_channel.to_owned(), None),
    };
    cache()
        .lock()
        .expect("surface cache")
        .insert(raw_channel.to_owned(), resolved.clone());
    resolved
}

// ------------------------------------------------------- chat runtime

/// Deterministic durable session key for this message's conversation
/// scope (§4): thread → per thread; DM → per user; shared channel →
/// per user and channel. Shared by the chat runtime and `/reset`.
async fn chat_session_key(app: &GatewayApp, payload: &Value) -> String {
    let raw_channel = payload
        .get("channel_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (parent, thread) = resolve_surface(app, raw_channel).await;
    let author_id = payload
        .pointer("/author/id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(thread) = thread {
        format!("discord:thread:{thread}")
    } else if payload.get("guild_id").is_none() {
        format!("discord:dm:{author_id}")
    } else {
        format!("discord:channel:{parent}:{author_id}")
    }
}

/// `/agentos reset`: retire the surface's cached session binding and
/// start a fresh durable session under the same deterministic key.
/// Operational data (workflows, approvals, audit) is untouched.
async fn reset_chat_session(
    app: Arc<GatewayApp>,
    state: Arc<ServerState>,
    payload: Value,
) -> String {
    let key = chat_session_key(&app, &payload).await;
    let session = match state.store.create_session(&key).await {
        Ok(session) => session,
        Err(error) => return format!("internal error: {error}"),
    };
    let previous = chat_sessions()
        .lock()
        .expect("chat sessions")
        .insert(key.clone(), session);
    match previous {
        Some(_) => "started a fresh conversation for this channel — older \
                    context no longer applies (workflows and approvals are \
                    unaffected)"
            .to_owned(),
        None => format!("no prior conversation to reset — this channel \
                         already starts fresh ({key})"),
    }
}

/// Attachment handling (§13 metadata + §13 media): images board the
/// agent turn as real content blocks — downloaded from Discord's CDN
/// only (host allowlist against SSRF), size-capped, and magic-byte
/// sniffed (stated media types are untrusted). Everything that cannot
/// ride the turn (other media, oversized, refused hosts) stays as an
/// honest metadata note so the agent answers truthfully.
const ATTACHMENT_LIMIT: u64 = 10 * 1024 * 1024;
const CDN_HOSTS: [&str; 2] = ["cdn.discordapp.com", "media.discordapp.net"];

/// `(metadata note, image blocks)` for a message's attachments.
async fn turn_images(app: &GatewayApp, payload: &Value) -> (String, Vec<agentos_core::message::ContentBlock>) {
    let mut note: Vec<String> = Vec::new();
    let mut images = Vec::new();
    let Some(list) = payload.get("attachments").and_then(Value::as_array) else {
        return (String::new(), images);
    };
    for attachment in list {
        let name = attachment
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or("unnamed");
        let stated = attachment
            .get("content_type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let size = attachment
            .get("size")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let url = match attachment.get("url").and_then(Value::as_str) {
            Some(url) => url,
            None => {
                note.push(format!("- {name}: no delivery URL"));
                continue;
            }
        };
        let allowed = CDN_HOSTS.iter().any(|host| url_host(url) == Some(*host));
        if !allowed {
            note.push(format!(
                "- {name} ({stated}): refused — the gateway only fetches \
                 Discord's own CDN hosts"
            ));
            continue;
        }
        if stated.starts_with("image/") && size <= ATTACHMENT_LIMIT {
            match app.api.fetch_cdn(url).await {
                Ok(bytes) => {
                    if bytes.len() as u64 > ATTACHMENT_LIMIT {
                        note.push(format!(
                            "- {name}: oversized download ({} bytes, limit \
                             is {ATTACHMENT_LIMIT})",
                            bytes.len()
                        ));
                    } else if let Some(media_type) = sniff_media_type(&bytes) {
                        images.push(agentos_core::message::ContentBlock::Image {
                            media_type: media_type.to_owned(),
                            data: bytes,
                        });
                    } else {
                        note.push(format!(
                            "- {name}: unreadable image bytes (magic-number \
                             mismatch for {stated})"
                        ));
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "attachment fetch failed");
                    note.push(format!("- {name}: fetch failed ({error})"));
                }
            }
        } else if stated.starts_with("image/") {
            note.push(format!(
                "- {name}: oversized ({size} bytes, limit is {ATTACHMENT_LIMIT})"
            ));
        } else {
            // Media without model-layer support yet (phase 4 types).
            let kind = if stated.starts_with("audio/") {
                "audio"
            } else if stated.starts_with("video/") {
                "video"
            } else {
                "file"
            };
            note.push(format!(
                "- {name} — {kind}, {stated}, {size} bytes (not viewable by \
                 the agent yet; the gateway only carries image blocks now)"
            ));
        }
    }
    if note.is_empty() {
        return (String::new(), images);
    }
    let joined = note.join("\n");
    (
        format!(
            "[Attachments of this message that did NOT board the turn as \
             viewable media:]\n{joined}"
        ),
        images,
    )
}

/// Host of an `http(s)://` URL, lowercase. A hand-rolled reader keeps
/// the host allowlist SSRF-safe without trusting URL libraries with
/// exotic input — anything non-matching is refused anyway.
fn url_host(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once("://")?;
    if !matches!(scheme, "https" | "http") {
        return None;
    }
    let host_end = rest.find('/').unwrap_or(rest.len());
    let host = &rest[..host_end];
    if host.is_empty() || host.contains('@') {
        return None;
    }
    Some(host)
}

/// Magic-number sniffing: the stated media type from Discord is data,
/// never truth — the BYTES decide what boards a model turn.
fn sniff_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// One best-effort reaction add/remove on a chat trigger message.
async fn react(
    app: &GatewayApp,
    channel: &str,
    message: &str,
    add: bool,
    emoji: &str,
) {
    let result = if add {
        app.api.add_reaction(channel, message, emoji).await
    } else {
        app.api.remove_own_reaction(channel, message, emoji).await
    };
    if let Err(error) = result {
        tracing::debug!(%error, emoji, "chat reaction unavailable");
    }
}

/// Discord-surface → live session id (chat continuity per channel or
/// thread; process-lifetime cache — restart starts a fresh session;
/// the durable mapping is a later-phase store).
fn chat_sessions()
-> &'static std::sync::Mutex<std::collections::HashMap<String, agentos::SessionId>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, agentos::SessionId>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Mention-triggered agent conversation ("chat like Hermes"): the
/// message text runs through the deployment's configured agent in a
/// session bound to the Discord surface; typing stays alive while the
/// run executes; the answer is delivered as chat text in Discord-sized
/// chunks, the first chunk quoting the source message.
async fn run_discord_chat(
    app: Arc<GatewayApp>,
    state: Arc<ServerState>,
    payload: Value,
    text: String,
) {
    let message_id = payload
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let author_id = payload
        .pointer("/author/id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let raw_channel = payload
        .get("channel_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let (parent_channel, thread_id) = resolve_surface(&app, &raw_channel).await;
    let surface = thread_id.clone().unwrap_or_else(|| parent_channel.clone());

    // Reaction choreography (best-effort, never blocks the turn):
    // 👀 received → ⚙️ turn in flight, removed at terminal state →
    // ✅ answer delivered.
    const ACK: &str = "👀";
    const WORKING: &str = "⚙️";
    const DONE: &str = "✅";
    react(&app, &surface, &message_id, true, ACK).await;

    let session_key = chat_session_key(&app, &payload).await;
    // Scoped lock: the guard must never span an await (send-bound).
    let existing = chat_sessions()
        .lock()
        .expect("chat sessions")
        .get(&session_key)
        .copied();
    let session = if let Some(existing) = existing {
        existing
    } else {
        // Restart reconciliation: the durable store outlives the cache,
        // so re-bind to the newest recorded session with the same
        // deterministic key before creating a fresh one.
        let mut recovered = None;
        if let Ok(list) = state.store.list_sessions().await {
            if let Some(found) = list
                .into_iter()
                .filter(|s| s.title == session_key)
                .max_by_key(|s| s.updated_at_ms)
            {
                recovered = Some(found.id);
            }
        }
        let session = match recovered {
            Some(session) => session,
            None => {
                let created = state.store.create_session(&session_key).await;
                match created {
                    Ok(session) => session,
                    Err(error) => {
                        tracing::warn!(%error, "discord chat session creation failed");
                        send_chat_reply(&app, &surface, format!("internal error: {error}")).await;
                        return;
                    }
                }
            }
        };
        chat_sessions()
            .lock()
            .expect("chat sessions")
            .insert(session_key.clone(), session);
        session
    };

    // Typing heartbeat while the run is in flight (bubble expires ~10 s);
    // stopped once the answer arrives.
    let typing_alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let app_typing = app.clone();
        let surface_typing = surface.clone();
        let typing_alive = typing_alive.clone();
        tokio::spawn(async move {
            while typing_alive.load(std::sync::atomic::Ordering::Relaxed) {
                if let Err(error) = app_typing.api.trigger_typing(&surface_typing).await {
                    tracing::debug!(%error, "typing indicator unavailable");
                }
                tokio::time::sleep(std::time::Duration::from_secs(8)).await;
            }
        });
    }

    // Attachments (§13): images board the turn as content blocks; the
    // rest rides as an honest metadata note (downloaded from Discord's
    // own CDN, size-capped, magic-byte sniffed).
    let (media_note, images) = turn_images(&app, &payload).await;
    let text = if media_note.is_empty() {
        text.clone()
    } else {
        format!("{text}\n\n{media_note}")
    };

    // Chat queue (Hermes UX): while a previous turn is still running,
    // the new message waits (acknowledged) and submits the moment the
    // session frees, then runs as the next turn in the same session.
    const CHAT_QUEUE_WINDOW: std::time::Duration = std::time::Duration::from_secs(90);
    let queue_deadline = std::time::Instant::now() + CHAT_QUEUE_WINDOW;
    let mut queued_notice = false;
    let outcome = loop {
        match state
            .supervisor
            .submit_with_images(
                session.to_string(),
                text.clone(),
                images.clone(),
                None, // the deployment's configured agent serves every session
                None,
                format!("gateway:{author_id}").as_str(),
                Some(format!("discord:chat:{message_id}")),
                &message_id,
            )
            .await
        {
            Err(error) if error.code == "session_busy" => {
                if std::time::Instant::now() >= queue_deadline {
                    // The queue window closed: hand the turn back
                    // instead of holding Discord's expectation open.
                    break Err(error);
                }
                if !queued_notice {
                    queued_notice = true;
                    send_chat_reply(
                        &app,
                        &surface,
                        "noted — I'm still on my previous message; yours is \
                         queued and I'll answer it right after"
                            .to_owned(),
                    )
                    .await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            other => break other,
        }
    };
    typing_alive.store(false, std::sync::atomic::Ordering::Relaxed);

    match outcome {
        Ok(crate::supervisor::Submission::Replayed(_))
        | Ok(crate::supervisor::Submission::ReplayedRecorded(_)) => {
            // Discord redelivered an already-answered message: silence.
        }
        Ok(crate::supervisor::Submission::Created(entry)) => {
            // State machine, not an accumulator: 👀 hands off to ⚙️,
            // ⚙️ hands off to ✅ at delivery. Progress rides the native
            // typing bubble (a posted status card loses to Discord's
            // "(edited)" noise — the bubble IS the progress indicator).
            react(&app, &surface, &message_id, false, ACK).await;
            react(&app, &surface, &message_id, true, WORKING).await;
            match chat_terminal(&app, &state, &surface, &entry).await {
                Ok(final_text) => {
                    react(&app, &surface, &message_id, false, WORKING).await;
                    react(&app, &surface, &message_id, true, DONE).await;
                    deliver_chat_chunks(&app, &surface, &message_id, &final_text).await;
                }
                Err(error) => {
                    tracing::warn!(%error, "discord chat run ended abnormally");
                    react(&app, &surface, &message_id, false, WORKING).await;
                    send_chat_reply(&app, &surface, error).await;
                }
            }
        },
        Err(error) if error.code == "session_busy" => {
            send_chat_reply(
                &app,
                &surface,
                "my previous message is taking longer than the queue \
                 window — nudge me again in a moment"
                    .to_owned(),
            )
            .await;
        }
        Err(error) => {
            send_chat_reply(&app, &surface, format!("command failed: {error}")).await;
        }
    }
}

/// Waits (bounded) for the execution entry to reach terminal state and
/// returns its final text; errors surface what actually happened. When
/// the run enters `waiting_permission`, the clicker is told immediately
/// (§10: streaming progress) instead of staying silent until the
/// wait deadline.
const CHAT_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(570);

async fn chat_terminal(
    app: &GatewayApp,
    state: &Arc<ServerState>,
    surface: &str,
    entry: &Arc<crate::registry::ExecutionEntry>,
) -> Result<String, String> {
    let deadline = std::time::Instant::now() + CHAT_WAIT_LIMIT;
    let mut permission_notice = false;
    loop {
        let live = entry.status_async().await;
        if live.status.is_terminal() {
            break;
        }
        if matches!(live.status, crate::api::RunStatus::WaitingPermission) && !permission_notice {
            permission_notice = true;
            send_permission_notice(app, state, surface, &entry.spec.id).await;
        }
        if std::time::Instant::now() >= deadline {
            return Err(if permission_notice {
                "still waiting for your tool approval — decide in Agent \
                 Studio (Approvals inbox), then ask again"
            } else {
                "still running — nudge with any message and I'll report"
            }
            .to_owned());
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
    let snapshot = entry.terminal_snapshot.lock().await.clone();
    match snapshot {
        Some(terminal) if !terminal.final_text.is_empty() => Ok(terminal.final_text),
        Some(terminal) => match terminal.status {
            crate::api::RunStatus::Failed => Err(match &terminal.error_message {
                Some(detail) if !detail.is_empty() => format!("run failed: {detail}"),
                _ => "run failed without detail".to_owned(),
            }),
            _ => Err("run ended without output".to_owned()),
        },
        None => Ok(String::new()),
    }
}

/// Chat delivery in Discord-sized chunks (>1900 chars split at line
/// boundaries): the first chunk quotes the source message.
async fn deliver_chat_chunks(app: &GatewayApp, surface: &str, source: &str, text: &str) {
    for (index, chunk) in chat_chunks(text).iter().enumerate() {
        let mut payload = json!({ "content": chunk });
        if index == 0 {
            payload["message_reference"] = json!({ "type": 0, "message_id": source });
        }
        if let Err(error) = app.api.create_message(surface, &payload).await {
            tracing::warn!(%error, "discord chat delivery failed");
            return;
        }
    }
}

/// Discord message limit is 2000 chars; split with boundary discipline
/// (§19): paragraph breaks first, then line breaks, then sentence
/// ends, then spaces; never in the middle of an open code fence. A
/// hard cut (rare: >limit on one separator-less line) is the last
/// resort. All cuts are char-safe (no byte/mid-rune splits).
fn chat_chunks(text: &str) -> Vec<String> {
    const LIMIT: usize = 1900;
    let mut chunks = Vec::new();
    let mut remainder = text;
    while remainder.chars().count() > LIMIT {
        let cut = chat_cut(remainder, LIMIT);
        chunks.push(remainder[..cut].to_owned());
        remainder = &remainder[cut..];
    }
    if !remainder.is_empty() {
        chunks.push(remainder.to_owned());
    }
    chunks
}

/// The strongest boundary within the first `limit` chars: byte offset
/// to cut at, bulk of the text always carried forward.
fn chat_cut(remainder: &str, limit: usize) -> usize {
    let byte_hard = match remainder.char_indices().nth(limit) {
        Some((offset, _)) => offset,
        None => remainder.len(),
    };
    let head = &remainder[..byte_hard];

    // A cut at `offset` is safe when not inside an open code fence
    // (fence parity of the already-cut prefix must be even).
    let outside_fence = |offset: usize| {
        remainder[..offset].matches("```").count() % 2 == 0
    };
    // Skip microscopic chunks: carry a meaningful bulk forward.
    let worthwhile = |offset: usize| offset > limit / 8;

    let sentence = head
        .rfind(". ")
        .max(head.rfind("! "))
        .max(head.rfind("? "))
        .max(head.rfind(".\n"))
        .max(head.rfind("!\n"))
        .max(head.rfind("?\n"))
        .map(|position| position + 1);
    let candidates = [
        head.rfind("\n\n").map(|position| position + 2),
        head.rfind('\n').map(|position| position + 1),
        sentence,
        head.rfind(' ').map(|position| position + 1),
    ];
    for candidate in candidates.into_iter().flatten() {
        if worthwhile(candidate) && outside_fence(candidate) {
            return candidate;
        }
    }
    byte_hard // separator-less wall: split mid-word rather than fail
}

async fn send_chat_reply(app: &GatewayApp, surface: &str, text: String) {
    let payload = json!({ "content": text });
    if let Err(error) = app.api.create_message(surface, &payload).await {
        tracing::warn!(%error, "discord chat error delivery failed");
    }
}

// -------------------------------------------------------------- notifier

/// The attention-notification pump: subscribes to the workflow event
/// bus and posts attention-class events to the configured notify
/// channel. Failure/blocking/completion only — not every task event.
pub async fn run_notifier(app: Arc<GatewayApp>, state: Arc<ServerState>) {
    let Some(channel) = app.settings.notify_channel.clone() else {
        return; // no channel configured: quiet pump (explicitly allowed)
    };
    let mut events = state.workflows.bus.subscribe();
    loop {
        match events.recv().await {
            Ok((_seq, event)) => {
                if let Some(message) = attention_message(&app, &event, &channel) {
                    if let Err(error) = app.delivery.send(message).await {
                        tracing::warn!(%error, "gateway notification delivery failed");
                    }
                }
            }
            // Broadcast lag tolerated: the durable SSE log is the
            // reconciliation source; this pump is best-effort UX.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(missed, "gateway notifier lagged; events skipped");
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Maps bus events onto attention-class messages. Verification of
/// delivery belongs to the adapter; the pump only filters.
fn attention_message(
    app: &GatewayApp,
    event: &WorkflowEvent,
    channel_id: &str,
) -> Option<agentos_gateway::domain::OutboundMessage> {
    // (kind, severity, title, body, actions)
    let (kind, severity, title, body, actions): (
        agentos_gateway::domain::MessageKind,
        Severity,
        String,
        String,
        Vec<gw::domain::MessageAction>,
    ) = match event {
        WorkflowEvent::ApprovalRequested {
            workflow_id,
            fingerprint,
            action,
        } => {
            // Decision buttons ride the attention notice: expiring
            // single-use tokens. The mint is NOT the grant: click-time
            // authorization resolves the principal first, then the
            // registry's single-use rule guarantees one decision.
            let payload =
                json!({"workflow": workflow_id.0, "fingerprint": fingerprint}).to_string();
            let approve = app.confirmations.mint(&payload, APPROVALS_OWNER).token;
            let reject = app.confirmations.mint(&payload, APPROVALS_OWNER).token;
            (
                agentos_gateway::domain::MessageKind::ApprovalNotice,
                Severity::Attention,
                format!("Approval requested — {}", workflow_id.0),
                format!(
                    "{action}\n\nApproving runs the requested action; \
                     rejecting leaves the workflow as-is.\n\
                     Buttons expire in 5 minutes and work once."
                ),
                vec![
                    gw::domain::MessageAction {
                        label: "Approve".into(),
                        action: format!("gw:apr:{approve}"),
                        style: gw::domain::ActionStyle::Primary,
                    },
                    gw::domain::MessageAction {
                        label: "Reject".into(),
                        action: format!("gw:rej:{reject}"),
                        style: gw::domain::ActionStyle::Danger,
                    },
                ],
            )
        }
        WorkflowEvent::WorkflowTerminal {
            workflow_id,
            phase,
            detail,
        } => match phase {
            agentos_team::WorkflowPhase::Failed => (
                agentos_gateway::domain::MessageKind::Notice,
                Severity::Failure,
                format!("Workflow failed — {}", workflow_id.0),
                detail.clone(),
                Vec::new(),
            ),
            agentos_team::WorkflowPhase::Completed => (
                agentos_gateway::domain::MessageKind::Notice,
                Severity::Information,
                format!("Workflow completed — {}", workflow_id.0),
                detail.clone(),
                Vec::new(),
            ),
            _ => return None,
        },
        WorkflowEvent::GateEvaluated {
            workflow_id,
            gate,
            verdict: GateVerdict::Fail,
            ..
        } => (
            agentos_gateway::domain::MessageKind::Notice,
            Severity::Attention,
            format!("Gate failed — {} ({gate})", workflow_id.0),
            "A quality gate failed; the workflow may block or rework.".into(),
            Vec::new(),
        ),
        _ => return None,
    };
    Some(agentos_gateway::domain::OutboundMessage {
        conversation: ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: app.settings.application_id.clone().unwrap_or_default(),
            scope_id: None,
            channel_id: channel_id.to_owned(),
            thread_id: None,
        },
        kind,
        severity,
        title: Some(title),
        body,
        fields: Vec::new(),
        actions,
        link: None,
        replaces: None,
        reply_to: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_gateway::commands_spec::agentos_group;

    fn registered_group() -> Value {
        agentos_group().to_discord_json()
    }

    #[test]
    fn registration_is_stable_when_the_group_matches() {
        // Extra platform fields (ids, default permissions) never
        // participate in the diff.
        let mut current = registered_group();
        if let Some(object) = current.as_object_mut() {
            object.insert("id".into(), json!("12345"));
            object.insert("default_member_permissions".into(), Value::Null);
        }
        let desired = agentos_group().canonical();
        assert!(!needs_registration(&[current], &desired));
    }

    #[test]
    fn absent_or_legacy_or_drifted_commands_retrigger_registration() {
        let desired = agentos_group().canonical();
        // No registration at all.
        assert!(needs_registration(&[], &desired));
        // Legacy flat names: no agentos group present.
        let legacy = json!({ "name": "status", "description": "Gateway readiness summary" });
        assert!(needs_registration(&[legacy], &desired));
        // Same group name, but the subcommand set drifted.
        let drifted = {
            let mut drifted = registered_group();
            if let Some(object) = drifted.as_object_mut() {
                object.insert(
                    "options".into(),
                    json!([{ "name": "status", "type": 1, "options": [] }]),
                );
            }
            drifted
        };
        assert!(needs_registration(&[drifted], &desired));
    }

    #[test]
    fn attachments_are_recorded_not_dropped() {
        // url_host is a parser; the allowlist policy lives at the call
        // site (turn_images + fetch_cdn) — mirror that composition here.
        let parse = |url| {
            url_host(url).map(|host| CDN_HOSTS.contains(&host))
        };
        assert_eq!(parse("https://cdn.discordapp.com/attachments/1/2/a.png?x=1"), Some(true));
        assert_eq!(parse("https://evil.example/secret.sh"), Some(false));
        assert_eq!(parse("ftp://cdn.discordapp.com/x"), None);
        assert_eq!(parse("iterating nothing"), None);
    }

    #[test]
    fn image_sniffing_beats_stated_media_types() {
        let png = vec![0x89, b'P', b'N', b'G', 0, 1, 2, 3];
        assert_eq!(sniff_media_type(&png), Some("image/png"));
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        assert_eq!(sniff_media_type(&jpeg), Some("image/jpeg"));
        assert_eq!(sniff_media_type(b"#!/bin/sh\nrm -rf /"), None);
    }

    #[test]
    fn chat_chunks_prefer_paragraph_boundaries() {
        let paragraph = "x".repeat(1200);
        let text = format!("{paragraph}\n\n{paragraph}");
        let chunks = chat_chunks(&text);
        assert!(chunks.len() > 1);
        let second = &chunks[1];
        assert_eq!(second, &paragraph, "cut exactly at the paragraph break");
    }

    #[test]
    fn chat_chunks_never_split_runes() {
        // Emoji walls: byte-unsafe indexing would panic here.
        let wall = "🙂".repeat(2001);
        let chunks = chat_chunks(&wall);
        let joined = chunks.concat();
        assert_eq!(joined, wall, "lossless, char-safe");
    }

    #[test]
    fn chat_chunks_respect_open_code_fences() {
        let line = "a".repeat(500);
        let text = format!("```rust\n{line}\n```\n\n{text_after:-^1500}", text_after = "b");
        let chunks = chat_chunks(&text);
        // The hard cut never lands inside the fence: the head part must
        // have even fence parity unless it hit a separator-less wall.
        let head = &chunks[0];
        assert!(
            head.matches("```").count() % 2 == 0,
            "chunk must not end inside an open fence: {head:?}"
        );
    }

    #[test]
    fn chat_chunks_carry_the_tail_of_multiline_text() {
        let line = "a".repeat(1000);
        let text = format!("{line}\n{line}\n\tail");
        let chunks = chat_chunks(&text);
        assert!(chunks.concat().ends_with("ail"), "tail survives");
    }
}
