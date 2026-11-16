//! Read-only gateway administration endpoints for the Studio gateway
//! page: effective settings (secrets redacted), live health, the
//! gateway audit trail, and a test message sent through the outbox.
//!
//! Editing stays in `agentos.jsonc`; nothing here changes configuration.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use agentos_gateway::domain::{
    ConversationAddress, MessageKind, MessageProvider, OutboundMessage, Severity,
};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::api::ApiError;
use crate::gateway::GatewayApp;
use crate::persist::now_ms;
use crate::routes::Principal;
use crate::state::ServerState;

/// Audit categories the read API serves. Only `gateway` rows: their
/// detail is ids, flags and command outcomes (no tokens, no message
/// text). Other categories are not exposed.
pub const AUDIT_CATEGORIES: [&str; 1] = ["gateway"];

/// Longest test message text accepted.
pub const TEST_MESSAGE_MAX_CHARS: usize = 500;

fn not_configured() -> Response {
    Json(json!({ "configured": false })).into_response()
}

fn gateway_not_configured() -> Response {
    ApiError {
        status: StatusCode::NOT_FOUND,
        code: "gateway_not_configured",
        message: "the message gateway is not configured (server.gateway.discord)".into(),
        retry_after: None,
    }
    .into_response()
}

fn transport_name(app: &GatewayApp) -> &str {
    app.settings.transport.as_deref().unwrap_or("interactions")
}

/// `GET /api/v1/gateway/settings`: effective Discord gateway settings.
/// `bot_token` and `public_key` are reported only as configured or not.
pub async fn get_settings(State(state): State<Arc<ServerState>>) -> Response {
    let Some(app) = state.gateway.get() else {
        return not_configured();
    };
    let settings = &app.settings;
    let (quiet, now) = app.outbox.quiet_hours();
    let quiet_hours = quiet.map(|window| {
        let (start, end, utc_offset) = window.parts();
        json!({
            "start": start,
            "end": end,
            "utcOffset": utc_offset,
            "description": window.describe(),
            "openNow": window.contains(now),
            "endsAtMs": window.ends_at(now),
        })
    });
    let bindings: Vec<Value> = settings
        .user_bindings
        .iter()
        .map(|(installation, user, principal)| {
            json!({
                "installationId": Some(installation).filter(|id| !id.is_empty()),
                "externalUserId": user,
                "principal": principal,
            })
        })
        .collect();
    Json(json!({
        "configured": true,
        "provider": "discord",
        "install": {
            "applicationId": settings.application_id,
            "transport": transport_name(app),
            "botToken": { "configured": settings.bot_token.as_deref().is_some_and(|t| !t.is_empty()) },
            "publicKey": { "configured": settings.public_key.as_deref().is_some_and(|k| !k.is_empty()) },
            "studioBaseUrl": settings.studio_base_url,
        },
        "access": {
            "guildAllowlist": settings.guild_allowlist,
            "channelAllowlist": settings.channel_allowlist,
            "chatChannels": settings.chat_channels,
            "busyInputMode": settings.busy_input_mode.as_deref().unwrap_or("queue"),
            "userBindings": bindings,
        },
        "notifications": {
            "notifyChannel": settings.notify_channel,
            "quietHours": quiet_hours,
            "subscriptions": crate::gateway::notify_subscriptions(),
        },
    }))
    .into_response()
}

/// `GET /api/v1/gateway/health`: live transport state, command sync,
/// outbox counts by state, whether the notifier pump is running, and the
/// state of the SQLite backups.
pub async fn get_health(State(state): State<Arc<ServerState>>) -> Response {
    let Some(app) = state.gateway.get() else {
        return not_configured();
    };
    let transport = transport_name(app);
    let now = now_ms();
    let websocket = (transport == "ws").then(|| {
        let socket = app.socket_health.snapshot();
        let started = app
            .settings
            .bot_token
            .as_deref()
            .is_some_and(|token| !token.is_empty());
        json!({
            "started": started,
            "connected": socket.connected,
            "lastHeartbeatAckMs": socket.last_heartbeat_ack_ms,
            "lastHeartbeatAckAgeMs": socket.last_heartbeat_ack_ms.map(|at| now.saturating_sub(at)),
            "lastReadyMs": socket.last_ready_ms,
            "lastResumedMs": socket.last_resumed_ms,
            "reconnects": socket.reconnects,
            "fatalCloseCode": socket.fatal_close_code,
        })
    });
    let command_sync: Vec<Value> = app
        .command_sync
        .lock()
        .expect("command sync")
        .iter()
        .map(|(guild, (outcome, at_ms))| json!({ "guild": guild, "state": outcome, "atMs": at_ms }))
        .collect();
    let counts = match crate::outbox::counts_by_state(&state.executions).await {
        Ok(counts) => counts,
        Err(error) => return ApiError::internal(error).into_response(),
    };
    // Today's token usage: limits, the process total, and each bot with its
    // largest users.
    let budgets = match state.budgets.report().await {
        Ok(report) => report,
        Err(error) => return ApiError::internal(error).into_response(),
    };
    let backup = match &state.backup {
        Some(backup) => json!(backup.health(now).await),
        None => json!({ "enabled": false }),
    };
    Json(json!({
        "configured": true,
        "budgets": budgets,
        "transport": transport,
        "websocket": websocket,
        // One entry per bot of the process; `websocket` above is the main bot only.
        "bots": state
            .gateway_bots
            .get()
            .map(|bots| crate::alerts::bot_statuses(bots))
            .unwrap_or_default()
            .into_iter()
            .map(|bot| json!({
                "applicationId": bot.application_id,
                "connected": bot.connected,
                "fatalCloseCode": bot.fatal_close_code,
            }))
            .collect::<Vec<_>>(),
        "commandSync": command_sync,
        "outbox": { "counts": counts },
        "notifier": {
            "notifyChannelConfigured": app.settings.notify_channel.is_some(),
            "running": app.notifier_running.load(Ordering::Relaxed),
        },
        // SQLite snapshots: set counts, last success and last error.
        "backup": backup,
        "checkedAtMs": now,
    }))
    .into_response()
}

