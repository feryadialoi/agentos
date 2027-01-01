//! Route assembly: middleware stack, the primary `/api/v1` surface and
//! the legacy `/v1` compatibility surface (same services underneath).

use std::sync::{Arc, atomic::Ordering};

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use tower_http::cors::CorsLayer;

use agentos::SessionSummary;

use crate::api::{
    ApiError, CreateSessionRequest, DecisionRequest, HealthDto, MessageDto, ModelDto,
    PermissionDto, RunDto, RunStatus, StartExecutionRequest, StartRunRequest, ToolDto,
};
use crate::persist::{ExecutionRow, PermissionRow};
use crate::registry::{ExecutionEntry, TerminalSnapshot};
use crate::state::ServerState;

/// An authenticated (or explicitly local) principal.
///
/// The first release runs a single shared-token model (brief §15): all
/// token holders share one principal. Remote multi-user deployments need
/// an explicit ownership model and stay out of scope.
#[derive(Debug, Clone, Copy)]
pub struct Principal(&'static str);

impl Principal {
    pub fn text(&self) -> &'static str {
        self.0
    }
}

/// Builds the full application router.
pub fn router(state: Arc<ServerState>) -> Router {
    let auth = middleware::from_fn_with_state(state.clone(), auth_middleware);
    let timeout = middleware::from_fn_with_state(state.clone(), timeout_middleware);

    // Primary API surface: authentication applies to every route here.
    let api_v1 = Router::new()
        .route("/api/v1/sessions", post(create_session).get(list_sessions))
        .route(
            "/api/v1/sessions/{id}",
            get(session_detail).delete(delete_session),
        )
        .route("/api/v1/sessions/{id}/messages", get(session_messages))
        .route("/api/v1/sessions/{id}/executions", post(start_execution))
        .route("/api/v1/executions/{id}", get(execution_detail))
        .route("/api/v1/executions/{id}/cancel", post(execution_cancel))
        .route(
            "/api/v1/executions/{id}/permissions",
            get(execution_permissions),
        )
        .route(
            "/api/v1/executions/{id}/permissions/{permission_id}/decision",
            post(permission_decision),
        )
        .route("/api/v1/executions/{id}/events", get(execution_events))
        .route(
            "/api/v1/workflows",
            post(crate::workflows::start_workflow).get(crate::workflows::list_workflows),
        )
        .route(
            "/api/v1/workflows/{id}",
            get(crate::workflows::workflow_detail),
        )
        .route(
            "/api/v1/workflows/{id}/events",
            get(crate::workflows::workflow_events),
        )
        .route(
            "/api/v1/workflows/{id}/events/stream",
            get(crate::workflows::workflow_events_stream),
        )
        .route("/api/v1/mcp/servers", get(crate::mcp_status::list_servers))
        .route(
            "/api/v1/mcp/servers/{name}/verify",
            get(crate::mcp_status::verify_server),
        )
        .route(
            "/api/v1/mcp/servers/{name}/reconnect",
            post(crate::mcp_status::reconnect_server),
        )
        .route(
            "/api/v1/mcp/servers/{name}/toggle",
            post(crate::mcp_status::toggle_server),
        )
        .route(
            "/api/v1/mcp/servers/{name}/login",
            post(crate::mcp_status::login_server),
        )
        .route(
            "/api/v1/mcp/servers/{name}/callback",
            get(crate::mcp_status::oauth_callback),
        )
        .route("/api/v1/skills", get(crate::skills::list_skills))
        .route("/api/v1/skills/{name}", get(crate::skills::skill_detail))
        .route(
            "/api/v1/workflows/{id}/approvals/{fingerprint}",
            post(crate::workflows::workflow_approve),
        )
        .route(
            "/api/v1/workflows/{id}/cancel",
            post(crate::workflows::workflow_cancel),
        )
        .route("/api/v1/ws", get(websocket_upgrade))
        .route("/api/v1/models", get(models))
        .route(
            "/api/v1/providers",
            get(providers).post(crate::providers::upsert_provider),
        )
        .route(
            "/api/v1/providers/{name}",
            axum::routing::delete(crate::providers::remove_provider),
        )
        .route(
            "/api/v1/providers/{name}/verify",
            post(crate::providers::verify_provider_handler),
        )
        .route(
            "/api/v1/providers/{name}/models",
            get(crate::providers::provider_models),
        )
        .route(
            "/api/v1/models/registry",
            get(crate::providers::list_model_registry).put(crate::providers::upsert_model_entry),
        )
        .route(
            "/api/v1/models/defaults",
            get(crate::providers::get_model_defaults).put(crate::providers::put_model_defaults),
        )
        .route(
            "/api/v1/models/registry/{provider}/{model}",
            axum::routing::delete(crate::providers::remove_model_entry),
        )
        .route(
            "/api/v1/models/registry/{provider}/{model}/verify",
            post(crate::providers::verify_model_entry),
        )
        .route(
            "/api/v1/approvals",
            get(crate::workflows::list_pending_approvals),
        )
        .route(
            "/api/v1/workflows/validate",
            post(crate::workflows::validate_workflow),
        )
        .route(
            "/api/v1/workflows/propose",
            post(crate::workflows::propose_plan),
        )
        .route(
            "/api/v1/mission/propose",
            post(crate::workflows::propose_mission),
        )
        .route(
            "/api/v1/workspaces/validate",
            post(crate::workflows::validate_workspace),
        )
        .route("/api/v1/tools", get(tools))
        .route(
            "/api/v1/gateway/deliveries",
            get(crate::outbox::list_deliveries),
        )
        .route(
            "/api/v1/gateway/deliveries/{id}",
            axum::routing::delete(crate::outbox::delete_delivery),
        )
        .route(
            "/api/v1/gateway/deliveries/{id}/retry",
            post(crate::outbox::retry_delivery),
        )
        .route(
            "/api/v1/gateway/settings",
            get(crate::gateway_admin::get_settings),
        )
        .route(
            "/api/v1/gateway/health",
            get(crate::gateway_admin::get_health),
        )
        .route(
            "/api/v1/gateway/digest",
            get(crate::gateway_admin::get_digest),
        )
        .route(
            "/api/v1/gateway/test-message",
            post(crate::gateway_admin::send_test_message),
        )
        .route("/api/v1/audit", get(crate::gateway_admin::list_audit))
        .route("/api/v1/identity", get(crate::identity::get_identity))
        .route("/api/v1/identity/avatar", get(crate::identity::get_avatar))
        .route("/api/v1/mascot", get(crate::mascot::get_mascot))
        .route("/api/v1/openapi.json", get(openapi))
        .layer(auth.clone());

    // Legacy compatibility surface: old paths and old JSON shapes.
    let legacy = Router::new()
        .route(
            "/v1/sessions",
            post(legacy_create_session).get(list_sessions),
        )
        .route("/v1/sessions/{id}", get(legacy_session_detail))
        .route("/v1/sessions/{id}/runs", post(legacy_start_run))
        .route("/v1/runs/{id}", get(legacy_run_status))
        .route("/v1/runs/{id}/cancel", post(legacy_cancel_run))
        .route("/v1/runs/{id}/events", get(legacy_execution_events))
        .route("/v1/models", get(models))
        .route("/v1/tools", get(tools))
        .route("/v1/identity", get(crate::identity::get_identity_legacy))
        .route(
            "/v1/identity/avatar",
            get(crate::identity::get_avatar_legacy),
        )
        .route("/v1/health", get(health))
        .layer(auth.clone());

    // Metrics: protected by default; public is an explicit operator choice.
    let metrics_router = Router::new()
        .route("/api/v1/metrics", get(metrics))
        .route("/v1/metrics", get(metrics));
    let metrics_router = if state.settings.metrics_public {
        metrics_router
    } else {
        metrics_router.layer(auth.clone())
    };

    let health_router = Router::new()
        .route("/health/live", get(health_live))
        .route("/health/ready", get(health_ready));

    // The gateway endpoint bypasses bearer auth because Discord posts
    // to it directly; verification is signature-based, applied inside
    // the handler only when an adapter is configured.
    let gateway_router = Router::new().route(
        "/api/v1/gateway/discord/interactions",
        post(crate::gateway::discord_interactions),
    );

    Router::new()
        .merge(api_v1)
        .merge(legacy)
        .merge(metrics_router)
        .merge(gateway_router)
        .merge(health_router)
        // JSON timeouts; SSE/WS opt out inside the middleware.
        .layer(timeout)
        .layer(middleware::from_fn(request_id_handler))
        .layer(cors_layer(&state))
        .layer(DefaultBodyLimit::max(state.settings.body_limit_bytes))
        .with_state(state)
        .fallback(not_found)
}

