//! Active-identity consumption. The gateway reads a presentation
//! snapshot through [`IdentitySource`]; it never loads `SOUL.md`,
//! never stores identity configuration, and never hard-codes a
//! personality. Snapshot data can change prose, avatar, and colors —
//! never authorization or operational content.

/// Per-platform presentation flags consumed from the identity's own
/// channel profile (identities/orbi: discord channel block). Absent =
/// adapter defaults apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordPresentation {
    pub display_name: Option<String>,
    pub username: Option<String>,
    pub status: Option<String>,
    pub use_embeds: bool,
    pub use_buttons: bool,
    pub use_threads: bool,
    /// `None` = no preference from the identity.
    pub maximum_detail: Option<String>,
}

/// Neutral snapshot used when the identity subsystem is unavailable.
/// Authorization and command execution never degrade with identity.
pub fn neutral_snapshot() -> IdentitySnapshot {
    IdentitySnapshot {
        display_name: "Gateway".into(),
        role: "companion".into(),
        accent_color: None,
        avatar_url: None,
        version: "neutral".into(),
        degraded: true,
        discord: DiscordPresentation {
            display_name: None,
            username: None,
            status: None,
            use_embeds: true,
            use_buttons: true,
            use_threads: true,
            maximum_detail: None,
        },
    }
}

/// Snapshot of the active AgentOS identity for rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentitySnapshot {
    pub display_name: String,
    pub role: String,
    /// Hex `#RRGGBB`, when available.
    pub accent_color: Option<String>,
    /// Absolute URL the adapter may reference.
    pub avatar_url: Option<String>,
    /// Identity content-hash version; refresh when it changes.
    pub version: String,
    /// True when serving the built-in neutral fallback.
    pub degraded: bool,
    pub discord: DiscordPresentation,
}

pub trait IdentitySource: Send + Sync {
    /// Synchronous snapshot: identity is startup-immutable on the
    /// server (ADR: `ServerState::start`), so no async fetch is needed.
    fn snapshot(&self) -> IdentitySnapshot;
}

/// Library default source serving the neutral snapshot directly.
#[derive(Debug, Clone, Copy, Default)]
pub struct NeutralIdentitySource;

impl IdentitySource for NeutralIdentitySource {
    fn snapshot(&self) -> IdentitySnapshot {
        neutral_snapshot()
    }
}
