//! Workflow API (v0.10 §5): autonomous team workflows through the
//! headless server — start, observe (durable ordered event log),
//! snapshot, approve, and cancel. Observability is served from the
//! durable [`WorkflowStore`], so restarts and replays keep an auditable
//! total order (ADR 0033). Human approvals resolve over HTTP through
//! `PollingApprovals` (§3G).

// The helpers here return axum's `Response` (128 bytes) as their error so a
// handler can pass it straight back; boxing it would only add unwrapping.
#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::Stream;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use agentos_team::events::WorkflowEventBus;
use agentos_team::store::MemoryWorkflowStore;
use agentos_team::{
    ApprovalDecision, Engine, EngineConfig, PollingApprovals, TeamConfig, WorkflowEvent,
    WorkflowId, WorkflowPlan, WorkflowStore,
};

/// Live workflow surface for the server process: one durable store,
/// one broadcast bus, and per-engine handles.
pub struct WorkflowApi {
    pub store: Arc<dyn WorkflowStore>,
    pub bus: WorkflowEventBus,
    /// Cancel tokens of started engines.
    pub active: std::sync::Mutex<HashMap<WorkflowId, tokio_util::sync::CancellationToken>>,
    /// Final reports of finished engines (per-workflow JSON).
    pub finished: std::sync::Mutex<HashMap<WorkflowId, serde_json::Value>>,
    /// Live provider instances role-agent model specs resolve against;
    /// shared with the registry so runtime-added providers reach the
    /// next started workflow.
    pub providers: Arc<crate::providers::ProviderCatalog>,
    /// Runtime MCP control: the server's manager view (toggle/status).
    /// `None` in tests that build the API directly.
    pub mcp_control: Option<Arc<dyn agentos::mcp_registration::McpRuntimeControl>>,
    /// Fallback models and chains role agents share with the operator's
    /// own agent. Empty in tests that build the API directly.
    pub model_fallback: agentos::ModelFallback,
    /// Whether every caller of this API is the owner: true when requests
    /// must carry the configured API key.
    pub owner: bool,
}

impl std::fmt::Debug for WorkflowApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowApi").finish_non_exhaustive()
    }
}

impl WorkflowApi {
    /// In-memory workflow API (embedded mode, non-sqlite stores).
    pub fn memory(catalog: Arc<crate::providers::ProviderCatalog>) -> Arc<Self> {
        Arc::new(Self {
            store: Arc::new(MemoryWorkflowStore::new()),
            bus: WorkflowEventBus::new(),
            active: std::sync::Mutex::new(HashMap::new()),
            finished: std::sync::Mutex::new(HashMap::new()),
            providers: catalog,
            mcp_control: None,
            model_fallback: agentos::ModelFallback::default(),
            owner: false,
        })
    }

    /// SDK-embedding / test entry: launch with an explicit engine
    /// config (mock scripts, custom approval handler, timing control).
    /// The normal server path is [`start`].
    pub async fn start_with_config(
        self: &Arc<Self>,
        team_jsonc: &serde_json::Value,
        plan: WorkflowPlan,
        config: EngineConfig,
    ) -> Result<WorkflowId, Response> {
        let team = match deserialize_team(team_jsonc) {
            Ok(team) => team,
            Err(response) => return Err(*response),
        };
        self.launch(team, plan, config).await
    }

    /// Validates + starts the engine on a detached task; approval
    /// decisions come back over `decide` (HTTP) via the polling
    /// handler reading the same store (§3G: the operator answers over
    /// HTTP, the engine parks until it does).
    pub async fn start(
        self: &Arc<Self>,
        team_jsonc: &serde_json::Value,
        plan: WorkflowPlan,
        workspace: Option<PathBuf>,
    ) -> Result<WorkflowId, Response> {
        let team = match deserialize_team(team_jsonc) {
            Ok(team) => team,
            Err(response) => return Err(*response),
        };
        let mut config = agentos_team::EngineConfig::with_mcp_control(
            workspace.unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
            self.mcp_control.clone(),
        );
        config.approvals = Arc::new(PollingApprovals {
            store: self.store.clone(),
            poll: std::time::Duration::from_secs(2),
        });
        // Role agents resolve model specs (`<instance>/<model>`) against
        // the same configured provider instances the operator's own
        // agent uses; without these, only first-party providers exist.
        config.named_providers = self.providers.snapshot();
        // ... and the same fallback models and chains, so a primary the
        // operator's agent found failing is skipped here too.
        config.model_fallback = self.model_fallback.clone();
        config.owner = self.owner;
        self.launch(team, plan, config).await
    }
    async fn launch(
        self: &Arc<Self>,
        team: TeamConfig,
        plan: WorkflowPlan,
        mut config: EngineConfig,
    ) -> Result<WorkflowId, Response> {
        config.bus = Some(self.bus.clone());
        let token = tokio_util::sync::CancellationToken::new();
        config.cancellation = token.clone();
        let engine = Engine::start(team, plan, config, self.store.clone())
            .await
            .map_err(|error| bad_request(&error.to_string()))?;
        let id = engine.id.clone();

        self.active
            .lock()
            .expect("active registry")
            .insert(id.clone(), token);

        let engine_id = id.clone();
        let api = self.clone();
        tokio::spawn(async move {
            match engine.run().await {
                Ok(report) => {
                    let json = serde_json::to_value(&report).unwrap_or(serde_json::json!({}));
                    api.finished
                        .lock()
                        .expect("finished registry")
                        .insert(engine_id.clone(), json);
                }
                Err(error) => {
                    tracing::warn!(workflow = %engine_id, error = %error, "workflow engine failed");
                }
            }
            api.active
                .lock()
                .expect("active registry")
                .remove(&engine_id);
        });
        Ok(id)
    }