/// Echoes (or mints) an `x-request-id`, stamps the response header, and
/// records HTTP metrics.
async fn request_id_handler(request: axum::extract::Request, next: Next) -> Response {
    let request_id = request
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_owned())
        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
    let started = std::time::Instant::now();
    let span = tracing::info_span!(
        "http",
        request_id = %request_id,
        method = %request.method(),
        path = %request.uri().path(),
    );
    let response = span.in_scope(|| next.run(request));
    let mut response = response.await;
    let status = response.status().as_u16();
    agentos_core::metrics::global().http_request(
        agentos_core::metrics::StatusClass::from_code(status),
        started.elapsed(),
    );
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

/// Principal of a request that carried the configured API key. Only the
/// owner has that key, so its runs count as the owner's.
pub(crate) const KEY_PRINCIPAL: &str = "bearer";

/// Authentication (brief §15): everything except the health endpoints and
/// CORS preflights requires a valid bearer token when one is configured.
async fn auth_middleware(
    State(state): State<Arc<ServerState>>,
    method: Method,
    path: axum::extract::MatchedPath,
    headers: HeaderMap,
    mut request: axum::extract::Request,
    next: Next,
) -> Response {
    let matched = path.as_str().to_owned();
    let public = matches!(
        matched.as_str(),
        "/health/live" | "/health/ready" | "/v1/health"
    ) || (matched.starts_with("/api/v1/mcp/servers/")
        && matched.ends_with("/callback"));
    // MCP OAuth callbacks arrive from the browser after the identity
    // provider's redirect: no bearer is carried, and the single-use
    // state+code check is the proof (matching the gateway webhook rule).
    if public || method == Method::OPTIONS {
        return next.run(request).await;
    }

    let principal = match (&state.settings.api_key, bearer(&headers)) {
        (Some(expected), Some(token)) if token == expected => Principal(KEY_PRINCIPAL),
        (Some(_), _) => return ApiError::unauthorized().into_response(),
        (None, _) => Principal("local"),
    };
    request.extensions_mut().insert(principal);
    next.run(request).await
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
}

