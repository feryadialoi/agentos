//! API data-transfer types and the error envelope.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

/// An API error response with a stable machine-readable code.
#[derive(Debug, thiserror::Error)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    /// Optional `Retry-After` seconds for saturation responses.
    pub retry_after: Option<u64>,
}

impl ApiError {
    pub fn not_found(resource: &str, id: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "not_found",
            message: format!("{resource} {id} not found"),
            retry_after: None,
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "bad_request",
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn invalid_id(value: &str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_id",
            message: format!("{value:?} is not a valid UUID"),
            retry_after: None,
        }
    }

    pub fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: "unauthorized",
            message: "missing or invalid bearer token".into(),
            retry_after: None,
        }
    }

    /// A second execution must not run while one is active for the session.
    pub fn session_busy(session: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "session_busy",
            message: format!(
                "session {session} already has an active execution; one active \
                 execution per session — poll or connect to its events stream"
            ),
            retry_after: None,
        }
    }

    /// A different request body was retried with a known idempotency key.
    pub fn idempotency_conflict() -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "idempotency_conflict",
            message: "this Idempotency-Key was already used with a different request body".into(),
            retry_after: None,
        }
    }

    /// The request's idempotency key refers to an execution that no longer
    /// exists (e.g. pruned session) — it cannot be replayed.
    pub fn idempotency_missing() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "idempotency_missing",
            message: "the idempotency key is known but the original execution \
                      is gone (retention or deletion)"
                .into(),
            retry_after: None,
        }
    }

    /// The bounded execution queue is saturated; nothing was accepted.
    pub fn queue_full() -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "execution_queue_full",
            message: "execution queue is at capacity; retry with the provided backoff".into(),
            retry_after: Some(1),
        }
    }

    /// The execution already reached a terminal state; the requested
    /// transition does not apply.
    pub fn already_terminal(execution: impl std::fmt::Display, status: &str) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "already_terminal",
            message: format!("{execution} is already terminal ({status})"),
            retry_after: None,
        }
    }

    /// The target execution is not awaiting the referenced permission.
    pub fn permission_unknown(id: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "permission_not_found",
            message: format!("permission request {id} is not pending"),
            retry_after: None,
        }
    }

    /// A permission expired/timed out and can no longer be decided.
    pub fn permission_expired(id: impl std::fmt::Display, outcome: &str) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "permission_expired",
            message: format!("permission request {id} already resolved as {outcome:?}"),
            retry_after: None,
        }
    }

    /// A different decision than the recorded one was replayed.
    pub fn decision_conflict(id: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "decision_conflict",
            message: format!("permission request {id} was decided differently before"),
            retry_after: None,
        }
    }

    pub fn unsupported_model(model: &str, configured: &str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "unsupported_model",
            message: format!(
                "model {model:?} is not served by this deployment \
                 (configured: {configured:?}); per-session models land with \
                 agent factories"
            ),
            retry_after: None,
        }
    }

    pub fn workspace_mismatch(
        requested: impl std::fmt::Display,
        root: impl std::fmt::Display,
    ) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "workspace_mismatch",
            message: format!(
                "workingDirectory {requested} is outside this deployment's \
                 single workspace root {root}; distinct per-session roots are \
                 not yet supported"
            ),
            retry_after: None,
        }
    }

    /// The server stopped accepting work (shutdown in progress).
    pub fn shutting_down() -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "shutting_down",
            message: "the server is shutting down and no longer accepts executions".into(),
            retry_after: None,
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "conflict",
            message: message.into(),
            retry_after: None,
        }
    }

    /// The per-request timeout elapsed before the handler finished (408).
    /// Streaming endpoints (SSE/WS) are exempt from the timeout at all.
    pub fn request_timeout() -> Self {
        Self {
            status: StatusCode::REQUEST_TIMEOUT,
            code: "request_timeout",
            message: "request exceeded the per-request timeout".into(),
            retry_after: None,
        }
    }

    pub fn internal(message: String) -> Self {
        tracing::error!(message = %message, "internal server error");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal",
            // Details stay server-side; clients receive a generic message.
            message: "internal server error".into(),
            retry_after: None,
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

#[derive(Serialize)]
struct SerializedError<'a> {
    error: ErrorBody<'a>,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = SerializedError {
            error: ErrorBody {
                code: self.code,
                message: &self.message,
            },
        };
        let mut response = (self.status, axum::Json(body)).into_response();
        if let Some(retry) = self.retry_after {
            response
                .headers_mut()
                .insert("retry-after", retry.to_string().parse().expect("numeric"));
        }
        response
    }
}

