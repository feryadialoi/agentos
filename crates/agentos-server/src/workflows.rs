//! Workflow API (v0.10 §5): autonomous team workflows through the
//! headless server — start, observe (durable ordered event log),
//! snapshot, approve, and cancel. Observability is served from the
//! durable [`WorkflowStore`], so restarts and replays keep an auditable
//! total order (ADR 0033). Human approvals resolve over HTTP through
//! `PollingApprovals` (§3G).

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
    /// Configured provider instances handed to every started engine so
    /// role-agent model specs (`<instance>/<model>`) resolve against the
    /// operator's gateways.
    pub providers: Vec<(String, Arc<dyn agentos_core::provider::Provider>)>,
}

impl std::fmt::Debug for WorkflowApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowApi").finish_non_exhaustive()
    }
}

impl WorkflowApi {
    /// In-memory workflow API (embedded mode, non-sqlite stores).
    pub fn memory() -> Arc<Self> {
        Arc::new(Self {
            store: Arc::new(MemoryWorkflowStore::new()),
            bus: WorkflowEventBus::new(),
            active: std::sync::Mutex::new(HashMap::new()),
            finished: std::sync::Mutex::new(HashMap::new()),
            providers: Vec::new(),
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
        let mut config = EngineConfig::new(
            workspace.unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
        );
        config.approvals = Arc::new(PollingApprovals {
            store: self.store.clone(),
            poll: std::time::Duration::from_secs(2),
        });
        // Role agents resolve model specs (`<instance>/<model>`) against
        // the same configured provider instances the operator's own
        // agent uses; without these, only first-party providers exist.
        config.named_providers = self.providers.clone();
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
    /// polling handler picks it up within seconds.
    pub async fn decide(
        &self,
        id: &WorkflowId,
        fingerprint: &str,
        approved: bool,
    ) -> Result<serde_json::Value, Response> {
        let request = self
            .store
            .get_approval(id, fingerprint)
            .await
            .map_err(|error| internal(&error.to_string()))?
            .ok_or_else(|| not_found(id))?;
        let decision = ApprovalDecision {
            approved,
            authority: "operator-over-http".into(),
            at_ms: agentos_team::now_ms(),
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
    let text = match value {
        serde_json::Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    TeamConfig::parse(&text).map_err(|error| Box::new(bad_request(&error.to_string())))
}

fn bad_request(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": message })),
    )
        .into_response()
}

fn not_found(id: &WorkflowId) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "error": format!("workflow {id} not found") })),
    )
        .into_response()
}

fn internal(message: &str) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({ "error": message })),
    )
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
}

pub async fn workflow_approve(
    State(state): State<Arc<crate::state::ServerState>>,
    Path((id_text, fingerprint)): Path<(String, String)>,
    Json(body): Json<ApproveBody>,
) -> Response {
    let id = WorkflowId(id_text);
    match state
        .workflows
        .decide(&id, &fingerprint, body.approved)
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