/// Per-request timeout for JSON APIs; SSE and WebSocket are exempt.
async fn timeout_middleware(
    State(state): State<Arc<ServerState>>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let upgrade = request
        .headers()
        .get(axum::http::header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    let path = request.uri().path();
    if upgrade
        || path.ends_with("/events")
        || path.ends_with("/events/stream")
        || path == "/api/v1/ws"
    {
        // Long-lived streams carry their own liveness (heartbeats, pings).
        return next.run(request).await;
    }
    match tokio::time::timeout(state.settings.request_timeout, next.run(request)).await {
        Ok(response) => response,
        Err(_elapsed) => ApiError::request_timeout().into_response(),
    }
}

/// Explicit CORS: an empty allow-list is same-origin only. CORS is not
/// authentication (brief §15); it only relaxes browser same-origin reads.
fn cors_layer(state: &ServerState) -> CorsLayer {
    let mut layer = CorsLayer::new().allow_methods([
        Method::GET,
        Method::POST,
        Method::DELETE,
        Method::OPTIONS,
    ]);
    if !state.settings.cors_origins.is_empty() {
        let mut origins: Vec<HeaderValue> = Vec::new();
        for origin in &state.settings.cors_origins {
            if let Ok(value) = HeaderValue::from_str(origin) {
                origins.push(value);
            }
        }
        layer = layer.allow_origin(origins).allow_headers([
            axum::http::header::AUTHORIZATION,
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderName::from_static("idempotency-key"),
            axum::http::HeaderName::from_static("x-request-id"),
        ]);
    }
    layer
}

fn parse_id(value: &str) -> Result<uuid::Uuid, ApiError> {
    uuid::Uuid::parse_str(value).map_err(|_| ApiError::invalid_id(value))
}

async fn not_found() -> Response {
    ApiError::not_found("route", "unknown").into_response()
}

// ===== health + metrics =====

async fn health() -> Json<HealthDto> {
    Json(HealthDto {
        status: "ok".into(),
        version: crate::VERSION.into(),
    })
}

async fn health_live() -> Json<HealthDto> {
    Json(HealthDto {
        status: "ok".into(),
        version: crate::VERSION.into(),
    })
}

/// Readiness = accepting execution work. An unavailable model provider does
/// not flip readiness (brief §8.1), but an unavailable session store does:
/// no execution can start without it. The wait is bounded because the
/// store's own pool waits far longer than a health probe should.
async fn health_ready(State(state): State<Arc<ServerState>>) -> Response {
    let unavailable = |status: &str| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "status": status })),
        )
            .into_response()
    };
    if !state.ready() {
        return unavailable("shutting_down");
    }
    let probe = state.store.check_available();
    match tokio::time::timeout(std::time::Duration::from_secs(2), probe).await {
        Ok(Ok(())) => Json(HealthDto {
            status: "ok".into(),
            version: crate::VERSION.into(),
        })
        .into_response(),
        Ok(Err(error)) => {
            tracing::warn!(%error, "readiness: session store unavailable");
            unavailable("session_store_unavailable")
        }
        Err(_) => {
            tracing::warn!("readiness: session store did not answer within 2s");
            unavailable("session_store_unavailable")
        }
    }
}

/// Renders the global counters plus the four live gauges, sampled from
/// the supervisor registry and the WS connection gauge. The samples are
/// stored in the core registry first so `snapshot()` sees the same values
/// the scrape exposes (label-free; ids never appear, brief §16).
pub fn render_prometheus_with_gauges(
    active: u64,
    queued: u64,
    subscribers: u64,
    ws_connections: u64,
) -> String {
    let metrics = agentos_core::metrics::global();
    metrics.set_gauge(agentos_core::metrics::Gauge::ExecutionsActive, active);
    metrics.set_gauge(agentos_core::metrics::Gauge::ExecutionsQueued, queued);
    metrics.set_gauge(
        agentos_core::metrics::Gauge::EventSubscribersActive,
        subscribers,
    );
    metrics.set_gauge(agentos_core::metrics::Gauge::WsConnections, ws_connections);
    metrics.render_prometheus()
}

async fn metrics(State(state): State<Arc<ServerState>>) -> Response {
    let (active, queued) = state.supervisor.registry.counts().await;
    let subscribers = state.supervisor.registry.subscribers().await;
    let text = render_prometheus_with_gauges(
        active,
        queued,
        subscribers,
        state.ws_connections.load(Ordering::Relaxed),
    );
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
        .into_response()
}

// ===== execution views (single rendering source for both surfaces) =====

/// Projection of an execution for API rendering, from either the live
/// registry or the durable store.
struct ExecutionView {
    id: String,
    session_id: String,
    status: RunStatus,
    model: Option<String>,
    created_ms: u64,
    started_ms: Option<u64>,
    finished_ms: Option<u64>,
    turns: Option<u32>,
    tool_calls: Option<u32>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    text: Option<String>,
    error_class: Option<String>,
    error_message: Option<String>,
    cancel_reason: Option<String>,
}