    /// Ordered durable replay of every event of one workflow.
    pub async fn events(&self, id: &WorkflowId) -> Result<Vec<(u64, WorkflowEvent)>, Response> {
        self.store
            .list_events(id)
            .await
            .map_err(|error| internal(&error.to_string()))
    }

    /// Snapshot: workflow record + task rows (+ final report).
    pub async fn snapshot(&self, id: &WorkflowId) -> Result<serde_json::Value, Response> {
        let record = self
            .store
            .get_workflow(id)
            .await
            .map_err(|error| internal(&error.to_string()))?
            .ok_or_else(|| not_found(id))?;
        let tasks = self
            .store
            .get_tasks(id)
            .await
            .map_err(|error| internal(&error.to_string()))?;
        let report = self
            .finished
            .lock()
            .expect("finished registry")
            .get(id)
            .cloned();
        Ok(serde_json::json!({
            "id": id.to_string(),
            "goal": record.goal,
            "phase": record.phase.name(),
            "tasks": tasks.iter().map(|t| serde_json::json!({
                "id": t.def.id,
                "title": t.def.title,
                "role": t.def.role,
                "deps": t.def.deps,
                "state": t.state.name(),
                "assignedTo": t.assigned_to,
                "attempts": t.attempts,
                "reworkRounds": t.rework_rounds,
                "integrated": t.integrated,
                "detail": t.detail,
            })).collect::<Vec<_>>(),
            "report": report,
        }))
    }

    /// Records an operator decision made over HTTP; the engine's
    /// polling handler picks it up within seconds. `reason` is an
    /// optional operator note stored with the decision.
    pub async fn decide(
        &self,
        id: &WorkflowId,
        fingerprint: &str,
        approved: bool,
        reason: Option<String>,
    ) -> Result<serde_json::Value, Response> {
        // Serialize check→decide→record: two concurrent operator POSTs
        // (client retry races) must not both observe "undecided" and
        // double the audit trail.
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let request = self
            .store
            .get_approval(id, fingerprint)
            .await
            .map_err(|error| internal(&error.to_string()))?
            .ok_or_else(|| not_found(id))?;
        // Idempotent by fingerprint (client retries must not duplicate the
        // audit trail): the same decision replays the same answer without
        // recording a second event; a *different* decision is a conflict.
        if let Some(existing) = &request.decision {
            // The workflow was cancelled while this request was parked:
            // nobody decided it and no decision can land any more.
            if existing.cancelled {
                return Err(approval_cancelled(format!(
                    "approval {fingerprint} was closed because its workflow was cancelled"
                )));
            }
            if existing.approved == approved {
                return Ok(serde_json::json!({
                    "fingerprint": request.id,
                    "actionKind": request.action_kind,
                    "approved": approved,
                    "authority": existing.authority,
                    "alreadyDecided": true,
                }));
            }
            return Err(crate::api::ApiError {
                status: StatusCode::CONFLICT,
                code: "decision_conflict",
                message: format!(
                    "approval {fingerprint} was already decided (approved={}) by {}",
                    existing.approved, existing.authority
                ),
                retry_after: None,
            }
            .into_response());
        }
        // Cancel was requested and the engine is closing this request:
        // refuse now rather than record a decision nothing will act on.
        let cancelling = self
            .active
            .lock()
            .expect("active registry")
            .get(id)
            .is_some_and(|token| token.is_cancelled());
        if cancelling {
            return Err(approval_cancelled(format!(
                "approval {fingerprint} belongs to a workflow being cancelled"
            )));
        }
        let decision = ApprovalDecision {
            approved,
            authority: "operator-over-http".into(),
            at_ms: agentos_team::now_ms(),
            reason,
            cancelled: false,
        };
        self.store
            .decide_approval(id, fingerprint, &decision)
            .await
            .map_err(|error| internal(&error.to_string()))?;
        let event = WorkflowEvent::ApprovalDecided {
            workflow_id: id.clone(),
            fingerprint: fingerprint.to_owned(),
            approved,
            authority: decision.authority.clone(),
            cancelled: false,
        };
        let seq = self
            .store
            .record_event(id, &event)
            .await
            .map_err(|error| internal(&error.to_string()))?;
        self.bus.publish(seq, event);
        Ok(serde_json::json!({
            "fingerprint": request.id,
            "actionKind": request.action_kind,
            "approved": approved,
            "authority": decision.authority,
            "reason": decision.reason,
        }))
    }

