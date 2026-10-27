//! System-prompt persona block derived from an [`IdentityProfile`].
//!
//! Identity-owned text: any consumers (server runtime, CLI chat) render
//! the block through this module instead of re-reading `SOUL.md` or
//! duplicating persona strings. Presentation only — the block can never
//! carry permissions, commands, or operational policy (the loader
//! structurally refuses that; see crate docs).

use crate::error::LoadStatus;
use crate::model::IdentityProfile;

/// Renders the persona block that a runtime appends to its system
/// prompt. Stable, bounded, Markdown-light (the block joins a tooling
/// prompt; headings keep it readable in transcripts).
pub fn persona_prompt(profile: &IdentityProfile) -> String {
    let mut block = String::new();
    block.push_str(&format!(
        "You go by {} — {}. Self-introductions and status answers name \
         {} as your identity.\n",
        profile.display_name, profile.role, profile.display_name,
    ));
    block.push_str(&format!(
        "Personality: {}.\n",
        profile.personality.traits.join(", "),
    ));
    block.push_str(
        "Communication: answer first, plain language, explicit confidence, \
         acknowledge uncertainty.\n",
    );
    if !profile.communication.avoid.is_empty() {
        block.push_str(&format!(
            "Avoid: {}.\n",
            profile.communication.avoid.join("; "),
        ));
    }
    block
}

/// Marks a load status so degraded identities never masquerade as the
/// configured persona: a fallback package answers neutrally instead.
pub fn persona_prompt_guarded(profile: &IdentityProfile, status: &LoadStatus) -> String {
    match status {
        LoadStatus::Active => persona_prompt(profile),
        _ => "You answer without the companion persona. Note that the \
              configured identity package is unavailable and introduce \
              yourself as AgentOS's built-in neutral agent."
            .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::load_package;

    #[test]
    fn block_names_the_identity() {
        let profile = orbi_profile();
        let block = persona_prompt(&profile);
        assert!(block.contains("Orbi"), "{block}");
        assert!(block.contains("AgentOS operator companion"), "{block}");
    }

    #[test]
    fn fallback_stays_neutral() {
        let block = persona_prompt_guarded(&orbi_profile(), &LoadStatus::Fallback);
        assert!(!block.contains("Orbi"), "{block}");
    }

    fn orbi_profile() -> IdentityProfile {
        let dir =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../identities/orbi");
        load_package(&dir).expect("orbi loads").profile
    }
}