/// `POST /api/v1/sessions` body.
#[derive(Debug, Deserialize, Default)]
pub struct CreateSessionRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, rename = "workingDirectory")]
    pub working_directory: Option<String>,
}

/// Session DTO returned by list/detail.
#[derive(Debug, Serialize)]
pub struct SessionDto {
    pub id: String,
    pub title: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub message_count: u32,
}

/// A stored message, JSON-shaped for API consumers.
#[derive(Debug, Serialize)]
pub struct MessageDto {
    pub role: String,
    pub text: String,
}

/// `input` of a start-execution request.
#[derive(Debug, Serialize, Deserialize)]
pub struct ExecutionInput {
    /// Only `text` is supported.
    #[serde(rename = "type")]
    pub kind: String,
    pub content: String,
}

/// `POST /api/v1/sessions/{id}/executions` body.
#[derive(Debug, Serialize, Deserialize)]
pub struct StartExecutionRequest {
    pub input: ExecutionInput,
}

/// `POST /v1/sessions/{id}/runs` body (legacy).
#[derive(Debug, Deserialize)]
pub struct StartRunRequest {
    pub prompt: String,
}

/// Execution lifecycle states exposed by the API.
///
/// Transitions (§9): `queued → running → {completed, failed, cancelled}`.
/// `waiting_permission` and `cancelling` are transient overlays returned
/// from `running`; terminal states are immutable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    WaitingPermission,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
}

impl RunStatus {
    /// Terminal states are immutable.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
        )
    }

    /// Whether execution work is accepted from this state.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            RunStatus::Queued
                | RunStatus::Running
                | RunStatus::WaitingPermission
                | RunStatus::Cancelling
        )
    }

    /// Legal transition check for the in-memory record.
    pub fn can_transition_to(self, next: RunStatus) -> bool {
        use RunStatus::*;
        matches!(
            (self, next),
            (Queued, Running | Cancelling | Cancelled)
                | (
                    Running,
                    WaitingPermission | Cancelling | Completed | Failed | Cancelled
                )
                | (
                    WaitingPermission,
                    Running | Cancelling | Completed | Failed | Cancelled
                )
                | (Cancelling, Completed | Failed | Cancelled)
                | (Completed, Completed)
                | (Failed, Failed)
                | (Cancelled, Cancelled)
        )
    }
}

/// Run/execution DTO returned by start/status.
#[derive(Debug, Serialize)]
pub struct RunDto {
    pub id: String,
    pub session_id: String,
    pub status: RunStatus,
    pub model: Option<String>,
    pub created_at_ms: u64,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    pub turns: Option<u32>,
    pub tool_calls: Option<u32>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub text: Option<String>,
    pub error_class: Option<String>,
    pub error: Option<String>,
}

/// `GET /api/v1/models` entry.
#[derive(Debug, Serialize)]
pub struct ModelDto {
    pub provider: String,
    pub model: String,
}

/// `GET /api/v1/providers` entry.
#[derive(Debug, Serialize)]
pub struct ProviderDto {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

/// `GET /api/v1/tools` entry.
#[derive(Debug, Serialize)]
pub struct ToolDto {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Serialize)]
pub struct HealthDto {
    pub status: String,
    pub version: String,
}

/// Permission request DTO.
#[derive(Debug, Serialize)]
pub struct PermissionDto {
    pub id: String,
    pub execution_id: String,
    pub session_id: String,
    pub tool: String,
    pub input: serde_json::Value,
    pub side_effect: String,
    pub state: String,
    pub created_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_at_ms: Option<u64>,
}

/// `POST …/permissions/{id}/decision` body.
#[derive(Debug, Deserialize)]
pub struct DecisionRequest {
    /// `allow_once` | `allow_session` | `deny`.
    pub decision: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_envelope_shape() {
        let response = ApiError::not_found("session", "abc").into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn run_status_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&RunStatus::Completed).unwrap(),
            "\"completed\""
        );
        assert_eq!(
            serde_json::to_string(&RunStatus::WaitingPermission).unwrap(),
            "\"waiting_permission\""
        );
    }

    #[test]
    fn state_machine_is_terminal_locked() {
        assert!(RunStatus::Completed.is_terminal());
        assert!(RunStatus::Completed.can_transition_to(RunStatus::Completed));
        assert!(!RunStatus::Completed.can_transition_to(RunStatus::Running));
        assert!(RunStatus::Queued.can_transition_to(RunStatus::Running));
        assert!(RunStatus::Running.can_transition_to(RunStatus::WaitingPermission));
        assert!(!RunStatus::Completed.is_active());
    }
}
