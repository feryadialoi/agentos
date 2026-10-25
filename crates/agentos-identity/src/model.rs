//! The compiled, typed identity profile (spec §3).
//!
//! [`IdentityProfile`] is the single representation every consumer
//! (server API, Agent Studio, the future Message Gateway) sees. It is
//! built only through the loader/compile path; packages in raw frontmatter
//! form never leak past it.
//!
//! All field values are bounded and validated at compile time; nothing
//! here can express authorization, permissions, approval policy, or any
//! other operational concern (the boundary is enforced structurally —
//! see `raw.rs`'s protected-field scan — not just by convention).

/// The only schema version this build accepts.
pub const ACTIVE_SCHEMA_VERSION: u32 = 1;

/// Size caps. Both are deliberately generous for hobby deployments but
/// firmly bounded; abuse surfaces as explicit diagnostics, never silence.
pub const MAX_SOUL_BYTES: usize = 256 * 1024;
pub const MAX_AVATAR_BYTES: usize = 4 * 1024 * 1024;
/// Upper bound of list-shaped fields (traits, avoid-flags, preserve-exact).
pub const MAX_LIST_ITEMS: usize = 16;

/// Compiled identity profile.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityProfile {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub display_name: String,
    pub role: String,
    pub pronouns: Option<String>,
    pub appearance: AppearanceProfile,
    pub personality: PersonalityProfile,
    pub communication: CommunicationProfile,
    pub behavior: BehaviorProfile,
    pub boundaries: BoundaryProfile,
    pub channels: ChannelProfiles,
    pub narrative: String,
}

/// Visual presentation (avatar is resolved separately by the loader and
/// carried as bytes + media type; only the *relative* file name lives in
/// the profile so serialized profiles stay path-independent).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppearanceProfile {
    /// Package-relative avatar path (`avatar.png`). `None` is valid only
    /// for the built-in neutral identity; packages require an avatar.
    pub avatar: Option<String>,
    pub alt_text: String,
    /// `#RRGGBB`.
    pub primary_color: String,
    pub accent_color: String,
}