    /// Cancels a live workflow (durable `Cancelled` states per task).
    pub fn cancel(&self, id: &WorkflowId) -> bool {
        match self.active.lock().expect("active registry").get(id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }
}

fn deserialize_team(value: &serde_json::Value) -> Result<TeamConfig, Box<Response>> {
    deserialize_team_message(value).map_err(|message| Box::new(bad_request(&message)))
}

fn deserialize_team_message(value: &serde_json::Value) -> Result<TeamConfig, String> {
    let text = match value {
        serde_json::Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    TeamConfig::parse(&text).map_err(|error| error.to_string())
}

fn bad_request(message: &str) -> Response {
    crate::api::ApiError::bad_request(message.to_owned()).into_response()
}

fn not_found(id: &WorkflowId) -> Response {
    crate::api::ApiError::not_found("workflow", id).into_response()
}

fn internal(message: &str) -> Response {
    crate::api::ApiError::internal(message.to_owned()).into_response()
}

/// 409 for a decision on an approval its workflow's cancel closed.
fn approval_cancelled(message: String) -> Response {
    crate::api::ApiError {
        status: StatusCode::CONFLICT,
        code: "approval_cancelled",
        message,
        retry_after: None,
    }
    .into_response()
}

// ------------------------------------------------------------------ routes

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartWorkflowBody {
    /// Team config (object or JSONC string).
    pub team: serde_json::Value,
    /// Workflow plan (object; tasks must validate against the team).
    pub plan: serde_json::Value,
    /// Workspace the workflow runs in (must be a git repo).
    pub workspace: Option<String>,
}

pub async fn start_workflow(
    State(state): State<Arc<crate::state::ServerState>>,
    Json(body): Json<StartWorkflowBody>,
) -> Response {
    let plan: WorkflowPlan = match serde_json::from_value(body.plan) {
        Ok(plan) => plan,
        Err(error) => return bad_request(&error.to_string()),
    };
    // Start-time model readiness (v0.12 §3/§4): a configured-but-unusable
    // model must fail *here*, with a corrective message, not burn task
    // attempts inside the engine.
    if let Ok(team) = deserialize_team(&body.team) {
        let specs = collect_model_specs(&team);
        let readiness = crate::providers::model_readiness(
            &state.provider_registry,
            &state.providers_catalog,
            &specs,
        )
        .await;
        let blocked: Vec<_> = readiness
            .iter()
            .filter(|r| r.status == "not_ready")
            .collect();
        if let Some(first) = blocked.first() {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": {
                        "code": "model_not_ready",
                        "message": first.detail.clone().unwrap_or_else(|| format!("{} is not ready.", first.spec)),
                        "models": readiness,
                    }
                })),
            )
                .into_response();
        }
    } // team errors surface through the engine's own validation
    let workspace = body.workspace.as_ref().map(PathBuf::from);
    match state.workflows.start(&body.team, plan, workspace).await {
        Ok(id) => (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "id": id.to_string(),
                "eventsUrl": format!("/api/v1/workflows/{id}/events"),
            })),
        )
            .into_response(),
        Err(response) => response,
    }
}

/// Every model spec a team references (team default + agent overrides).
fn collect_model_specs(team: &TeamConfig) -> Vec<String> {
    let mut specs = Vec::new();
    if let Some(default) = &team.default_model {
        specs.push(default.clone());
    }
    for agent in &team.agents {
        if let Some(model) = &agent.model {
            if !specs.contains(model) {
                specs.push(model.clone());
            }
        }
    }
    specs
}

