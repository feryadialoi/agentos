//! Small helpers shared across the TUI crate.

use uuid::Uuid;

/// Parses a session id string into a [`agentos::SessionId`].
pub fn parse_session_id(text: &str) -> anyhow::Result<agentos::SessionId> {
    let uuid = Uuid::parse_str(text.trim())
        .map_err(|e| anyhow::anyhow!("invalid session id {text:?}: {e}"))?;
    Ok(agentos::SessionId::from_uuid(uuid))
}

/// Compact relative-time label for narrow rows such as the sidebar.
pub fn relative_ms_short(ms: u64) -> String {
    if ms == 0 {
        return "—".into();
    }
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// Relative-time label for "seconds ago" style rows (no clock dependency).
pub fn relative_ms(ms: u64) -> String {
    if ms == 0 {
        return "—".into();
    }
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}
