//! Read-only identity surface (v0.12): the active companion identity
//! and its avatar. Metadata only — the raw `SOUL.md`, filesystem paths,
//! and operational configuration never leave the server (spec §6/§10).

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::api::ApiError;
use crate::state::ServerState;

/// The route the avatar is served under, relative to the API surface.
const AVATAR_URL: &str = "/api/v1/identity/avatar";
/// Same, on the legacy surface.
const AVATAR_URL_LEGACY: &str = "/v1/identity/avatar";

/// `GET /api/v1/identity` — active identity metadata.
pub async fn get_identity(State(state): State<Arc<ServerState>>) -> Response {
    render_identity(&state, AVATAR_URL)
}

/// `GET /v1/identity` — same contract on the legacy surface.
pub async fn get_identity_legacy(State(state): State<Arc<ServerState>>) -> Response {
    render_identity(&state, AVATAR_URL_LEGACY)
}

fn render_identity(state: &ServerState, avatar_url: &str) -> Response {
    let service = &state.identity;
    let profile = service.active_identity();
    let version = service.active_version();

    // Channel profiles are exposed only when configured; unknown/absent
    // channels are omitted rather than invented.
    let channel_json = {
        let mut channels = serde_json::Map::new();
        if let Some(discord) = &profile.channels.discord {
            channels.insert(
                "discord".into(),
                serde_json::json!({
                    "displayName": discord.display_name,
                    "username": discord.username,
                    "status": discord.status,
                    "useEmbeds": discord.use_embeds,
                    "useButtons": discord.use_buttons,
                    "useThreads": discord.use_threads,
                    "maximumDetail": discord.maximum_detail,
                }),
            );
        }
        if let Some(studio) = &profile.channels.studio {
            channels.insert(
                "studio".into(),
                serde_json::json!({
                    "showAvatar": studio.show_avatar,
                    "showContextualGuidance": studio.show_contextual_guidance,
                    "maximumDetail": studio.maximum_detail,
                }),
            );
        }
        if let Some(cli) = &profile.channels.cli {
            channels.insert(
                "cli".into(),
                serde_json::json!({
                    "useEmoji": cli.use_emoji,
                    "maximumDetail": cli.maximum_detail,
                }),
            );
        }
        serde_json::Value::Object(channels)
    };

    Json(serde_json::json!({
        "id": profile.id,
        "name": profile.name,
        "displayName": profile.display_name,
        "role": profile.role,
        "pronouns": profile.pronouns,
        "schemaVersion": profile.schema_version,
        "version": version.content_hash,
        "status": service.load_status().as_str(),
        // Present when the deployment runs the neutral fallback (or a
        // deliberately unconfigured identity) so clients can surface why.
        "diagnostics": service.diagnostics(),
        "appearance": {
            "avatarUrl": avatar_url,
            "altText": profile.appearance.alt_text,
            "primaryColor": profile.appearance.primary_color,
            "accentColor": profile.appearance.accent_color,
        },
        "channels": channel_json,
    }))
    .into_response()
}

/// Avatar cache lifetime (seconds). The identity is startup-immutable, so
/// a short max-age plus a strong ETag revalidation is the honest policy.
const AVATAR_CACHE_SECONDS: u32 = 300;
/// `GET /api/v1/identity/avatar` — the active identity's avatar bytes.
pub async fn get_avatar(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    get_avatar_impl(&state, &headers)
}

/// `GET /v1/identity/avatar` — same contract on the legacy surface.
pub async fn get_avatar_legacy(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    get_avatar_impl(&state, &headers)
}

fn get_avatar_impl(state: &ServerState, request_headers: &HeaderMap) -> Response {
    let Some(avatar) = state.identity.avatar() else {
        // No avatar on the active identity (the neutral fallback has
        // none): 404 *without* filesystem detail.
        return ApiError::not_found("identity avatar", "active").into_response();
    };
    // The identity is startup-immutable, so a short max-age plus a
    // strong ETag revalidation is the honest policy.
    let cache_control = HeaderValue::from_str(&format!("public, max-age={AVATAR_CACHE_SECONDS}"))
        .unwrap_or_else(|_| HeaderValue::from_static("public, max-age=300"));
    let etag = HeaderValue::from_str(&format!(
        "\"{}\"",
        &state.identity.active_version().digest()[..16]
    ))
    .expect("hex digest is header-safe");
    if request_headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(',')
                .any(|candidate| candidate.trim() == etag.to_str().unwrap_or_default())
        })
        .unwrap_or(false)
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response
            .headers_mut()
            .insert(axum::http::header::ETAG, etag);
        response
            .headers_mut()
            .insert(axum::http::header::CACHE_CONTROL, cache_control);
        return response;
    }
    let mut response = (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            avatar.media_type.as_mime(),
        )],
        avatar.bytes.clone(),
    )
        .into_response();
    response
        .headers_mut()
        .insert(axum::http::header::ETAG, etag);
    response
        .headers_mut()
        .insert(axum::http::header::CACHE_CONTROL, cache_control);
    response
}