pub async fn list_workflows(State(state): State<Arc<crate::state::ServerState>>) -> Response {
    match state.workflows.store.list_workflows().await {
        Ok(records) => Json(
            records
                .iter()
                .map(|record| {
                    serde_json::json!({
                        "id": record.id.to_string(),
                        "name": record.name,
                        "goal": record.goal,
                        "phase": record.phase.name(),
                        "updatedAtMs": record.updated_at_ms,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(error) => internal(&error.to_string()),
    }
}

pub async fn workflow_detail(
    State(state): State<Arc<crate::state::ServerState>>,
    Path(id_text): Path<String>,
) -> Response {
    let id = WorkflowId(id_text);
    match state.workflows.snapshot(&id).await {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(response) => response,
    }
}

pub async fn workflow_events(
    State(state): State<Arc<crate::state::ServerState>>,
    Path(id_text): Path<String>,
) -> Response {
    let id = WorkflowId(id_text);
    match state.workflows.events(&id).await {
        Ok(events) => Json(
            events
                .iter()
                .map(|(seq, event)| serde_json::json!({ "seq": seq, "event": event }))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(response) => response,
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct ApproveBody {
    pub approved: bool,
    /// Optional operator note stored with the decision (max 500 chars).
    #[serde(default)]
    pub reason: Option<String>,
}

/// Longest operator note a decision keeps; longer input is cut here.
pub const DECISION_REASON_MAX_CHARS: usize = 500;

/// Trims a decision note: blank becomes `None`, long input is cut at
/// [`DECISION_REASON_MAX_CHARS`] characters.
pub fn normalize_reason(reason: Option<&str>) -> Option<String> {
    let trimmed = reason?.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(DECISION_REASON_MAX_CHARS).collect())
}

pub async fn workflow_approve(
    State(state): State<Arc<crate::state::ServerState>>,
    Path((id_text, fingerprint)): Path<(String, String)>,
    Json(body): Json<ApproveBody>,
) -> Response {
    let id = WorkflowId(id_text);
    match state
        .workflows
        .decide(
            &id,
            &fingerprint,
            body.approved,
            normalize_reason(body.reason.as_deref()),
        )
        .await
    {
        Ok(body) => Json(body).into_response(),
        Err(response) => response,
    }
}

pub async fn workflow_cancel(
    State(state): State<Arc<crate::state::ServerState>>,
    Path(id_text): Path<String>,
) -> Response {
    let id = WorkflowId(id_text);
    if state.workflows.cancel(&id) {
        (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "cancel": "requested" })),
        )
            .into_response()
    } else {
        not_found(&id)
    }
}

// ------------------------------------------------------------------ approvals

/// `GET /api/v1/approvals` — the canonical pending-approval aggregation
/// (v0.12): every undecided approval across all workflows, oldest first,
/// joined with the workflow's identity. Mission Control, the Approval
/// Inbox, and workflow detail all render this one source.
pub async fn list_pending_approvals(
    State(state): State<Arc<crate::state::ServerState>>,
) -> Response {
    let pending = match state.workflows.store.pending_approvals_all().await {
        Ok(pending) => pending,
        Err(error) => return internal(&error.to_string()),
    };
    let mut items = Vec::with_capacity(pending.len());
    for request in pending {
        let record = state
            .workflows
            .store
            .get_workflow(&request.workflow_id)
            .await
            .ok()
            .flatten();
        items.push(serde_json::json!({
            "workflowId": request.workflow_id.0,
            "workflowName": record.as_ref().map(|r| r.name.clone()),
            "workflowGoal": record.as_ref().map(|r| r.goal.clone()),
            "workflowPhase": record.as_ref().map(|r| r.phase.name()),
            "fingerprint": request.id,
            "actionKind": request.action_kind,
            "action": request.action,
            "requestedAtMs": request.requested_at_ms,
        }));
    }
    Json(items).into_response()
}

// ------------------------------------------------------------------ validation

/// One field-mapped validation issue (`POST /api/v1/workflows/validate`).
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationIssue {
    /// JSON path into the team/plan document (`tasks[0].role`).
    pub path: String,
    /// Stable machine code.
    pub code: String,
    /// Human-readable corrective message.
    pub message: String,
    /// `error` (blocks start) or `warning`.
    pub severity: String,
}

/// `POST /api/v1/workflows/validate` — full start-path validation with
/// zero side effects: team config, plan structure, workspace, and model
/// readiness, every issue mapped to a JSON path so form UIs can point at
/// the visible field it belongs to.
pub async fn validate_workflow(
    State(state): State<Arc<crate::state::ServerState>>,
    Json(body): Json<StartWorkflowBody>,
) -> Response {
    let mut issues: Vec<ValidationIssue> = Vec::new();

    let team = match deserialize_team_message(&body.team) {
        Ok(team) => Some(team),
        Err(message) => {
            issues.push(ValidationIssue {
                path: "team".into(),
                code: "team_invalid".into(),
                message,
                severity: "error".into(),
            });
            None
        }
    };

    let plan: Result<WorkflowPlan, String> =
        serde_json::from_value(body.plan.clone()).map_err(|error| error.to_string());
    let plan = match plan {
        Ok(plan) => Some(plan),
        Err(error) => {
            issues.push(ValidationIssue {
                path: "plan".into(),
                code: "plan_parse".into(),
                message: format!("The plan is not valid JSON: {error}"),
                severity: "error".into(),
            });
            None
        }
    };

    if let (Some(team), Some(plan)) = (&team, &plan) {
        for issue in team.validate_issues() {
            issues.push(ValidationIssue {
                path: format!("team.{}", issue.path),
                code: issue.code,
                message: issue.message,
                severity: "error".into(),
            });
        }
        for issue in plan.validate_issues(team) {
            issues.push(ValidationIssue {
                path: format!("plan.{}", issue.path),
                code: issue.code,
                message: issue.message,
                severity: "error".into(),
            });
        }
    } else if let Some(plan) = &plan {
        // Team did not parse: validate plan structure only, ignoring
        // role checks that would all be false positives.
        let empty = TeamConfig {
            name: String::new(),
            default_model: None,
            agents: Vec::new(),
            workflow: agentos_team::spec::WorkflowConfig::default(),
            gates: Vec::new(),
            extra: Default::default(),
        };
        for issue in plan.validate_issues(&empty) {
            if issue.code == "unknown_role" {
                continue;
            }
            issues.push(ValidationIssue {
                path: format!("plan.{}", issue.path),
                code: issue.code,
                message: issue.message,
                severity: "error".into(),
            });
        }
    }

    // Workspace validation (read-only git inspection).
    let workspace = body.workspace.as_ref().map(|path| {
        let info = agentos_team::workspace::inspect(&PathBuf::from(path));
        if !info.is_git_repo {
            issues.push(ValidationIssue {
                path: "workspace".into(),
                code: "workspace_invalid".into(),
                message: info
                    .error
                    .clone()
                    .unwrap_or_else(|| "The workspace must be a git repository.".into()),
                severity: "error".into(),
            });
        }
        info
    });

    // Model readiness: `not_ready` blocks start; `unknown` is a warning.
    let models = match &team {
        Some(team) => {
            let specs = collect_model_specs(team);
            let readiness = crate::providers::model_readiness(
                &state.provider_registry,
                &state.providers_catalog,
                &specs,
            )
            .await;
            for entry in &readiness {
                if entry.status == "not_ready" {
                    issues.push(ValidationIssue {
                        path: "team.models".into(),
                        code: "model_not_ready".into(),
                        message: entry
                            .detail
                            .clone()
                            .unwrap_or_else(|| format!("{} is not ready to run.", entry.spec)),
                        severity: "error".into(),
                    });
                }
            }
            Some(readiness)
        }
        None => None,
    };

    let ok = issues.iter().all(|issue| issue.severity != "error");
    Json(serde_json::json!({
        "ok": ok,
        "issues": issues,
        "workspace": workspace,
        "models": models,
    }))
    .into_response()
}

/// `POST /api/v1/workspaces/validate` — read-only git inspection of a
/// candidate workspace: branch, dirty state, worktree compatibility.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidateWorkspaceBody {
    pub path: String,
}

pub async fn validate_workspace(
    State(_state): State<Arc<crate::state::ServerState>>,
    Json(body): Json<ValidateWorkspaceBody>,
) -> Response {
    let path = PathBuf::from(body.path.trim());
    if !path.is_absolute() {
        return bad_request(
            "Give the workspace as an absolute path (the server validates its own filesystem).",
        );
    }
    let info = agentos_team::workspace::inspect(&path);
    Json(info).into_response()
}

// ------------------------------------------------------------------ planning

/// Runs one streaming completion and collects the text. Mid-stream
/// failures (gateways occasionally drop the SSE stream: "bad SSE data:
/// EOF") retry once — matching the runtime's own bounded retry for
/// agent runs. Connect-phase errors return immediately (deterministic
/// classification, not noise).
async fn collect_completion(
    provider: &dyn agentos_core::provider::Provider,
    request: agentos_core::model::ModelRequest,
    origin: agentos_core::model::RequestOrigin,
) -> Result<String, agentos_core::provider::ProviderError> {
    for attempt in 0..2 {
        // Connect-phase errors are deterministic: no retry.
        let mut stream = provider
            .complete_stream_for(request.clone(), origin)
            .await?;
        use futures::StreamExt;
        let mut text = String::new();
        let mut mid_stream_failure = false;
        while let Some(event) = stream.next().await {
            match event {
                Ok(agentos_core::model::ProviderEvent::TextDelta { text: delta, .. }) => {
                    text.push_str(&delta);
                }
                Ok(agentos_core::model::ProviderEvent::Completed { .. }) => return Ok(text),
                Ok(_) => {}
                Err(_) => {
                    mid_stream_failure = true;
                    break;
                }
            }
        }
        if !mid_stream_failure && !text.is_empty() {
            return Ok(text);
        }
        if attempt == 1 {
            return Err(agentos_core::provider::ProviderError::Protocol(
                "planner stream failed twice (mid-stream drop or empty response)".into(),
            ));
        }
    }
    unreachable!("retry loop always returns")
}

/// `POST /api/v1/workflows/propose` — "Let AgentOS plan": one model call
/// drafts a plan from the mission text. Generation is not execution: the
/// endpoint never starts anything, and the draft must pass the same
/// structural validation before a workflow can use it.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposePlanBody {
    /// Team config (object or JSONC string) — roles constrain the plan.
    pub team: serde_json::Value,
    /// What the mission should accomplish.
    pub goal: String,
    /// Constraints the plan must respect (free text).
    #[serde(default)]
    pub constraints: Option<String>,
    /// Definition of done for the whole mission.
    #[serde(default)]
    pub definition_of_done: Option<String>,
    /// Relevant files or subsystems.
    #[serde(default)]
    pub files: Option<String>,
    /// Upper bound on proposed tasks.
    #[serde(default)]
    pub max_tasks: Option<u32>,
    /// Model spec override (`<instance>/<model>`); default = team default.
    #[serde(default)]
    pub model: Option<String>,
}

pub async fn propose_plan(
    State(state): State<Arc<crate::state::ServerState>>,
    Json(body): Json<ProposePlanBody>,
) -> Response {
    let team = match deserialize_team(&body.team) {
        Ok(team) => team,
        Err(response) => return *response,
    };
    if body.goal.trim().is_empty() {
        return bad_request("Describe what this workflow should accomplish.");
    }

    // Resolve the planning model: explicit spec → team default → refuse
    // (guessing a model would silently change capability or cost).
    let spec = body.model.clone().or_else(|| team.default_model.clone());
    let Some((instance, model)) = spec
        .as_deref()
        .and_then(|s| s.split_once('/'))
        .map(|(instance, model)| (instance.to_owned(), model.to_owned()))
    else {
        return bad_request(
            "No model is set for planning: set defaultModel on the team (as <instance>/<model>) or pass a model.",
        );
    };
    let Some(provider) = state.providers_catalog.get(&instance) else {
        return bad_request(&format!(
            "Provider instance {instance:?} is not configured on the server; add it in Models & providers."
        ));
    };

    let roles: Vec<String> = team
        .agents
        .iter()
        .map(|agent| format!("- {} (role: {})", agent.name, agent.role))
        .collect();
    let mut prompt = format!(
        "Draft a workflow plan for an autonomous engineering team.\n\n\
         Mission: {}\n",
        body.goal.trim()
    );
    if let Some(constraints) = &body.constraints {
        prompt.push_str(&format!("\nConstraints: {constraints}\n"));
    }
    if let Some(dod) = &body.definition_of_done {
        prompt.push_str(&format!("\nDefinition of done: {dod}\n"));
    }
    if let Some(files) = &body.files {
        prompt.push_str(&format!("\nRelevant files or subsystems: {files}\n"));
    }
    if let Some(max_tasks) = body.max_tasks {
        prompt.push_str(&format!("\nAt most {max_tasks} tasks.\n"));
    }
    prompt.push_str(&format!(
        "\nTeam members (tasks must use one of these roles):\n{}\n\n\
         Respond with ONLY a JSON object, no prose, no code fences:\n\
         {{\"goal\": string, \"tasks\": [{{\"id\": \"t1\", \"title\": string, \
         \"description\": string, \"role\": string, \"acceptanceCriteria\": [string], \
         \"deps\": [string]}}]}}\n\
         Rules: ids t1..tN in execution order; every task needs at least one \
         concrete acceptance criterion; use deps only for tasks that must \
         finish first; keep descriptions specific enough for an agent to act on.\n",
        roles.join("\n"),
    ));

    let request = agentos_core::model::ModelRequest {
        model,
        system: Some(
            "You are a precise technical planner. You respond with valid JSON only.".to_owned(),
        ),
        messages: vec![agentos_core::Message::user_text(prompt)],
        tools: vec![],
        max_output_tokens: 4096,
        temperature: Some(0.2),
        effort: None,
    };
    let origin = state.request_origin();
    let raw = match collect_completion(provider.as_ref(), request, origin).await {
        Ok(raw) => raw,
        Err(error) => {
            let (status, detail) = crate::providers::classify_provider_error(&error);
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": {
                        "code": "planner_unavailable",
                        "message": format!("The planning model call failed ({status}): {detail}"),
                    }
                })),
            )
                .into_response();
        }
    };

    let extracted = extract_json_object(&raw);
    let issues = match &extracted {
        Some(value) => match serde_json::from_value::<WorkflowPlan>(value.clone()) {
            Ok(plan) => plan
                .validate_issues(&team)
                .into_iter()
                .map(|issue| ValidationIssue {
                    path: format!("plan.{}", issue.path),
                    code: issue.code,
                    message: issue.message,
                    severity: "error".into(),
                })
                .collect::<Vec<_>>(),
            Err(error) => vec![ValidationIssue {
                path: "plan".into(),
                code: "plan_parse".into(),
                message: format!("The drafted plan is not a valid plan object: {error}"),
                severity: "error".into(),
            }],
        },
        None => vec![ValidationIssue {
            path: "plan".into(),
            code: "plan_missing".into(),
            message: "The model did not return a JSON plan; edit the raw output or build the plan manually.".into(),
            severity: "error".into(),
        }],
    };
    let ok = issues.is_empty();
    Json(serde_json::json!({
        "ok": ok,
        "plan": if ok { extracted } else { None },
        "raw": raw,
        "issues": issues,
    }))
    .into_response()
}