async fn view_of_entry(entry: &Arc<ExecutionEntry>) -> ExecutionView {
    let live = entry.status_async().await;
    let snapshot: Option<TerminalSnapshot> = entry.terminal_snapshot.lock().await.clone();
    let (turns, tool_calls, input_tokens, output_tokens) = snapshot
        .as_ref()
        .map(|s| {
            (
                Some(s.turns),
                Some(s.tool_calls),
                Some(s.input_tokens),
                Some(s.output_tokens),
            )
        })
        .unwrap_or((None, None, None, None));
    let error = snapshot
        .as_ref()
        .map(|s| {
            (
                s.error_class.clone(),
                s.error_message.clone(),
                s.cancel_reason.clone(),
            )
        })
        .unwrap_or((None, None, None));
    ExecutionView {
        id: entry.spec.id.clone(),
        session_id: entry.spec.session_id.clone(),
        status: live.status,
        model: Some(entry.spec.model.clone()),
        created_ms: entry.spec.created_ms,
        started_ms: live.started_at_ms,
        finished_ms: snapshot.as_ref().map(|s| s.finished_ms),
        turns,
        tool_calls,
        input_tokens,
        output_tokens,
        text: snapshot
            .as_ref()
            .filter(|s| !s.final_text.is_empty())
            .map(|s| s.final_text.clone()),
        error_class: error.0,
        error_message: error.1,
        cancel_reason: error.2,
    }
}

fn view_of_row(row: &ExecutionRow) -> ExecutionView {
    ExecutionView {
        id: row.id.clone(),
        session_id: row.session_id.clone(),
        status: row.status,
        model: row.model.clone(),
        created_ms: row.created_ms,
        started_ms: row.started_ms,
        finished_ms: row.finished_ms,
        turns: row.turns,
        tool_calls: row.tool_calls,
        input_tokens: row.input_tokens,
        output_tokens: row.output_tokens,
        text: None,
        error_class: row.error_class.clone(),
        error_message: row.error_message.clone(),
        cancel_reason: row.cancel_reason.clone(),
    }
}

/// Execution failure classification for API consumers: a stable
/// machine code, a human message that names the *outcome* rather than
/// leaking internal prefixes, the raw diagnostic as `detail`, and a
/// `retryable` hint the client can act on. History rows recorded by
/// older builds map at read time, so the shape is uniform across the
/// durable log.
fn execution_error_payload(
    error_class: Option<&str>,
    detail: Option<&str>,
) -> Option<serde_json::Value> {
    let (code, message, retryable) = match error_class? {
        "provider" => (
            "provider.protocol_error",
            "the model gateway returned an unusable response; retry the run",
            true,
        ),
        "max_turns" => (
            "execution.max_turns_exceeded",
            "the run hit its turn limit before finishing",
            true,
        ),
        "stuck" => (
            "execution.stuck",
            "the run repeated the same call without progress and was stopped",
            false,
        ),
        "context_overflow" => (
            "execution.context_overflow",
            "the conversation exceeded the model's context budget; shorten the input",
            false,
        ),
        "max_output_tokens" => (
            "execution.max_output_tokens",
            "the run hit the output token cap before finishing",
            true,
        ),
        "cancelled" => ("execution.cancelled", "the run was cancelled", false),
        "internal" => (
            "service.internal_error",
            "an internal error interrupted the run; retry it",
            true,
        ),
        "interrupted_by_restart" => (
            "service.interrupted_by_restart",
            "the run was interrupted by a server restart",
            true,
        ),
        _ => (
            "service.unclassified_error",
            "the run failed without a known classification",
            false,
        ),
    };
    Some(serde_json::json!({
        "code": code,
        "message": message,
        "detail": detail,
        "retryable": retryable,
    }))
}

/// `/api/v1` rendering (camelCase JSON per brief §8 examples).
fn render_new_api(view: &ExecutionView) -> serde_json::Value {
    serde_json::json!({
        "executionId": view.id,
        "sessionId": view.session_id,
        "status": view.status,
        "model": view.model,
        "createdAtMs": view.created_ms,
        "startedAtMs": view.started_ms,
        "finishedAtMs": view.finished_ms,
        "turns": view.turns,
        "toolCalls": view.tool_calls,
        "inputTokens": view.input_tokens,
        "outputTokens": view.output_tokens,
        "finalText": view.text,
        "errorClass": view.error_class,
        "error": execution_error_payload(
            view.error_class.as_deref(),
            view.error_message.as_deref(),
        ),
        "cancelReason": view.cancel_reason,
        "eventsUrl": format!("/api/v1/executions/{}/events", view.id),
    })
}

/// `/v1` rendering (legacy snake_case DTO, unchanged contract).
fn render_legacy(view: &ExecutionView) -> RunDto {
    RunDto {
        id: view.id.clone(),
        session_id: view.session_id.clone(),
        status: view.status,
        model: view.model.clone(),
        created_at_ms: view.created_ms,
        started_at_ms: view.started_ms,
        finished_at_ms: view.finished_ms,
        turns: view.turns,
        tool_calls: view.tool_calls,
        input_tokens: view.input_tokens,
        output_tokens: view.output_tokens,
        text: view.text.clone(),
        error_class: view.error_class.clone(),
        error: view.error_message.clone(),
    }
}

