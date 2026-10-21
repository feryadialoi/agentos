//! Route handlers for the `/v1` API.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};

use agentos::SessionId;

use crate::api::{
    ApiError, CreateSessionRequest, HealthDto, MessageDto, ModelDto, RunDto, RunStatus, SessionDto,
    StartRunRequest, ToolDto,
};
use crate::state::ServerState;

/// Builds the API router with shared state.
pub fn router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/metrics", get(metrics))
        .route("/v1/models", get(models))
        .route("/v1/tools", get(tools))
        .route("/v1/sessions", post(create_session).get(list_sessions))
        .route("/v1/sessions/{id}", get(session_detail))
        .route("/v1/sessions/{id}/runs", post(start_run))
        .route("/v1/runs/{id}", get(run_status))
        .route("/v1/runs/{id}/cancel", post(cancel_run))
        .route("/v1/runs/{id}/events", get(run_events))
        .with_state(state)
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
}

/// Shared auth guard; returns `Err(response)` on failure.
async fn authorized(state: &Arc<ServerState>, headers: &HeaderMap) -> Result<(), ApiError> {
    if state.authorize(bearer(headers)) {
        Ok(())
    } else {
        Err(ApiError::unauthorized())
    }
}

fn parse_id(value: &str) -> Result<uuid::Uuid, ApiError> {
    uuid::Uuid::parse_str(value).map_err(|_| ApiError::invalid_id(value))
}

async fn health(State(_state): State<Arc<ServerState>>) -> Json<HealthDto> {
    Json(HealthDto {
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    })
}

/// Prometheus text exposition of the process-wide runtime counters.
/// Like `/v1/health`, this needs no bearer token (observability is not
/// authoritative state).
async fn metrics(State(_state): State<Arc<ServerState>>) -> Response {
    (
        axum::http::StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        agentos_core::metrics::global().render_prometheus(),
    )
        .into_response()
}

async fn models(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(e) = authorized(&state, &headers).await {
        return e.into_response();
    }
    let agent = state.agent();
    Json(vec![ModelDto {
        provider: "anthropic".into(),
        model: agent.model().to_owned(),
    }])
    .into_response()
}

async fn tools(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(e) = authorized(&state, &headers).await {
        return e.into_response();
    }
    let definitions = state.agent().tool_definitions();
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

async fn create_session(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(request): Json<CreateSessionRequest>,
) -> Response {
    if let Err(e) = authorized(&state, &headers).await {
        return e.into_response();
    }
    let title = request.title.unwrap_or_else(|| "session".into());
    match state.store().create_session(&title).await {
        Ok(session) => match state.store().get_session(session).await {
            Ok(summary) => Json(SessionDto::from(summary)).into_response(),
            Err(e) => ApiError::internal(e.to_string()).into_response(),
        },
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

async fn list_sessions(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(e) = authorized(&state, &headers).await {
        return e.into_response();
    }
    match state.store().list_sessions().await {
        Ok(sessions) => Json(
            sessions
                .into_iter()
                .map(SessionDto::from)
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

async fn session_detail(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(e) = authorized(&state, &headers).await {
        return e.into_response();
    }
    let Ok(uuid) = parse_id(&id) else {
        return ApiError::invalid_id(&id).into_response();
    };
    let session = SessionId::from_uuid(uuid);
    let store = state.store();
    match store.get_session(session).await {
        Ok(summary) => {
            let messages = match store.load_messages(session).await {
                Ok(messages) => messages,
                Err(e) => return ApiError::internal(e.to_string()).into_response(),
            };
            let body = serde_json::json!({
                "session": SessionDto::from(summary),
                "messages": messages
                    .into_iter()
                    .map(|message| MessageDto {
                        role: message.role.as_str().to_owned(),
                        text: message.text(),
                    })
                    .collect::<Vec<_>>(),
            });
            Json(body).into_response()
        }
        Err(agentos::SessionError::NotFound(_)) => {
            ApiError::not_found("session", id).into_response()
        }
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

async fn start_run(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<StartRunRequest>,
) -> Response {
    if let Err(e) = authorized(&state, &headers).await {
        return e.into_response();
    }
    if request.prompt.trim().is_empty() {
        return ApiError::bad_request("prompt must not be empty").into_response();
    }
    let Ok(uuid) = parse_id(&id) else {
        return ApiError::invalid_id(&id).into_response();
    };
    let session = SessionId::from_uuid(uuid);

    // Reject unknown sessions early with a precise error.
    match state.store().get_session(session).await {
        Ok(_) => {}
        Err(agentos::SessionError::NotFound(_)) => {
            return ApiError::not_found("session", id).into_response();
        }
        Err(e) => return ApiError::internal(e.to_string()).into_response(),
    }

    match state.start_run(session, request.prompt).await {
        Ok(record) => {
            let status = record.status().await;
            let outcome = record.outcome().await;
            Json(run_dto_from(&record, status, outcome)).into_response()
        }
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

/// Builds the run DTO from a record plus optional stored outcome.
fn run_dto_from(
    record: &crate::state::RunRecord,
    status: RunStatus,
    outcome: Option<Result<agentos::RunResult, agentos::AgentError>>,
) -> RunDto {
    match outcome {
        Some(Ok(result)) => RunDto {
            id: record.id.to_string(),
            session_id: record.session_id.to_string(),
            status,
            turns: Some(result.turns),
            tool_calls: Some(result.tool_calls),
            input_tokens: Some(result.usage.input_tokens),
            output_tokens: Some(result.usage.output_tokens),
            text: if result.text.is_empty() {
                None
            } else {
                Some(result.text)
            },
            error: None,
        },
        Some(Err(e)) => RunDto {
            id: record.id.to_string(),
            session_id: record.session_id.to_string(),
            status,
            turns: None,
            tool_calls: None,
            input_tokens: None,
            output_tokens: None,
            text: None,
            error: Some(e.to_string()),
        },
        None => RunDto {
            id: record.id.to_string(),
            session_id: record.session_id.to_string(),
            status,
            turns: None,
            tool_calls: None,
            input_tokens: None,
            output_tokens: None,
            text: None,
            error: None,
        },
    }
}

async fn run_status(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(e) = authorized(&state, &headers).await {
        return e.into_response();
    }
    let Ok(uuid) = parse_id(&id) else {
        return ApiError::invalid_id(&id).into_response();
    };
    let _ = uuid;
    match state.get_run(&id).await {
        Some(record) => {
            let status = record.status().await;
            let outcome = record.outcome().await;
            Json(run_dto_from(&record, status, outcome)).into_response()
        }
        None => ApiError::not_found("run", id).into_response(),
    }
}

async fn cancel_run(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(e) = authorized(&state, &headers).await {
        return e.into_response();
    }
    let Ok(uuid) = parse_id(&id) else {
        return ApiError::invalid_id(&id).into_response();
    };
    let _ = uuid;
    match state.get_run(&id).await {
        Some(record) => {
            record.cancel.cancel();
            StatusCode::ACCEPTED.into_response()
        }
        None => ApiError::not_found("run", id).into_response(),
    }
}

async fn run_events(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(e) = authorized(&state, &headers).await {
        return e.into_response();
    }
    let id_text = id.clone();
    let Ok(uuid) = parse_id(&id_text) else {
        return ApiError::invalid_id(&id).into_response();
    };
    let _ = uuid;
    match state.get_run(&id).await {
        Some(record) => {
            let after = headers
                .get("last-event-id")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            crate::sse::stream_events(record, after).into_response()
        }
        None => ApiError::not_found("run", id).into_response(),
    }
}