/// Best-effort JSON extraction from model output (fences, prose around
/// the object, trailing commentary).
fn extract_json_object(text: &str) -> Option<serde_json::Value> {
    let trimmed = text.trim();
    let fenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|rest| rest.trim_end_matches("```").trim());
    let candidate = fenced.unwrap_or(trimmed);
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(candidate) {
        return Some(value);
    }
    let start = candidate.find('{')?;
    let end = candidate.rfind('}')?;
    if end < start {
        return None;
    }
    serde_json::from_str(&candidate[start..=end]).ok()
}

/// Planner drift repair: normalizes plan task roles that obviously name
/// a registered team role in other words ("builder" → "developer",
/// "auditor" → "reviewer"), returning human-readable notes. Unknown
/// roles are left untouched for the validator to report.
fn normalize_plan_roles(plan: &mut serde_json::Value, team: &TeamConfig) -> Vec<String> {
    let roles: Vec<String> = team.agents.iter().map(|a| a.role.clone()).collect();
    if roles.is_empty() {
        return Vec::new();
    }
    let developer_role = roles
        .iter()
        .find(|r| {
            let r = r.to_lowercase();
            r.contains("dev") || r.contains("implement") || r.contains("build") || r.contains("cod")
        })
        .or_else(|| roles.first())
        .cloned();
    let reviewer_role = roles
        .iter()
        .find(|r| {
            let r = r.to_lowercase();
            r.contains("review") || r.contains("audit") || r.contains("inspect")
        })
        .cloned();

    let mut notes = Vec::new();
    let Some(tasks) = plan.get_mut("tasks").and_then(|t| t.as_array_mut()) else {
        return notes;
    };
    for (index, task) in tasks.iter_mut().enumerate() {
        let Some(role) = task.get("role").and_then(|r| r.as_str()).map(str::to_owned) else {
            continue;
        };
        if roles.iter().any(|r| r.eq_ignore_ascii_case(&role)) {
            continue; // already a registered role
        }
        let lowered = role.to_lowercase();
        let replacement = if lowered.contains("review")
            || lowered.contains("audit")
            || lowered.contains("inspect")
        {
            reviewer_role.clone()
        } else {
            developer_role.clone()
        };
        if let Some(replacement) = replacement {
            if let Some(task_obj) = task.as_object_mut() {
                task_obj.insert(
                    "role".into(),
                    serde_json::Value::String(replacement.clone()),
                );
                notes.push(format!(
                    "Task {} role {:?} is not a registered role; normalized to {replacement:?}.",
                    task_obj.get("id").and_then(|id| id.as_str()).unwrap_or("?"),
                    role
                ));
            }
        }
        let _ = index;
    }
    notes
}

