//! API data-transfer types and the error envelope.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use agentos::SessionSummary;

/// An API error response with a stable machine-readable code.
#[derive(Debug, thiserror::Error)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn not_found(resource: &str, id: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "not_found",
            message: format!("{resource} {id} not found"),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "bad_request",
            message: message.into(),
        }
    }

    pub fn invalid_id(value: &str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_id",
            message: format!("{value:?} is not a valid UUID"),
        }
    }

    pub fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: "unauthorized",
            message: "missing or invalid bearer token".into(),
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "conflict",
            message: message.into(),
        }
    }

    pub fn internal(message: String) -> Self {
        tracing::error!(message = %message, "internal server error");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal",
            // Details stay server-side; clients receive a generic message.
            message: "internal server error".into(),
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
        (self.status, Json(body)).into_response()
    }
}

/// POST /v1/sessions body.
#[derive(Debug, Deserialize, Default)]
pub struct CreateSessionRequest {
    #[serde(default)]
    pub title: Option<String>,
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

impl From<SessionSummary> for SessionDto {
    fn from(summary: SessionSummary) -> Self {
        Self {
            id: summary.id.to_string(),
            title: summary.title,
            created_at_ms: summary.created_at_ms,
            updated_at_ms: summary.updated_at_ms,
            message_count: summary.message_count,
        }
    }
}

/// A stored message, JSON-shaped for API consumers.
#[derive(Debug, Serialize)]
pub struct MessageDto {
    pub role: String,
    pub text: String,
}

/// POST /v1/sessions/{id}/runs body.
#[derive(Debug, Deserialize)]
pub struct StartRunRequest {
    pub prompt: String,
}

/// Run lifecycle states exposed by the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Run DTO returned by start/status.
#[derive(Debug, Serialize)]
pub struct RunDto {
    pub id: String,
    pub session_id: String,
    pub status: RunStatus,
    pub turns: Option<u32>,
    pub tool_calls: Option<u32>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub text: Option<String>,
    pub error: Option<String>,
}

/// GET /v1/models entry.
#[derive(Debug, Serialize)]
pub struct ModelDto {
    pub provider: String,
    pub model: String,
}

/// GET /v1/tools entry.
#[derive(Debug, Serialize)]
pub struct ToolDto {
    pub name: String,
    pub description: String,
}

/// GET /v1/health body.
#[derive(Debug, Serialize)]
pub struct HealthDto {
    pub status: String,
    pub version: String,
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
    }
}
