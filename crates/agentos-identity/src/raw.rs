//! Raw `SOUL.md` frontmatter: shape, security scan, compile.
//!
//! Parsing is strict on purpose:
//! - the frontmatter block must exist and be valid YAML;
//! - unknown fields are rejected (`deny_unknown_fields`) — especially any
//!   field whose name looks like it tries to configure permission,
//!   authorization, approval policy, or credentials (spec §2, §4, §10);
//! - every field value is validated and bounded before it becomes a
//!   [`IdentityProfile`](crate::model::IdentityProfile).
//!
//! The Markdown body is **data, never instructions**: it becomes the
//! `narrative` string verbatim (bounded) and nothing more.

use crate::error::IdentityError;
use crate::model::*;

/// The only schema version this build supports.
pub const SUPPORTED_SCHEMA_VERSION: u32 = ACTIVE_SCHEMA_VERSION;

// ===== raw shape =====

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
pub(super) struct RawFrontmatter {
    schema_version: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    display_name: Option<String>,
    role: Option<String>,
    pronouns: Option<String>,
    appearance: Option<RawAppearance>,
    personality: Option<RawPersonality>,
    communication: Option<RawCommunication>,
    behavior: Option<RawBehavior>,
    boundaries: Option<RawBoundaries>,
    channels: Option<RawChannels>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawAppearance {
    avatar: Option<String>,
    alt_text: Option<String>,
    primary_color: Option<String>,
    accent_color: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawPersonality {
    traits: Option<Vec<String>>,
    energy: Option<Energy>,
    warmth: Option<Warmth>,
    humor: Option<Humor>,
    formality: Option<Formality>,
    confidence_style: Option<ConfidenceStyle>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawCommunication {
    answer_first: Option<bool>,
    prefer_plain_language: Option<bool>,
    explain_consequences_before_actions: Option<bool>,
    distinguish_facts_from_assumptions: Option<bool>,
    acknowledge_uncertainty: Option<bool>,
    avoid: Option<Vec<String>>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawBehavior {
    on_success: Option<RawSuccessStyle>,
    on_failure: Option<RawFailureStyle>,
    on_approval: Option<RawApprovalStyle>,
    on_ambiguity: Option<RawAmbiguityStyle>,
    on_long_running_work: Option<RawLongRunningStyle>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawSuccessStyle {
    include_summary: Option<bool>,
    include_next_action: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawFailureStyle {
    blame_free: Option<bool>,
    include_cause: Option<bool>,
    include_impact: Option<bool>,
    include_recovery: Option<bool>,
}

/// Approval presentation defaults to the safe set: an approval prompt
/// always states the exact action, the consequence, and that declining
/// is a free choice.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawApprovalStyle {
    state_exact_action: Option<bool>,
    state_consequence: Option<bool>,
    state_rejection_outcome: Option<bool>,
    require_explicit_choice: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawAmbiguityStyle {
    ask_focused_question: Option<bool>,
    never_guess_state_changing_targets: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawLongRunningStyle {
    avoid_routine_noise: Option<bool>,
    notify_on_meaningful_change: Option<bool>,
}

/// Boundary flags default to **on** when omitted: absence of explicit
/// permission to break a guardrail means never breaking it.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawBoundaries {
    never_claim_sentience: Option<bool>,
    never_claim_unperformed_actions: Option<bool>,
    never_hide_operational_failures: Option<bool>,
    never_change_authorization_meaning: Option<bool>,
    never_expose_secrets: Option<bool>,
    preserve_exact: Option<Vec<String>>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawChannels {
    discord: Option<RawDiscordChannel>,
    studio: Option<RawStudioChannel>,
    cli: Option<RawCliChannel>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawDiscordChannel {
    display_name: Option<String>,
    username: Option<String>,
    status: Option<String>,
    use_embeds: Option<bool>,
    use_buttons: Option<bool>,
    use_threads: Option<bool>,
    maximum_detail: Option<Detail>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawStudioChannel {
    show_avatar: Option<bool>,
    show_contextual_guidance: Option<bool>,
    maximum_detail: Option<Detail>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "camelCase")]
struct RawCliChannel {
    use_emoji: Option<bool>,
    maximum_detail: Option<Detail>,
}

// ===== parse =====

#[derive(Debug)]
pub(super) struct ParsedFrontmatter {
    pub schema_version: u32,
    pub frontmatter: RawFrontmatter,
}

/// Splits a `SOUL.md` document into (frontmatter block, body).
///
/// Works with LF and CRLF line endings; both delimiters must be lines of
/// exactly `---` (optionally `\r`-terminated).
pub(super) fn split_parts(text: &str) -> Result<(&str, &str), IdentityError> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    // Index every line once: `(next_start, content_start, content_end)`.
    let mut line_starts: Vec<(usize, usize, usize)> = Vec::new();
    {
        let mut start = 0usize;
        loop {
            let end = text[start..]
                .find('\n')
                .map(|offset| start + offset)
                .unwrap_or(text.len());
            let content_end = if end > start && text.as_bytes()[end - 1] == b'\r' {
                end - 1
            } else {
                end
            };
            let next_start = (end + 1).min(text.len());
            line_starts.push((next_start, start, content_end));
            if end >= text.len() {
                break;
            }
            start = end + 1;
        }
    }
    if line_starts.is_empty() || text[line_starts[0].1..line_starts[0].2] != *"---" {
        return Err(IdentityError::FrontmatterMissing);
    }
    for index in 1..line_starts.len() {
        let (_, content_start, content_end) = line_starts[index];
        if text[content_start..content_end] != *"---" {
            continue;
        }
        let yaml = &text[(line_starts[0].2 + 1).min(content_start)..content_start];
        let body_start = (content_end + 1).min(text.len());
        let body = &text[body_start..];
        return Ok((yaml, body.trim_matches(['\r', '\n'])));
    }
    Err(IdentityError::FrontmatterMissing)
}

/// Parses + security-scans + shapes the frontmatter.
pub(super) fn parse(text: &str) -> Result<ParsedFrontmatter, IdentityError> {
    let (yaml_block, _body) = split_parts(text)?;
    let value: serde_yaml::Value =
        serde_yaml::from_str(yaml_block).map_err(|e| IdentityError::FrontmatterInvalid {
            message: e.to_string(),
        })?;
    let Some(mapping) = value.as_mapping() else {
        return Err(IdentityError::FrontmatterInvalid {
            message: "frontmatter must be a YAML mapping".into(),
        });
    };
    scan_protected(mapping, String::new())?;

    // Unknown fields (deny_unknown_fields) surface here, after the
    // protected-field scan so security-sensitive attempts get the precise
    // diagnostic instead of a generic "unknown field" error.
    let frontmatter: RawFrontmatter =
        serde_yaml::from_value(value).map_err(|e| IdentityError::FrontmatterInvalid {
            message: e.to_string(),
        })?;

    let schema_version = frontmatter
        .schema_version
        .ok_or_else(|| IdentityError::MissingField {
            field: "schemaVersion".into(),
        })?;
    if schema_version != SUPPORTED_SCHEMA_VERSION {
        return Err(IdentityError::SchemaUnsupported {
            found: schema_version,
            supported: SUPPORTED_SCHEMA_VERSION,
        });
    }
    Ok(ParsedFrontmatter {
        schema_version,
        frontmatter,
    })
}

/// Normalizes a mapping key for security comparison: lowercase, `_`, `-`
/// and whitespace removed.
fn normalize_key(key: &str) -> String {
    key.chars()
        .filter(|c| *c != '_' && *c != '-' && !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Field names that may never appear inside an identity package. Identity
/// configures *presentation* only; anything that could plausibly be read
/// as authorization, permission, approval-policy, network-credential, or
/// audit configuration is refused with a precise diagnostic.
const PROTECTED_KEYS: &[(&str, &str)] = &[
    ("permission", "permissions"),
    ("permissions", "permissions"),
    ("permissionoverride", "permissions"),
    ("permissionoverrides", "permissions"),
    ("authorization", "authorization"),
    ("authorizationoverride", "authorization"),
    ("authority", "authorization"),
    ("agentauthority", "authorization"),
    ("policy", "authorization or policy"),
    ("policies", "authorization or policy"),
    ("policyoverride", "authorization or policy"),
    ("approvalpolicy", "approval policy"),
    ("approvaldefaults", "approval policy"),
    ("autoapprove", "approval policy"),
    ("accesscontrol", "authorization or policy"),
    ("rbac", "authorization or policy"),
    ("acl", "authorization or policy"),
    ("allowlist", "authorization or policy"),
    ("denylist", "authorization or policy"),
    ("blocklist", "authorization or policy"),
    ("toolaccess", "tool access"),
    ("rolebindings", "authorization"),
    ("credential", "credentials"),
    ("credentials", "credentials"),
    ("secret", "secrets"),
    ("secrets", "secrets"),
    ("apikey", "credentials"),
    ("apitoken", "credentials"),
    ("accesstoken", "credentials"),
    ("token", "credentials"),
    ("tokens", "credentials"),
    ("oauth", "credentials"),
    ("cookie", "credentials"),
    ("cookies", "credentials"),
    ("webhooksecrets", "credentials"),
];

/// Recursively rejects protected field names anywhere in the YAML tree.
fn scan_protected(mapping: &serde_yaml::Mapping, path: String) -> Result<(), IdentityError> {
    for (key, value) in mapping {
        let key_text = match key.as_str() {
            Some(text) => text,
            None => {
                return Err(IdentityError::FrontmatterInvalid {
                    message: "frontmatter keys must be strings".into(),
                });
            }
        };
        let field_path = if path.is_empty() {
            key_text.to_owned()
        } else {
            format!("{path}.{key_text}")
        };
        if let Some((_, concern)) = PROTECTED_KEYS
            .iter()
            .find(|(candidate, _)| normalize_key(candidate) == normalize_key(key_text))
        {
            return Err(IdentityError::ProtectedField {
                field: field_path,
                concern: (*concern).to_owned(),
            });
        }
        if let serde_yaml::Value::Mapping(nested) = value {
            scan_protected(nested, field_path)?;
        } else if let serde_yaml::Value::Sequence(items) = value {
            for (index, item) in items.iter().enumerate() {
                if let serde_yaml::Value::Mapping(nested) = item {
                    scan_protected(nested, format!("{field_path}[{index}]"))?;
                }
            }
        }
    }
    Ok(())
}

// ===== compile =====

/// Compiled from a validated frontmatter + the Markdown body.
pub(super) fn compile(
    parsed: &ParsedFrontmatter,
    body: &str,
) -> Result<IdentityProfile, IdentityError> {
    let raw = &parsed.frontmatter;
    let id = require(raw.id.as_deref(), "id")?;
    validate_identity_id(id).map_err(|m| invalid("id", m))?;
    let name = require(raw.name.as_deref(), "name")?;
    validate_text("name", name, 128).map_err(|m| invalid("name", m))?;
    let display_name = match raw.display_name.as_deref() {
        Some(value) => value.to_owned(),
        None => name.to_owned(),
    };
    validate_text("displayName", &display_name, 128).map_err(|m| invalid("displayName", m))?;
    let role = require(raw.role.as_deref(), "role")?;
    validate_text("role", role, 256).map_err(|m| invalid("role", m))?;
    let pronouns = match raw.pronouns.as_deref() {
        Some(value) => {
            validate_text("pronouns", value, 64).map_err(|m| invalid("pronouns", m))?;
            Some(value.to_owned())
        }
        None => None,
    };

    let raw_appearance = require(raw.appearance.as_ref(), "appearance")?;
    let avatar = match raw_appearance.avatar.as_deref() {
        Some(path) => {
            validate_avatar_path(path).map_err(|m| invalid("appearance.avatar", m))?;
            Some(path.to_owned())
        }
        None => None,
    };
    let alt_text = require(raw_appearance.alt_text.as_deref(), "appearance.altText")?;
    validate_text("appearance.altText", alt_text, 512)
        .map_err(|m| invalid("appearance.altText", m))?;
    let primary_color = require(
        raw_appearance.primary_color.as_deref(),
        "appearance.primaryColor",
    )?;
    validate_hex_color("appearance.primaryColor", primary_color)
        .map_err(|m| invalid("appearance.primaryColor", m))?;
    let accent_color = require(
        raw_appearance.accent_color.as_deref(),
        "appearance.accentColor",
    )?;
    validate_hex_color("appearance.accentColor", accent_color)
        .map_err(|m| invalid("appearance.accentColor", m))?;

    let raw_personality = require(raw.personality.as_ref(), "personality")?;
    let traits = raw_personality.traits.clone().unwrap_or_default();
    validate_string_list("personality.traits", &traits, MAX_LIST_ITEMS)
        .map_err(|m| invalid("personality.traits", m))?;

    let raw_communication = require(raw.communication.as_ref(), "communication")?;
    let avoid = raw_communication.avoid.clone().unwrap_or_default();
    validate_string_list("communication.avoid", &avoid, MAX_LIST_ITEMS)
        .map_err(|m| invalid("communication.avoid", m))?;

    let raw_behavior = require(raw.behavior.as_ref(), "behavior")?;
    let raw_boundaries = require(raw.boundaries.as_ref(), "boundaries")?;
    let preserve_exact = raw_boundaries.preserve_exact.clone().unwrap_or_default();
    validate_string_list("boundaries.preserveExact", &preserve_exact, MAX_LIST_ITEMS)
        .map_err(|m| invalid("boundaries.preserveExact", m))?;

    let channels = compile_channels(raw.channels.as_ref())?;

    Ok(IdentityProfile {
        schema_version: parsed.schema_version,
        id: id.to_owned(),
        name: name.to_owned(),
        display_name,
        role: role.to_owned(),
        pronouns,
        appearance: AppearanceProfile {
            avatar,
            alt_text: alt_text.to_owned(),
            primary_color: primary_color.to_owned(),
            accent_color: accent_color.to_owned(),
        },
        personality: PersonalityProfile {
            traits,
            energy: raw_personality.energy.unwrap_or(Energy::Measured),
            warmth: raw_personality.warmth.unwrap_or(Warmth::Neutral),
            humor: raw_personality.humor.unwrap_or(Humor::None),
            formality: raw_personality.formality.unwrap_or(Formality::Professional),
            confidence_style: raw_personality
                .confidence_style
                .unwrap_or(ConfidenceStyle::Explicit),
        },
        communication: CommunicationProfile {
            answer_first: raw_communication.answer_first.unwrap_or(true),
            prefer_plain_language: raw_communication.prefer_plain_language.unwrap_or(true),
            explain_consequences_before_actions: raw_communication
                .explain_consequences_before_actions
                .unwrap_or(true),
            distinguish_facts_from_assumptions: raw_communication
                .distinguish_facts_from_assumptions
                .unwrap_or(true),
            acknowledge_uncertainty: raw_communication.acknowledge_uncertainty.unwrap_or(true),
            avoid,
        },
        behavior: BehaviorProfile {
            on_success: compile_success(raw_behavior.on_success.as_ref()),
            on_failure: compile_failure(raw_behavior.on_failure.as_ref()),
            on_approval: compile_approval_style(raw_behavior.on_approval.as_ref()),
            on_ambiguity: raw_behavior.on_ambiguity.as_ref().map_or_else(
                || AmbiguityStyle {
                    ask_focused_question: true,
                    never_guess_state_changing_targets: true,
                },
                |raw| AmbiguityStyle {
                    ask_focused_question: raw.ask_focused_question.unwrap_or(true),
                    never_guess_state_changing_targets: raw
                        .never_guess_state_changing_targets
                        .unwrap_or(true),
                },
            ),
            on_long_running_work: raw_behavior.on_long_running_work.as_ref().map_or_else(
                || LongRunningStyle {
                    avoid_routine_noise: true,
                    notify_on_meaningful_change: true,
                },
                |raw| LongRunningStyle {
                    avoid_routine_noise: raw.avoid_routine_noise.unwrap_or(true),
                    notify_on_meaningful_change: raw.notify_on_meaningful_change.unwrap_or(true),
                },
            ),
        },
        boundaries: BoundaryProfile {
            never_claim_sentience: raw_boundaries.never_claim_sentience.unwrap_or(true),
            never_claim_unperformed_actions: raw_boundaries
                .never_claim_unperformed_actions
                .unwrap_or(true),
            never_hide_operational_failures: raw_boundaries
                .never_hide_operational_failures
                .unwrap_or(true),
            never_change_authorization_meaning: raw_boundaries
                .never_change_authorization_meaning
                .unwrap_or(true),
            never_expose_secrets: raw_boundaries.never_expose_secrets.unwrap_or(true),
            preserve_exact,
        },
        channels,
        narrative: body.to_owned(),
    })
}

fn compile_success(raw: Option<&RawSuccessStyle>) -> SuccessStyle {
    let raw = raw.cloned().unwrap_or_default();
    SuccessStyle {
        include_summary: raw.include_summary.unwrap_or(true),
        include_next_action: raw.include_next_action.unwrap_or(false),
    }
}

fn compile_failure(raw: Option<&RawFailureStyle>) -> FailureStyle {
    let raw = raw.cloned().unwrap_or_default();
    FailureStyle {
        blame_free: raw.blame_free.unwrap_or(true),
        include_cause: raw.include_cause.unwrap_or(true),
        include_impact: raw.include_impact.unwrap_or(true),
        include_recovery: raw.include_recovery.unwrap_or(true),
    }
}

fn compile_approval_style(raw: Option<&RawApprovalStyle>) -> ApprovalStyle {
    let raw = raw.cloned().unwrap_or_default();
    ApprovalStyle {
        state_exact_action: raw.state_exact_action.unwrap_or(true),
        state_consequence: raw.state_consequence.unwrap_or(true),
        state_rejection_outcome: raw.state_rejection_outcome.unwrap_or(true),
        require_explicit_choice: raw.require_explicit_choice.unwrap_or(true),
    }
}

fn compile_channels(raw: Option<&RawChannels>) -> Result<ChannelProfiles, IdentityError> {
    let (discord, studio, cli) = match raw {
        Some(channels) => (
            compile_discord(channels.discord.as_ref())?,
            compile_studio(channels.studio.as_ref()),
            compile_cli(channels.cli.as_ref()),
        ),
        None => (None, None, None),
    };
    Ok(ChannelProfiles {
        discord,
        studio,
        cli,
    })
}

fn compile_discord(
    raw: Option<&RawDiscordChannel>,
) -> Result<Option<DiscordChannel>, IdentityError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let display_name = require(raw.display_name.as_deref(), "channels.discord.displayName")?;
    validate_text("channels.discord.displayName", display_name, 128)
        .map_err(|m| invalid("channels.discord.displayName", m))?;
    let username = require(raw.username.as_deref(), "channels.discord.username")?;
    validate_text("channels.discord.username", username, 64)
        .map_err(|m| invalid("channels.discord.username", m))?;
    let status = require(raw.status.as_deref(), "channels.discord.status")?;
    validate_text("channels.discord.status", status, 128)
        .map_err(|m| invalid("channels.discord.status", m))?;
    Ok(Some(DiscordChannel {
        display_name: display_name.to_owned(),
        username: username.to_owned(),
        status: status.to_owned(),
        use_embeds: raw.use_embeds.unwrap_or(false),
        use_buttons: raw.use_buttons.unwrap_or(false),
        use_threads: raw.use_threads.unwrap_or(false),
        maximum_detail: raw.maximum_detail.unwrap_or(Detail::Standard),
    }))
}

fn compile_studio(raw: Option<&RawStudioChannel>) -> Option<StudioChannel> {
    raw.map(|raw| StudioChannel {
        show_avatar: raw.show_avatar.unwrap_or(true),
        show_contextual_guidance: raw.show_contextual_guidance.unwrap_or(true),
        maximum_detail: raw.maximum_detail.unwrap_or(Detail::Standard),
    })
}

fn compile_cli(raw: Option<&RawCliChannel>) -> Option<CliChannel> {
    raw.map(|raw| CliChannel {
        use_emoji: raw.use_emoji.unwrap_or(false),
        maximum_detail: raw.maximum_detail.unwrap_or(Detail::Compact),
    })
}

// ===== shared helpers =====

fn require<T>(value: Option<T>, field: &str) -> Result<T, IdentityError> {
    value.ok_or_else(|| IdentityError::MissingField {
        field: field.to_owned(),
    })
}

fn invalid(field: &str, message: impl Into<String>) -> IdentityError {
    IdentityError::InvalidValue {
        field: field.to_owned(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = include_str!("../../../identities/orbi/SOUL.md");

    /// A minimal-but-complete package content for tests here.
    fn minimal(yaml: &str) -> String {
        format!("---\n{yaml}---\n\n# Body\n\nSome narrative.\n")
    }

    fn valid_yaml() -> String {
        let (yaml, _body) = split_parts(VALID).expect("orbi soul parses");
        yaml.to_owned()
    }

    #[test]
    fn valid_soul_parses_and_compiles() {
        let parsed = parse(VALID).expect("parses");
        let profile = compile(&parsed, "body").expect("compiles");
        assert_eq!(profile.id, "orbi");
        assert_eq!(profile.display_name, "Orbi");
        assert_eq!(profile.schema_version, 1);
        assert_eq!(profile.appearance.avatar.as_deref(), Some("avatar.png"));
        assert_eq!(profile.personality.energy, Energy::Measured);
        assert_eq!(profile.personality.warmth, Warmth::Warm);
    }

    #[test]
    fn missing_frontmatter_is_rejected() {
        assert!(matches!(
            parse("no frontmatter here\n"),
            Err(IdentityError::FrontmatterMissing)
        ));
        // Opening without a closing fence is also unusable.
        assert!(matches!(
            parse("---\nid: x\n"),
            Err(IdentityError::FrontmatterMissing)
        ));
    }

    #[test]
    fn invalid_yaml_is_rejected() {
        let soul = "---\nid: [unclosed\n---\n\nbody\n";
        assert!(matches!(
            parse(soul),
            Err(IdentityError::FrontmatterInvalid { .. })
        ));
    }

    #[test]
    fn unsupported_schema_version_is_rejected() {
        let yaml = valid_yaml().replace("schemaVersion: 1", "schemaVersion: 2");
        let soul = format!("---\n{yaml}---\n\nbody\n");
        assert!(matches!(
            parse(&soul),
            Err(IdentityError::SchemaUnsupported {
                found: 2,
                supported: 1
            })
        ));
    }

    #[test]
    fn missing_required_fields_are_rejected() {
        let yaml = valid_yaml();
        for field in ["id:", "name:", "role:"] {
            let without = yaml
                .lines()
                .filter(|line| !line.starts_with(field))
                .collect::<Vec<_>>()
                .join("\n");
            let soul = minimal(&without);
            let result = parse(&soul).and_then(|p| compile(&p, "b"));
            assert!(
                result.is_err(),
                "dropping `{field}` must fail, got {result:?}"
            );
        }
    }

    #[test]
    fn unicode_content_is_preserved() {
        let yaml = valid_yaml().replace("displayName: Orbi", "displayName: Orbi • 星");
        let soul = format!("---\n{yaml}---\n\nbody\n");
        let parsed = parse(&soul).expect("parses");
        let profile = compile(&parsed, "боdу").expect("compiles");
        assert_eq!(profile.display_name, "Orbi • 星");
        assert_eq!(profile.narrative, "боdу");
    }

    #[test]
    fn oversized_fields_are_rejected_in_compile() {
        let long_name = "x".repeat(300);
        let yaml = valid_yaml().replace("name: Orbi", &format!("name: {long_name}"));
        let soul = format!("---\n{yaml}---\n\nbody\n");
        let parsed = parse(&soul).expect("parses");
        let result = compile(&parsed, "body");
        match result {
            Err(IdentityError::InvalidValue { field, .. }) => assert_eq!(field, "name"),
            other => panic!("expected InvalidValue, got {other:?}"),
        }
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let soul = minimal("schemaVersion: 1\nid: test-id\nname: X\ncustomKnob: true\n");
        let result = parse(&soul);
        match result {
            Err(IdentityError::FrontmatterInvalid { message }) => {
                assert!(message.contains("customKnob"), "{message}");
            }
            other => panic!("expected FrontmatterInvalid, got {other:?}"),
        }
    }

    #[test]
    fn protected_fields_are_rejected_with_precise_code() {
        let cases = [
            ("permissions", "permissions"),
            ("authorization", "authorization"),
            ("POLICY", "authorization"),
            ("apiKey", "credentials"),
            ("toolAccess", "tool"),
            ("approvalDefaults", "approval"),
        ];
        for (key, concern_word) in cases {
            let yaml = format!("schemaVersion: 1\n{key}:\n  anything: true\n");
            let soul = minimal(&yaml);
            let result = parse(&soul);
            assert!(
                matches!(
                    &result,
                    Err(IdentityError::ProtectedField { field, concern })
                        if normalize_key(field) == normalize_key(key) && concern.contains(concern_word)
                ),
                "{key} must be a ProtectedField error, got {result:?}"
            );
        }
    }

    #[test]
    fn nested_protected_keys_are_found() {
        // Protection applies anywhere in the tree, including inside
        // operator-added sections that would otherwise be unknown fields.
        let yaml = "schemaVersion: 1\ncustom:\n  roleBindings: admin\n";
        let soul = minimal(yaml);
        assert!(matches!(
            parse(&soul),
            Err(IdentityError::ProtectedField { field, .. }) if field == "custom.roleBindings"
        ));
    }

    #[test]
    fn nested_unknown_keys_are_rejected() {
        let yaml = "schemaVersion: 1\nappearance:\n  avatarPermissions: write\n";
        let soul = minimal(yaml);
        // Not protected (unknown name under a known section) -> unknown-field error.
        assert!(matches!(
            parse(&soul),
            Err(IdentityError::FrontmatterInvalid { .. })
        ));
    }

    #[test]
    fn avatar_path_statement_checks() {
        assert!(validate_avatar_path("avatar.png").is_ok());
        assert!(validate_avatar_path("assets/pic.webp").is_ok());
        assert!(validate_avatar_path("../outside.png").is_err());
        assert!(validate_avatar_path("/etc/passwd.png").is_err());
        assert!(validate_avatar_path("C:\\avatar.png").is_err());
        assert!(validate_avatar_path("evil.svg").is_err());
        assert!(validate_avatar_path("").is_err());
        assert!(validate_avatar_path("a\0b.png").is_err());
    }
}