// ------------------------------------------------------------------ mission-first proposal (v0.12 §1-2)

/// `POST /api/v1/mission/propose` — the DEFAULT authoring flow: one
/// model call drafts BOTH the team (members, roles, permissions,
/// models, policy) and the task plan (dependencies, criteria) from the
/// mission text. The architecture intent (plans/v0.10 §6) is that the
/// planner agent drafts and humans approve; the guided builders become
/// the adjustment surface. Generation is not execution: nothing starts
/// here, and the drafts must pass the deterministic validators before
/// the review screen offers start.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MissionProposeBody {
    /// What the mission should accomplish.
    pub goal: String,
    #[serde(default)]
    pub constraints: Option<String>,
    #[serde(default)]
    pub definition_of_done: Option<String>,
    /// Relevant files or subsystems.
    #[serde(default)]
    pub files: Option<String>,
    /// Upper bound on proposed tasks.
    #[serde(default)]
    pub max_tasks: Option<u32>,
    /// Model spec for the planner itself; default = server default.
    #[serde(default)]
    pub model: Option<String>,
}

pub async fn propose_mission(
    State(state): State<Arc<crate::state::ServerState>>,
    Json(body): Json<MissionProposeBody>,
) -> Response {
    if body.goal.trim().is_empty() {
        return bad_request("Describe what this mission should accomplish.");
    }

    // Planning model: explicit spec → server default from the registry →
    // refuse (guessing would silently change provider/cost).
    let defaults = state.provider_registry.defaults();
    let spec = body
        .model
        .clone()
        .or_else(|| defaults.default_model.clone());
    let Some((instance, model)) = spec
        .as_deref()
        .and_then(|s| s.split_once('/'))
        .map(|(instance, model)| (instance.to_owned(), model.to_owned()))
    else {
        return bad_request(
            "No default model is configured for planning: pick one on the Models & providers page.",
        );
    };
    let Some(provider) = state.providers_catalog.get(&instance) else {
        return bad_request(&format!(
            "Provider instance {instance:?} is not configured on the server; add it in Models & providers."
        ));
    };

    // Constrain the drafting to verified, enabled registry models so
    // proposals are startable as-is.
    let verified: Vec<String> = state
        .provider_registry
        .model_entries(None)
        .iter()
        .filter(|entry| entry.enabled && entry.verify_status == "verified")
        .map(|entry| format!("{}/{}", entry.provider, entry.model))
        .collect();
    if verified.is_empty() {
        return bad_request(
            "No verified models are enabled yet: verify a model on the Models & providers page first.",
        );
    }

    let mut prompt = format!(
        "Design the autonomous engineering team and its task plan for this mission.\n\n\
         Mission: {}\n",
        body.goal.trim()
    );
    if let Some(constraints) = &body.constraints {
        prompt.push_str(&format!("\nConstraints: {constraints}\n"));
    }
    if let Some(dod) = &body.definition_of_done {
        prompt.push_str(&format!("\nDefinition of done: {dod}\n"));
    }
    if let Some(files) = &body.files {
        prompt.push_str(&format!("\nRelevant files or subsystems: {files}\n"));
    }
    prompt.push_str(&format!(
        "\nHard rules:\n\
         - Use ONLY these verified models for every agent: {}\n\
         - 2 to 4 agents, unique roles. Implementers get file+git permissions and git_worktree isolation; reviewers are read-only (read/list/grep/diff) and shared.\n\
         - workflow: maxConcurrent 2-3, reworkRounds 1, maxReworkTasks 4-8, approvals exactly [\"deliver\"].\n\
         - Every implementer needs permissions for read_file, list_files, grep, write_file, edit_file, git_status, git_diff, git_commit.\n\
         - Plan: 2 to {} tasks with ids t1..tN in execution order; deps only when a task must finish first; every task needs at least one CONCRETE acceptance criterion (a checkable fact, not \"works well\"). The last task should be a review task whose role is a reviewer agent.\n\
         - Every task's \"role\" MUST be EXACTLY one of the team agent role strings you used above — copy it character for character. Never invent new role names.\n\
         \nRespond with ONLY a JSON object, no prose, no code fences:\n\
         {{\"rationale\": string, \"team\": {{\"name\": string, \"defaultModel\": string, \"agents\": [{{\"name\": string, \"role\": string, \"isolation\": \"shared\"|\"git_worktree\", \"permissions\": [string], \"model\": string}}], \"workflow\": {{\"maxConcurrent\": number, \"reworkRounds\": number, \"maxReworkTasks\": number, \"approvals\": [\"deliver\"]}}, \"gates\": []}}, \"plan\": {{\"goal\": string, \"tasks\": [{{\"id\": \"t1\", \"title\": string, \"description\": string, \"role\": string, \"acceptanceCriteria\": [string], \"deps\": [string]}}]}}}}\n",
        verified.join(", "),
        body.max_tasks.map(|max| max.to_string()).unwrap_or_else(|| "4".into()),
    ));

    let request = agentos_core::model::ModelRequest {
        model,
        system: Some(
            "You design autonomous engineering teams and their execution plans. \
             You respond with valid JSON only."
                .to_owned(),
        ),
        messages: vec![agentos_core::Message::user_text(prompt)],
        tools: vec![],
        max_output_tokens: 4096,
        temperature: Some(0.3),
        effort: None,
    };
    let origin = state.request_origin();
    let raw = match collect_completion(provider.as_ref(), request, origin).await {
        Ok(raw) => raw,
        Err(error) => {
            let (status, detail) = crate::providers::classify_provider_error(&error);
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": {
                        "code": "planner_unavailable",
                        "message": format!("The planning model call failed ({status}): {detail}"),
                    }
                })),
            )
                .into_response();
        }
    };

    let mut issues: Vec<serde_json::Value> = Vec::new();
    let mut team_value: Option<serde_json::Value> = None;
    let mut plan_value: Option<serde_json::Value> = None;
    let mut rationale: Option<String> = None;

    if let Some(value) = extract_json_object(&raw) {
        rationale = value
            .get("rationale")
            .and_then(|r| r.as_str())
            .map(str::to_owned);
        let empty = serde_json::Value::Object(serde_json::Map::new());

        // Team: parse through the real config (name checks included).
        let team_source = value.get("team").unwrap_or(&empty);
        match serde_json::to_string(team_source)
            .map_err(|e| e.to_string())
            .and_then(|text| TeamConfig::parse(&text).map_err(|e| e.to_string()))
        {
            Ok(team) => {
                // Plan: structural validation against the drafted team.
                if let Some(plan_source) = value.get("plan") {
                    let mut plan_value_mut = plan_source.clone();
                    // Planner drift repair: a task role that obviously
                    // names a team role in other words ("builder" vs
                    // "developer") is normalized before validation —
                    // recorded, not silent.
                    let normalized = normalize_plan_roles(&mut plan_value_mut, &team);
                    for note in normalized {
                        issues.push(serde_json::json!({
                            "path": "plan.tasks",
                            "code": "role_normalized",
                            "message": note,
                            "severity": "warning",
                        }));
                    }
                    match serde_json::from_value::<WorkflowPlan>(plan_value_mut.clone()) {
                        Ok(plan) => {
                            for issue in plan.validate_issues(&team) {
                                issues.push(serde_json::json!({
                                    "path": format!("plan.{}", issue.path),
                                    "code": issue.code,
                                    "message": issue.message,
                                    "severity": "error",
                                }));
                            }
                            plan_value = Some(plan_value_mut);
                        }
                        Err(error) => issues.push(serde_json::json!({
                            "path": "plan",
                            "code": "plan_parse",
                            "message": format!("The drafted plan is not valid: {error}"),
                            "severity": "error",
                        })),
                    }
                }
                // Model readiness of every drafted model spec.
                let specs = collect_model_specs(&team);
                let readiness = crate::providers::model_readiness(
                    &state.provider_registry,
                    &state.providers_catalog,
                    &specs,
                )
                .await;
                for entry in &readiness {
                    if entry.status != "ready" {
                        issues.push(serde_json::json!({
                            "path": "team.models",
                            "code": "model_not_ready",
                            "message": entry.detail.clone().unwrap_or_else(|| format!("{} is not ready.", entry.spec)),
                            "severity": "error",
                        }));
                    }
                }
                team_value = Some(serde_json::to_value(&team).unwrap_or_else(|_| empty.clone()));
            }
            Err(error) => issues.push(serde_json::json!({
                "path": "team",
                "code": "team_parse",
                "message": format!("The drafted team is not valid: {error}"),
                "severity": "error",
            })),
        }
    } else {
        issues.push(serde_json::json!({
            "path": "proposal",
            "code": "proposal_missing",
            "message": "The model did not return a JSON proposal; adjust the mission or try again.",
            "severity": "error",
        }));
    }

    let ok = issues.is_empty() && team_value.is_some() && plan_value.is_some();
    Json(serde_json::json!({
        "ok": ok,
        "rationale": rationale,
        "team": team_value,
        "plan": plan_value,
        "raw": raw,
        "issues": issues,
    }))
    .into_response()
}