#[derive(Debug, serde::Deserialize)]
pub struct DigestQuery {
    /// A UTC day, `YYYY-MM-DD`. Default: the day the next digest covers.
    pub day: Option<String>,
}

/// `GET /api/v1/gateway/digest?day=YYYY-MM-DD`: the owner digest of one UTC
/// day as JSON, built from stored data. The Discord socket part is the
/// state now, not the state in that day.
pub async fn get_digest(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<DigestQuery>,
) -> Response {
    let now = now_ms();
    let day = query
        .day
        .unwrap_or_else(|| crate::digest::target_day(now, state.settings.digest.hour_utc));
    if crate::digest::day_start_ms(&day).is_none() {
        return ApiError::bad_request("`day` must be a UTC day like 2026-03-01").into_response();
    }
    let bots = state
        .gateway_bots
        .get()
        .map(|bots| crate::digest::live_bots(bots))
        .unwrap_or_default();
    let sources = crate::digest::DigestSources::from_state(&state);
    match crate::digest::build(&sources, &day, now, bots).await {
        Ok(digest) => Json(digest).into_response(),
        Err(error) => ApiError::internal(error).into_response(),
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct AuditQuery {
    pub category: Option<String>,
    pub limit: Option<u32>,
    pub before: Option<i64>,
}

/// `GET /api/v1/audit?category=gateway&limit=&before=`: newest first;
/// `before` is the previous page's last `id`. `nextBefore` is set when a
/// full page came back (there may be more).
pub async fn list_audit(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<AuditQuery>,
) -> Response {
    let category = query.category.as_deref().unwrap_or("gateway");
    if !AUDIT_CATEGORIES.contains(&category) {
        return ApiError::bad_request(format!(
            "category must be one of {}",
            AUDIT_CATEGORIES.join(", ")
        ))
        .into_response();
    }
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    match state
        .executions
        .list_audit(category, limit, query.before)
        .await
    {
        Ok(rows) => {
            let next_before = (rows.len() == limit as usize)
                .then(|| rows.last().map(|row| row.id))
                .flatten();
            Json(json!({ "items": rows, "nextBefore": next_before })).into_response()
        }
        Err(error) => ApiError::internal(error).into_response(),
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestMessageRequest {
    pub text: Option<String>,
}

/// `POST /api/v1/gateway/test-message` with optional `{ "text": "..." }`:
/// queues a plain information message for the notify channel through the
/// outbox (so it shows on the delivery dashboard), audits it, and
/// answers `202` with the outbox row id.
pub async fn send_test_message(
    State(state): State<Arc<ServerState>>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> Response {
    let request: TestMessageRequest = if body.iter().all(u8::is_ascii_whitespace) {
        TestMessageRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(request) => request,
            Err(error) => {
                return ApiError::bad_request(format!("invalid request body: {error}"))
                    .into_response();
            }
        }
    };
    let text = request
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    if text
        .as_ref()
        .is_some_and(|text| text.chars().count() > TEST_MESSAGE_MAX_CHARS)
    {
        return ApiError::bad_request(format!(
            "text must be at most {TEST_MESSAGE_MAX_CHARS} characters"
        ))
        .into_response();
    }
    let Some(app) = state.gateway.get() else {
        return gateway_not_configured();
    };
    let Some(channel) = app.settings.notify_channel.clone() else {
        return ApiError {
            status: StatusCode::CONFLICT,
            code: "notify_channel_missing",
            message: "no notify channel is configured \
                      (server.gateway.discord.notify_channel)"
                .into(),
            retry_after: None,
        }
        .into_response();
    };
    let message = OutboundMessage {
        conversation: ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: app.settings.application_id.clone().unwrap_or_default(),
            scope_id: None,
            channel_id: channel.clone(),
            thread_id: None,
        },
        kind: MessageKind::Notice,
        severity: Severity::Information,
        title: Some(app.catalog.text("test_message.title")),
        body: text.unwrap_or_else(|| app.catalog.text("test_message.body")),
        fields: Vec::new(),
        actions: Vec::new(),
        link: None,
        replaces: None,
        reply_to: None,
    };
    // Kind `test` is never held by quiet hours (see `quiet_hours::routing`).
    let id = match app.outbox.enqueue("test", &message).await {
        Ok(id) => id,
        Err(error) => return ApiError::internal(error).into_response(),
    };
    if let Err(error) = state
        .executions
        .audit(
            "gateway",
            principal.text(),
            None,
            None,
            "test_message",
            Some(&json!({ "channel": channel, "delivery": id })),
        )
        .await
    {
        tracing::warn!(%error, "gateway audit write failed");
    }
    (
        StatusCode::ACCEPTED,
        Json(json!({ "id": id, "channelId": channel, "state": "pending" })),
    )
        .into_response()
}