/// Resolves an execution: the live registry first (fresh lifecycle state),
/// then the durable store (terminal history, restart recovery).
async fn resolve_execution(state: &Arc<ServerState>, id: &str) -> Result<ExecutionView, ApiError> {
    if uuid::Uuid::parse_str(id).is_err() {
        return Err(ApiError::invalid_id(id));
    }
    if let Some(entry) = state.supervisor.registry.get(id).await {
        return Ok(view_of_entry(&entry).await);
    }
    match state.executions.get_execution(id).await {
        Ok(Some(row)) => Ok(view_of_row(&row)),
        Ok(None) => Err(ApiError::not_found("execution", id)),
        Err(message) => Err(ApiError::internal(message)),
    }
}

// ===== sessions =====

async fn create_session(
    State(state): State<Arc<ServerState>>,
    Json(request): Json<CreateSessionRequest>,
) -> Response {
    if let Some(specified) = &request.model {
        let configured = state.agent.model();
        if specified != configured {
            return ApiError::unsupported_model(specified, configured).into_response();
        }
    }
    if let Some(directory) = &request.working_directory {
        if let Err(error) = validate_working_directory(&state, directory) {
            return error.into_response();
        }
    }
    let title = request.title.unwrap_or_else(|| "session".into());
    match state.store.create_session(&title).await {
        Ok(session) => match state.store.get_session(session).await {
            Ok(summary) => Json(new_session_json(&summary)).into_response(),
            Err(e) => ApiError::internal(e.to_string()).into_response(),
        },
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

/// Working directories must resolve inside the deployment workspace root
/// (canonical containment; traversal and symlink escapes are rejected).
fn validate_working_directory(state: &Arc<ServerState>, requested: &str) -> Result<(), ApiError> {
    let root = state.agent.workspace();
    let root_canonical = std::fs::canonicalize(root)
        .map_err(|_| ApiError::internal("workspace root is unavailable".into()))?;
    let requested_path = std::path::Path::new(requested);
    let candidate = if requested_path.is_absolute() {
        std::path::PathBuf::from(requested)
    } else {
        root_canonical.join(requested_path)
    };
    let resolved = std::fs::canonicalize(&candidate)
        .map_err(|_| ApiError::workspace_mismatch(requested, root_canonical.display()))?;
    if resolved != root_canonical {
        return Err(ApiError::workspace_mismatch(
            requested,
            root_canonical.display(),
        ));
    }
    Ok(())
}

async fn list_sessions(State(state): State<Arc<ServerState>>) -> Response {
    match state.store.list_sessions().await {
        Ok(sessions) => {
            Json(sessions.iter().map(new_session_json).collect::<Vec<_>>()).into_response()
        }
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

/// `/api/v1` session JSON (camelCase; matches brief §8.2's illustrative
/// example modulo the documented epoch-milliseconds timestamps).
fn new_session_json(summary: &SessionSummary) -> serde_json::Value {
    serde_json::json!({
        "id": summary.id.to_string(),
        "title": summary.title,
        "createdAtMs": summary.created_at_ms,
        "updatedAtMs": summary.updated_at_ms,
        "messageCount": summary.message_count,
    })
}

async fn session_detail(State(state): State<Arc<ServerState>>, Path(id): Path<String>) -> Response {
    let Ok(uuid) = parse_id(&id) else {
        return ApiError::invalid_id(&id).into_response();
    };
    let session = agentos::SessionId::from_uuid(uuid);
    match state.store.get_session(session).await {
        Ok(summary) => Json(new_session_json(&summary)).into_response(),
        Err(agentos::SessionError::NotFound(_)) => {
            ApiError::not_found("session", &id).into_response()
        }
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

async fn delete_session(State(state): State<Arc<ServerState>>, Path(id): Path<String>) -> Response {
    let Ok(uuid) = parse_id(&id) else {
        return ApiError::invalid_id(&id).into_response();
    };
    let session = agentos::SessionId::from_uuid(uuid);
    // Serialize against in-flight submissions: without this, a concurrent
    // submit could pass its session-busy check (not serialized with this
    // handler before) and complete after the session was deleted.
    let _submission_guard = state.supervisor.submit_serialization().await;
    if !state
        .supervisor
        .registry
        .active_for_session(&id)
        .await
        .is_empty()
    {
        return ApiError::session_busy(&id).into_response();
    }
    state.supervisor.registry.drop_session_entries(&id).await;
    state.supervisor.broker.clear_session(&id).await;
    match state.store.delete_session(session).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(agentos::SessionError::NotFound(_)) => {
            ApiError::not_found("session", &id).into_response()
        }
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

async fn session_messages(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Response {
    let Ok(uuid) = parse_id(&id) else {
        return ApiError::invalid_id(&id).into_response();
    };
    let session = agentos::SessionId::from_uuid(uuid);
    match state.store.get_session(session).await {
        Ok(summary) => match state.store.load_messages(session).await {
            Ok(messages) => {
                let dtos: Vec<MessageDto> = messages
                    .into_iter()
                    .map(|message| MessageDto {
                        role: message.role.as_str().to_owned(),
                        text: message.text(),
                    })
                    .collect();
                Json(serde_json::json!({
                    "session": new_session_json(&summary),
                    "sessionId": summary.id.to_string(),
                    "messages": dtos,
                }))
                .into_response()
            }
            Err(e) => ApiError::internal(e.to_string()).into_response(),
        },
        Err(agentos::SessionError::NotFound(_)) => {
            ApiError::not_found("session", &id).into_response()
        }
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

// ===== executions =====

async fn start_execution(
    State(state): State<Arc<ServerState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<StartExecutionRequest>,
) -> Response {
    if request.input.kind != "text" {
        return ApiError::bad_request("input.type must be \"text\"").into_response();
    }
    if request.input.content.trim().is_empty() {
        return ApiError::bad_request("input.content must not be empty").into_response();
    }
    let Ok(uuid) = parse_id(&id) else {
        return ApiError::invalid_id(&id).into_response();
    };
    let session = agentos::SessionId::from_uuid(uuid);

    // Unknown sessions 404 before anything is created.
    match state.store.get_session(session).await {
        Ok(_) => {}
        Err(agentos::SessionError::NotFound(_)) => {
            return ApiError::not_found("session", &id).into_response();
        }
        Err(e) => return ApiError::internal(e.to_string()).into_response(),
    }

    let idempotency_key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_owned());
    // Deterministic fingerprint of the canonical typed request body.
    let body_hash = body_fingerprint(&serde_json::to_vec(&request).unwrap_or_default());

    match state
        .supervisor
        .submit(
            id.clone(),
            request.input.content,
            None, // the deployment's configured agent serves every session
            None,
            principal.text(),
            idempotency_key,
            &body_hash,
        )
        .await
    {
        Ok(submission) => {
            let (execution_id, session_id, status_text_value) = match &submission {
                crate::supervisor::Submission::Created(entry) => (
                    entry.spec.id.clone(),
                    entry.spec.session_id.clone(),
                    "queued".to_owned(),
                ),
                crate::supervisor::Submission::Replayed(entry) => {
                    let view = view_of_entry(entry).await;
                    (
                        view.id,
                        view.session_id,
                        crate::persist::status_text(view.status).to_owned(),
                    )
                }
                crate::supervisor::Submission::ReplayedRecorded(row) => (
                    row.id.clone(),
                    row.session_id.clone(),
                    crate::persist::status_text(row.status).to_owned(),
                ),
            };
            let location = format!("/api/v1/executions/{execution_id}");
            let mut response = (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "executionId": execution_id,
                    "sessionId": session_id,
                    "status": status_text_value,
                    "eventsUrl": format!("/api/v1/executions/{execution_id}/events"),
                })),
            )
                .into_response();
            response.headers_mut().insert(
                axum::http::header::LOCATION,
                HeaderValue::from_str(&location).unwrap_or(HeaderValue::from_static("/")),
            );
            response
        }
        Err(error) => error.into_response(),
    }
}

/// Deterministic fingerprint over the canonical serialization bytes:
/// full SHA-256 hex (64 chars). Idempotency only ever compares hashes, so
/// a digest-format change is invisible to clients — but a full 256-bit
/// digest removes the collision risk the old 64-bit `DefaultHasher`
/// carried (a hash collision would replay the wrong execution).
fn body_fingerprint(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

async fn execution_detail(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Response {
    match resolve_execution(&state, &id).await {
        Ok(view) => Json(render_new_api(&view)).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn execution_cancel(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Response {
    if uuid::Uuid::parse_str(&id).is_err() {
        return ApiError::invalid_id(&id).into_response();
    }
    match state.supervisor.cancel(&id).await {
        Ok(status) => Json(serde_json::json!({
            "executionId": id,
            "status": crate::persist::status_text(status),
        }))
        .into_response(),
        Err(error) => error.into_response(),
    }
}

// ===== events (SSE) + permissions =====

async fn execution_events(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match event_stream_source(&state, &id, &headers, true).await {
        Ok(source) => source
            .into_sse(state.settings.events.heartbeat)
            .into_response(),
        Err(error) => error.into_response(),
    }
}

async fn legacy_execution_events(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match event_stream_source(&state, &id, &headers, false).await {
        Ok(source) => source
            .into_sse(state.settings.events.heartbeat)
            .into_response(),
        Err(error) => error.into_response(),
    }
}

async fn event_stream_source(
    state: &Arc<ServerState>,
    id: &str,
    headers: &HeaderMap,
    new_api: bool,
) -> Result<crate::sse::SseSource, ApiError> {
    if uuid::Uuid::parse_str(id).is_err() {
        return Err(ApiError::invalid_id(id));
    }
    let after_seq = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let entry = state.supervisor.registry.get(id).await;
    let record = match &entry {
        Some(entry) => ExecutionRow {
            id: entry.spec.id.clone(),
            session_id: entry.spec.session_id.clone(),
            status: entry.status_async().await.status,
            model: Some(entry.spec.model.clone()),
            input_text: entry.spec.input_text.clone(),
            error_class: None,
            error_message: None,
            cancel_reason: None,
            created_ms: entry.spec.created_ms,
            started_ms: None,
            finished_ms: None,
            turns: None,
            tool_calls: None,
            input_tokens: None,
            output_tokens: None,
            working_directory: None,
        },
        None => match state.executions.get_execution(id).await {
            Ok(Some(row)) => row,
            Ok(None) => return Err(ApiError::not_found("execution", id)),
            Err(message) => return Err(ApiError::internal(message)),
        },
    };
    Ok(crate::sse::SseSource {
        store: state.executions.clone(),
        entry,
        record,
        after_seq,
        new_api,
    })
}

async fn execution_permissions(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Response {
    if uuid::Uuid::parse_str(&id).is_err() {
        return ApiError::invalid_id(&id).into_response();
    }
    let exists = state.executions.get_execution(&id).await;
    let rows = state.executions.list_permissions(&id).await;
    match rows {
        Ok(rows) => match exists {
            Ok(None) => ApiError::not_found("execution", &id).into_response(),
            Ok(Some(_)) => Json(serde_json::json!({
                "executionId": id,
                "permissions": rows.iter().map(permission_json).collect::<Vec<_>>(),
            }))
            .into_response(),
            Err(message) => ApiError::internal(message).into_response(),
        },
        Err(message) => ApiError::internal(message).into_response(),
    }
}

fn permission_json(row: &PermissionRow) -> PermissionDto {
    PermissionDto {
        id: row.id.clone(),
        execution_id: row.execution_id.clone(),
        session_id: row.session_id.clone(),
        tool: row.tool.clone(),
        input: serde_json::from_str(&row.input_json).unwrap_or(serde_json::Value::Null),
        side_effect: row.side_effect.clone(),
        state: row.state.clone(),
        created_at_ms: row.created_ms,
        decided_at_ms: row.decided_ms,
    }
}

async fn permission_decision(
    State(state): State<Arc<ServerState>>,
    Path((id, permission_id)): Path<(String, String)>,
    Json(request): Json<DecisionRequest>,
) -> Response {
    if uuid::Uuid::parse_str(&id).is_err() {
        return ApiError::invalid_id(&id).into_response();
    }
    let Some(decision) = crate::broker::Decision::parse(&request.decision) else {
        return ApiError::bad_request("decision must be one of allow_once, allow_session, deny")
            .into_response();
    };
    match state.broker.decide(&id, &permission_id, decision).await {
        Ok(outcome) => Json(serde_json::json!({
            "executionId": id,
            "permissionId": permission_id,
            "outcome": outcome.as_text(),
        }))
        .into_response(),
        Err(error) => error.into_response(),
    }
}

// ===== models / providers / tools / docs =====

/// Configured model metadata; provider credentials never leave the server.
async fn models(State(state): State<Arc<ServerState>>) -> Response {
    let spec = state.agent.model().to_owned();
    let provider = spec
        .split_once('/')
        .map(|(instance, _)| instance.to_owned())
        .unwrap_or_else(|| "default".into());
    Json(vec![ModelDto {
        provider,
        model: spec,
    }])
    .into_response()
}

async fn providers(State(state): State<Arc<ServerState>>) -> Response {
    // v0.12: the registry is the provider surface — config-file instances
    // seeded at startup plus web-managed ones, masked credentials only.
    Json(state.provider_registry.provider_infos()).into_response()
}

/// Metadata only; invocation stays inside the agent runtime's own
/// authorization and permission policies (brief §8.5).
async fn tools(State(state): State<Arc<ServerState>>) -> Response {
    let definitions = state.agent.tool_definitions();
    Json(
        definitions
            .iter()
            .map(|definition| ToolDto {
                name: definition.name.clone(),
                description: definition.description.clone(),
            })
            .collect::<Vec<_>>(),
    )
    .into_response()
}

/// Hand-authored OpenAPI 3.1 document (repo docs/api/openapi.json; a test
/// guards its shape so it does not drift silently).
#[doc(hidden)]
pub fn openapi_json() -> &'static str {
    include_str!("../../../docs/api/openapi.json")
}

async fn openapi() -> Response {
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "application/openapi+json; charset=utf-8",
        )],
        openapi_json(),
    )
        .into_response()
}

// ===== websocket =====

/// Auth applies via the api_v1 layer; origin checks live here.
async fn websocket_upgrade(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    // Browser-origin policy: a configured allow-list is enforced; with no
    // allow-list, origin-bearing (browser) clients are refused because
    // the deployment is not meant for browser use.
    if let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        let allowed = state
            .settings
            .cors_origins
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(origin));
        if !allowed {
            return ApiError::bad_request("websocket origin not allowed").into_response();
        }
    }
    let registry = state.supervisor.registry.clone();
    let executions = state.executions.clone();
    let broker = state.broker.clone();
    let connections = state.ws_connections.clone();
    let heartbeat = state.settings.events.heartbeat;
    ws.on_upgrade(move |socket| async move {
        connections.fetch_add(1, Ordering::Relaxed);
        crate::websocket::serve_socket(socket, registry, executions, broker, heartbeat).await;
        connections.fetch_sub(1, Ordering::Relaxed);
    })
}

// ===== legacy-specific handlers =====

async fn legacy_create_session(
    State(state): State<Arc<ServerState>>,
    Json(request): Json<CreateSessionRequest>,
) -> Response {
    let title = request.title.unwrap_or_else(|| "session".into());
    match state.store.create_session(&title).await {
        Ok(session) => match state.store.get_session(session).await {
            Ok(summary) => Json(legacy_session_json(&summary)).into_response(),
            Err(e) => ApiError::internal(e.to_string()).into_response(),
        },
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

async fn legacy_session_detail(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Response {
    let Ok(uuid) = parse_id(&id) else {
        return ApiError::invalid_id(&id).into_response();
    };
    let session = agentos::SessionId::from_uuid(uuid);
    match state.store.get_session(session).await {
        Ok(summary) => match state.store.load_messages(session).await {
            Ok(messages) => {
                let dtos: Vec<MessageDto> = messages
                    .into_iter()
                    .map(|message| MessageDto {
                        role: message.role.as_str().to_owned(),
                        text: message.text(),
                    })
                    .collect();
                Json(serde_json::json!({
                    "session": legacy_session_json(&summary),
                    "messages": dtos,
                }))
                .into_response()
            }
            Err(e) => ApiError::internal(e.to_string()).into_response(),
        },
        Err(agentos::SessionError::NotFound(_)) => {
            ApiError::not_found("session", &id).into_response()
        }
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

async fn legacy_start_run(
    State(state): State<Arc<ServerState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    Json(request): Json<StartRunRequest>,
) -> Response {
    if request.prompt.trim().is_empty() {
        return ApiError::bad_request("prompt must not be empty").into_response();
    }
    let Ok(uuid) = parse_id(&id) else {
        return ApiError::invalid_id(&id).into_response();
    };
    let session = agentos::SessionId::from_uuid(uuid);
    match state.store.get_session(session).await {
        Ok(_) => {}
        Err(agentos::SessionError::NotFound(_)) => {
            return ApiError::not_found("session", &id).into_response();
        }
        Err(e) => return ApiError::internal(e.to_string()).into_response(),
    }
    let body_hash = body_fingerprint(format!("legacy:{id}:{}", request.prompt).as_bytes());
    match state
        .supervisor
        .submit(
            id.clone(),
            request.prompt,
            None,
            None,
            principal.text(),
            None,
            &body_hash,
        )
        .await
    {
        Ok(submission) => {
            let view = match &submission {
                crate::supervisor::Submission::Created(entry) => view_of_entry(entry).await,
                crate::supervisor::Submission::Replayed(entry) => view_of_entry(entry).await,
                crate::supervisor::Submission::ReplayedRecorded(row) => view_of_row(row),
            };
            Json(serde_json::to_value(render_legacy(&view)).expect("run DTO serializes"))
                .into_response()
        }
        Err(error) => error.into_response(),
    }
}

async fn legacy_run_status(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Response {
    match resolve_execution(&state, &id).await {
        Ok(view) => Json(serde_json::to_value(render_legacy(&view)).expect("run DTO serializes"))
            .into_response(),
        Err(error) => error.into_response(),
    }
}

async fn legacy_cancel_run(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Response {
    if uuid::Uuid::parse_str(&id).is_err() {
        return ApiError::invalid_id(&id).into_response();
    }
    match state.supervisor.cancel(&id).await {
        Ok(_) => StatusCode::ACCEPTED.into_response(),
        Err(error) => error.into_response(),
    }
}

/// Legacy session DTO (snake_case keys, unchanged contract).
fn legacy_session_json(summary: &SessionSummary) -> serde_json::Value {
    serde_json::json!({
        "id": summary.id.to_string(),
        "title": summary.title,
        "created_at_ms": summary.created_at_ms,
        "updated_at_ms": summary.updated_at_ms,
        "message_count": summary.message_count,
    })
}

#[cfg(test)]
mod tests {
    use super::{body_fingerprint, execution_error_payload};

    #[test]
    fn body_fingerprint_is_full_sha256_hex() {
        // Known digest pins the algorithm (was a 16-char DefaultHasher
        // digest; a collision could replay the wrong execution).
        assert_eq!(
            body_fingerprint(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(body_fingerprint(b"hello"), body_fingerprint(b"hello"));
        assert_ne!(body_fingerprint(b"hello"), body_fingerprint(b"hellp"));
        let fingerprint = body_fingerprint(b"");
        assert_eq!(fingerprint.len(), 64);
        assert!(
            fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }

    #[test]
    fn successful_runs_render_no_error_key() {
        assert!(execution_error_payload(None, None).is_none());
    }

    #[test]
    fn provider_class_maps_to_retryable_protocol_code() {
        // The exact shape of the historical row that motivated the
        // change: a raw internal prefix chain in `error_message`.
        let err = execution_error_payload(
            Some("provider"),
            Some(
                "provider error: protocol error: \
                 malformed tool input JSON (expected value at line 1 column 1)",
            ),
        )
        .unwrap();
        assert_eq!(err["code"], "provider.protocol_error");
        assert_eq!(err["retryable"], true);
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .starts_with("the model gateway")
        );
        // Detail preserves the raw diagnostic verbatim.
        assert!(
            err["detail"]
                .as_str()
                .unwrap()
                .contains("malformed tool input JSON")
        );
    }

    #[test]
    fn internal_and_restart_classes_are_retryable_service_errors() {
        for class in ["internal", "interrupted_by_restart"] {
            let err = execution_error_payload(Some(class), Some("x")).unwrap();
            assert_eq!(err["retryable"], true, "{class}");
            assert!(err["code"].as_str().unwrap().starts_with("service."));
        }
    }

    #[test]
    fn non_retryable_classes_are_flagged() {
        for class in ["context_overflow", "cancelled"] {
            let err = execution_error_payload(Some(class), Some("x")).unwrap();
            assert_eq!(err["retryable"], false, "{class}");
        }
    }

    #[test]
    fn unknown_class_falls_back_without_panicking() {
        let err = execution_error_payload(Some("bogus_class"), None).unwrap();
        assert_eq!(err["code"], "service.unclassified_error");
        assert!(err["detail"].is_null());
    }
}