/// Persona knobs; small closed enums so invalid YAML surfaces as a
/// validation diagnostic instead of an arbitrary string.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonalityProfile {
    pub traits: Vec<String>,
    pub energy: Energy,
    pub warmth: Warmth,
    pub humor: Humor,
    pub formality: Formality,
    pub confidence_style: ConfidenceStyle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Energy {
    Measured,
    Energetic,
    Reserved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Warmth {
    Warm,
    Neutral,
    Cool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Humor {
    None,
    Subtle,
    Dry,
    Playful,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Formality {
    Conversational,
    Professional,
    Terse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConfidenceStyle {
    Explicit,
    Soft,
    Assertive,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommunicationProfile {
    pub answer_first: bool,
    pub prefer_plain_language: bool,
    pub explain_consequences_before_actions: bool,
    pub distinguish_facts_from_assumptions: bool,
    pub acknowledge_uncertainty: bool,
    /// Tone/rhetoric to avoid; presentation-only vocabulary.
    pub avoid: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BehaviorProfile {
    pub on_success: SuccessStyle,
    pub on_failure: FailureStyle,
    pub on_approval: ApprovalStyle,
    pub on_ambiguity: AmbiguityStyle,
    pub on_long_running_work: LongRunningStyle,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SuccessStyle {
    pub include_summary: bool,
    pub include_next_action: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureStyle {
    pub blame_free: bool,
    pub include_cause: bool,
    pub include_impact: bool,
    pub include_recovery: bool,
}

/// What an approval prompt must state. Structurally incapable of
/// auto-approving anything: every variant *requires* an explicit choice.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalStyle {
    pub state_exact_action: bool,
    pub state_consequence: bool,
    pub state_rejection_outcome: bool,
    pub require_explicit_choice: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AmbiguityStyle {
    pub ask_focused_question: bool,
    pub never_guess_state_changing_targets: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LongRunningStyle {
    pub avoid_routine_noise: bool,
    pub notify_on_meaningful_change: bool,
}

/// Guardrails. `never_change_authorization_meaning` re-states the
/// architectural boundary; it can never be used to *grant* authority.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundaryProfile {
    pub never_claim_sentience: bool,
    pub never_claim_unperformed_actions: bool,
    pub never_hide_operational_failures: bool,
    pub never_change_authorization_meaning: bool,
    pub never_expose_secrets: bool,
    /// Identifier classes that must survive presentation byte-exact
    /// (workflow IDs, task IDs, error messages, commands, paths, …).
    pub preserve_exact: Vec<String>,
}

/// Per-channel presentation knobs. The variant set is closed in v1
/// (discord / studio / cli); adding a channel widens this struct without
/// breaking the profile format.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelProfiles {
    pub discord: Option<DiscordChannel>,
    pub studio: Option<StudioChannel>,
    pub cli: Option<CliChannel>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordChannel {
    pub display_name: String,
    pub username: String,
    pub status: String,
    pub use_embeds: bool,
    pub use_buttons: bool,
    pub use_threads: bool,
    pub maximum_detail: Detail,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StudioChannel {
    pub show_avatar: bool,
    pub show_contextual_guidance: bool,
    pub maximum_detail: Detail,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CliChannel {
    pub use_emoji: bool,
    pub maximum_detail: Detail,
}

/// Detail density per surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Detail {
    Compact,
    Concise,
    Standard,
    Verbose,
}

// ===== validation helpers (shared by the raw→profile compile pass) =====

/// Checks a hex color form: `#RRGGBB`.
pub fn validate_hex_color(field: &str, value: &str) -> Result<(), String> {
    let body = value.strip_prefix('#').ok_or("must begin with `#`")?;
    if body.len() != 6 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("`{value}` is not a `#RRGGBB` color"));
    }
    let _ = field;
    Ok(())
}

/// Checks an identity id: short, lowercase, url-safe.
pub fn validate_identity_id(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 64 {
        return Err("must be 1..=64 characters".into());
    }
    let mut chars = value.chars();
    let first = chars.next().expect("non-empty");
    if !first.is_ascii_lowercase() {
        return Err("must begin with a lowercase letter".into());
    }
    if !value
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err("only lowercase letters, digits and `-` are allowed".into());
    }
    Ok(())
}

/// Checks a plain single-line display string bound.
pub fn validate_text(field: &str, value: &str, max: usize) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err("must not be empty".into());
    }
    if value.len() > max {
        return Err(format!("exceeds {max} characters"));
    }
    if value.chars().any(|c| c == '\n' || c == '\r' || c == '\0') {
        return Err("must be a single line without control characters".into());
    }
    let _ = field;
    Ok(())
}

/// Checks a string-list field bound.
pub fn validate_string_list(field: &str, value: &[String], max_items: usize) -> Result<(), String> {
    if value.len() > max_items {
        return Err(format!("has {} entries; limit {max_items}", value.len()));
    }
    for (index, item) in value.iter().enumerate() {
        let item_field = format!("{field}[{index}]");
        validate_text(&item_field, item, 128).map_err(|e| format!("{item_field}: {e}"))?;
    }
    Ok(())
}

/// Syntax-only check of an avatar path. Containment against the real
/// filesystem (symlinks, existence) is the loader's job.
pub fn validate_avatar_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("must not be empty".into());
    }
    if path.len() > 256 {
        return Err("path too long".into());
    }
    if path.starts_with('/') || path.starts_with('\\') || path.contains(':') {
        return Err("must be relative to the identity package".into());
    }
    if path.contains('\0') || path.contains('\n') {
        return Err("must not contain control characters".into());
    }
    if std::path::Path::new(path).components().any(|component| {
        matches!(
            component,
            std::path::Component::RootDir
                | std::path::Component::Prefix(_)
                | std::path::Component::CurDir
                | std::path::Component::ParentDir
        )
    }) {
        return Err("must not traverse up (`.`/`..`) or use an absolute prefix".into());
    }
    if crate::avatar::MediaType::from_extension(path).is_none() {
        return Err("extension must be png, jpg, jpeg, or webp (raster images only)".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_color_accepts_rrggbb() {
        assert!(validate_hex_color("appearance.primaryColor", "#6C63FF").is_ok());
        assert!(validate_hex_color("c", "#62F6C5").is_ok());
    }

    #[test]
    fn hex_color_rejects_other_forms() {
        for bad in ["6C63FF", "#6C63F", "#GGGGGG", "#6C63FFF", "", "#0000"] {
            assert!(
                validate_hex_color("c", bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn ids_are_lowercase_url_safe() {
        assert!(validate_identity_id("orbi").is_ok());
        assert!(validate_identity_id("a-1").is_ok());
        assert!(validate_identity_id("").is_err());
        assert!(validate_identity_id("Orbi").is_err(), "uppercase refused");
        assert!(validate_identity_id("orb i").is_err(), "spaces refused");
        assert!(validate_identity_id("../escape").is_err());
        assert!(validate_identity_id(&"x".repeat(65)).is_err());
    }

    #[test]
    fn text_binds_reject_newlines_and_oversize() {
        assert!(validate_text("n", "Orbi", 128).is_ok());
        assert!(validate_text("n", "two\nlines", 128).is_err());
        assert!(validate_text("n", &"x".repeat(129), 128).is_err());
    }

    #[test]
    fn list_binds_reject_oversized_lists() {
        let ok: Vec<String> = (0..16).map(|i| format!("t{i}")).collect();
        assert!(validate_string_list("traits", &ok, MAX_LIST_ITEMS).is_ok());
        let too_many: Vec<String> = (0..17).map(|i| format!("t{i}")).collect();
        assert!(validate_string_list("traits", &too_many, MAX_LIST_ITEMS).is_err());
    }
}