// ------------------------------------------------------------------ SSE

/// SSE delivery for workflow events (v0.11): the same reconnection story
/// the execution plane has had since brief §11 — durable replay from the
/// `Last-Event-ID` cursor, then tail the live bus with sequence dedupe.
/// Frames use the JSON-replay shape (`{"seq", "event"}`) so one client
/// parser covers both surfaces.
pub struct WorkflowSseSource {
    pub api: Arc<WorkflowApi>,
    pub workflow_id: WorkflowId,
    pub after_seq: u64,
}

impl WorkflowSseSource {
    /// Wires the stream task and returns the Axum SSE response body.
    pub fn into_sse(
        self,
        heartbeat: std::time::Duration,
    ) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
        let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(256);
        tokio::spawn(async move {
            let _ = stream_loop(&self, &tx).await;
        });
        Sse::new(ReceiverStream::new(rx)).keep_alive(KeepAlive::new().interval(heartbeat).text(""))
    }
}

/// Drives replay + live tail for one workflow stream.
async fn stream_loop(
    source: &WorkflowSseSource,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
) -> bool {
    let mut cursor = source.after_seq;

    // Subscribe before replaying: nothing after this point can be missed.
    let mut live = source.api.bus.subscribe();

    // Bootstrap: durable rows after the cursor, ordered by sequence.
    let all = match source.api.store.list_events(&source.workflow_id).await {
        Ok(all) => all,
        Err(message) => {
            tracing::error!(%message, workflow = %source.workflow_id.0, "workflow event replay failed");
            let body = serde_json::json!({
                "code": "event_store_error",
                "message": "replaying the durable event log failed; reconnect to retry",
                "workflowId": source.workflow_id.0,
            });
            return tx
                .send(Ok(Event::default().event("error").data(body.to_string())))
                .await
                .is_ok();
        }
    };
    let mut terminal_seen = false;
    for (seq, event) in all {
        if seq <= cursor {
            continue;
        }
        cursor = seq;
        if matches!(event, WorkflowEvent::WorkflowTerminal { .. }) {
            terminal_seen = true;
        }
        if send_frame(tx, seq, &event).await.is_err() {
            return false; // client gone
        }
    }
    if terminal_seen {
        return true;
    }

    // A workflow that is not running anywhere cannot produce live events;
    // the replay above is everything there is (restart-survivable, and
    // clients fall back to snapshot polling).
    let is_active = source
        .api
        .active
        .lock()
        .expect("active registry")
        .contains_key(&source.workflow_id);
    if !is_active {
        return true;
    }

    loop {
        let (seq, event) = match live.recv().await {
            Ok(frame) => frame,
            Err(broadcast::error::RecvError::Lagged(_skipped)) => {
                // Slow subscriber: re-bootstrap from the durable log so no
                // required event is lost, then continue tailing.
                let all = match source.api.store.list_events(&source.workflow_id).await {
                    Ok(all) => all,
                    Err(message) => {
                        tracing::error!(%message, workflow = %source.workflow_id.0, "workflow lag replay failed");
                        return false;
                    }
                };
                for (seq, event) in all {
                    if seq <= cursor {
                        continue;
                    }
                    cursor = seq;
                    if matches!(event, WorkflowEvent::WorkflowTerminal { .. }) {
                        terminal_seen = true;
                    }
                    if send_frame(tx, seq, &event).await.is_err() {
                        return false;
                    }
                }
                if terminal_seen {
                    return true;
                }
                continue;
            }
            Err(_closed) => return true, // bus dropped; nothing further
        };

        if seq <= cursor {
            continue; // duplicate from the overlap window
        }
        cursor = seq;
        if send_frame(tx, seq, &event).await.is_err() {
            return false;
        }
        if matches!(event, WorkflowEvent::WorkflowTerminal { .. }) {
            return true; // terminal event is the last frame of every stream
        }
    }
}

async fn send_frame(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    seq: u64,
    event: &WorkflowEvent,
) -> Result<(), mpsc::error::SendError<Result<Event, Infallible>>> {
    let payload = serde_json::json!({ "seq": seq, "event": event });
    tx.send(Ok(Event::default()
        .event("workflow-event")
        .id(seq.to_string())
        .data(
            serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into()),
        )))
    .await
}

/// `GET /api/v1/workflows/{id}/events/stream`
pub async fn workflow_events_stream(
    State(state): State<Arc<crate::state::ServerState>>,
    Path(id_text): Path<String>,
    headers: HeaderMap,
) -> Response {
    let id = WorkflowId(id_text);
    match state.workflows.store.get_workflow(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found(&id),
        Err(error) => return internal(&error.to_string()),
    }
    let after_seq = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let source = WorkflowSseSource {
        api: state.workflows.clone(),
        workflow_id: id,
        after_seq,
    };
    source
        .into_sse(state.settings.events.heartbeat)
        .into_response()
}
