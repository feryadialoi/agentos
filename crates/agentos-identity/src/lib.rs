//! Provider-neutral identity subsystem for AgentOS.
//!
//! Defines—and safely loads—companion identities like **Orbi** from an
//! `identities/<name>/SOUL.md` package, then hands every interface (Agent
//! Studio now; the Message Gateway, Discord, CLI later) the same typed
//! [`IdentityProfile`].
//!
//! # Architectural boundary
//!
//! ```text
//! AgentOS policy and authorization
//!               |
//!               v
//! Structured operational result
//!               |
//!               v
//! AgentOS identity subsystem      <- this crate
//!               |
//!               v
//! Channel-specific presentation
//! ```
//!
//! Identity configures *presentation only*. It cannot add permissions,
//! change authorization, or alter any structured operational value; the
//! loader structurally refuses packages that try ([`raw`] scan, spec §10).
//!
//! Modules:
//! - [`model`]: compiled, typed profile (`IdentityProfile`).
//! - [`raw`]: `SOUL.md` frontmatter shape + security scan + compile.
//! - [`avatar`]: avatar media sniffing + safe reading.
//! - [`loader`]: package discovery, safe loading, content hashing.
//! - [`service`]: the active-identity service with neutral fallback.
//! - [`presentation`]: bounded presentation policy + structured results.
//!
//! # Guarantees
//!
//! - `SOUL.md` is configuration data, not authority. The Markdown body
//!   is never interpreted as instructions.
//! - One active identity per deployment; the built-in neutral identity
//!   is always available and any package failure degrades to it.
//! - Packages are bounded (file size, field count, values), UTF-8, and
//!   avatar-contained (no traversal, no symlink escape).
//! - Content hash (`sha256:<hex>` over the compiled profile) is stable
//!   across formatting-only edits.

#![forbid(unsafe_code)]

pub mod avatar;
pub mod error;
pub mod loader;
pub mod model;
pub mod persona;
pub mod presentation;
pub mod raw;
pub mod service;

pub use avatar::{AvatarAsset, MediaType};
pub use error::{Diagnostic, DiagnosticCode, IdentityError, LoadStatus};
pub use loader::{IdentityVersion, LoadedIdentity, discover_packages, load_package};
pub use model::{
    ACTIVE_SCHEMA_VERSION, AmbiguityStyle, AppearanceProfile, ApprovalStyle, BehaviorProfile,
    BoundaryProfile, ChannelProfiles, CliChannel, CommunicationProfile, ConfidenceStyle, Detail,
    DiscordChannel, Energy, FailureStyle, Formality, Humor, IdentityProfile, LongRunningStyle,
    MAX_AVATAR_BYTES, MAX_LIST_ITEMS, MAX_SOUL_BYTES, PersonalityProfile, StudioChannel,
    SuccessStyle, Warmth,
};
pub use persona::{persona_prompt, persona_prompt_guarded};
pub use presentation::{ApprovalAction, ApprovalRequested, PresentationPolicy, neutral_policy};
pub use service::{FileIdentityService, IdentityService};

#[cfg(test)]
mod tests {
    use super::*;

    /// The reference package always loads with the real avatar.
    #[test]
    fn reference_package_is_valid_in_the_repo_layout() {
        let dir =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../identities/orbi");
        let loaded = load_package(&dir).expect("orbi loads");
        assert_eq!(loaded.profile.id, "orbi");
        assert_eq!(loaded.profile.name, "Orbi");
        assert_eq!(loaded.version.digest().len(), 64);
        let avatar = loaded.avatar.expect("avatar");
        assert_eq!(avatar.media_type, MediaType::Png);
        assert!(avatar.bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    }
}
