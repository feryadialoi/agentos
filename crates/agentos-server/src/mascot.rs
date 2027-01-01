//! The color of the operator's dragon (`mascotColor`), which Agent Studio
//! shows the logo in.

use std::sync::Arc;

use agentos::config::Config;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};

use crate::state::ServerState;

/// `GET /api/v1/mascot`: `{ "color": "obsidian" }`, or null when none is
/// chosen. Read from the configuration each time, so a color chosen in the
/// terminal chat counts without a restart of the server.
pub async fn get_mascot(State(state): State<Arc<ServerState>>) -> Response {
    let color = state.config_root.as_deref().and_then(|root| {
        // A file that is being edited may not parse now: no color then.
        let config = Config::load(root).ok()?;
        config.mascot_color.map(|color| color.as_str())
    });
    Json(serde_json::json!({ "color": color })).into_response()
}
