//! Small helpers shared across the TUI crate.

use uuid::Uuid;

/// Parses a session id string into a [`agentos::SessionId`].
pub fn parse_session_id(text: &str) -> anyhow::Result<agentos::SessionId> {
    let uuid = Uuid::parse_str(text.trim())
        .map_err(|e| anyhow::anyhow!("invalid session id {text:?}: {e}"))?;
    Ok(agentos::SessionId::from_uuid(uuid))
}

/// `SessionSummary.updated_at_ms` is an absolute epoch timestamp, but
/// some call sites pass plain ages. Distinguishes the two: values above
/// year 2001 in epoch-ms are timestamps, anything smaller stays an age.
fn relative_label(ms: u64, suffix: &str) -> String {
    if ms == 0 {
        return "—".into();
    }
    const ABSOLUTE_EPOCH_MS: u64 = 978_307_200_000; // 2001-01-01 UTC
    let secs = if ms >= ABSOLUTE_EPOCH_MS {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        (now.saturating_sub(ms)) / 1000
    } else {
        ms / 1000
    };
    if secs < 60 {
        format!("{secs}s{suffix}")
    } else if secs < 3600 {
        format!("{}m{suffix}", secs / 60)
    } else if secs < 86_400 {
        format!("{}h{suffix}", secs / 3600)
    } else {
        format!("{}d{suffix}", secs / 86_400)
    }
}

/// Compact relative-time label for narrow rows such as the sidebar.
pub fn relative_ms_short(ms: u64) -> String {
    relative_label(ms, "")
}

/// Relative-time label for "seconds ago" style rows (no clock dependency).
pub fn relative_ms(ms: u64) -> String {
    relative_label(ms, " ago")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_epoch_ms_is_read_as_a_timestamp_not_an_age() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let two_hours_ago = now - 3_600_000 - 60_000;
        assert_eq!(
            relative_ms_short(two_hours_ago),
            "1h",
            "epoch ms must convert"
        );
        assert_eq!(relative_ms(two_hours_ago), "1h ago");
        assert_eq!(relative_ms_short(now - 2 * 3_600_000), "2h");
        // Plain ages (small numbers) keep working.
        assert_eq!(relative_ms_short(0), "—");
        assert_eq!(relative_ms_short(2_000), "2s");
        assert_eq!(relative_ms_short(61_000), "1m");
    }
}
