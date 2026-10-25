//! Bounded presentation policy (spec §7).
//!
//! Identity affects only *presentation*: tone, structure, vocabulary.
//! Operational services produce structured results; renderers (Agent
//! Studio today, the Message Gateway later) may shape how they are
//! voiced but never which values they carry.
//!
//! Consequently the model never receives the full SOUL.md document —
//! only the compact instruction block compiled here. And structured
//! values (workflow ids, commands, consequences) pass through
//! [`describe_approval`] byte-exact: the identity renders *around* them,
//! never over them.

use crate::model::IdentityProfile;

/// A structured operational result: something AgentOS decided, which
/// Orbi then explains. The identity layer cannot mutate any of it.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequested {
    pub workflow_id: String,
    pub task_id: Option<String>,
    pub action: ApprovalAction,
    pub reason: String,
    pub consequence: String,
    pub rejection_outcome: String,
}

/// What AgentOS would do if approved. Exact strings; renderers quote
/// these verbatim.
#[derive(Debug, Clone, PartialEq)]
pub enum ApprovalAction {
    /// A shell command: program + args, all exact.
    RunCommand { program: String, args: Vec<String> },
    /// A tool invocation with its input payload.
    ToolCall {
        tool: String,
        input: serde_json::Value,
    },
    /// A counter-identifier the service already vetted (tag, URL, …).
    External { target: String },
}

impl ApprovalAction {
    /// Canonical display string; command args are space-joined exactly
    /// as provided (operators quote responsibly at the source).
    pub fn display_text(&self) -> String {
        match self {
            Self::RunCommand { program, args } => {
                let mut text = program.clone();
                for arg in args {
                    text.push(' ');
                    text.push_str(arg);
                }
                text
            }
            Self::ToolCall { tool, input } => match serde_json::to_string(input) {
                Ok(payload) => format!("{tool} {payload}"),
                Err(_) => tool.clone(),
            },
            Self::External { target } => target.clone(),
        }
    }
}

/// The compiled, bounded presentation contract.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PresentationPolicy {
    pub answer_first: bool,
    pub prefer_plain_language: bool,
    pub distinguish_facts_from_assumptions: bool,
    pub acknowledge_uncertainty: bool,
    pub explain_action_consequences: bool,
    pub never_claim_unperformed_work: bool,
    pub never_expose_secrets: bool,
    pub never_claim_sentience: bool,
    pub never_hide_operational_failures: bool,
    /// What must be preserved byte-exact through any rendering.
    pub preserve_exact: Vec<String>,
    /// Vocabulary the identity refuses to use.
    pub avoid_phrases: Vec<String>,
    pub blame_free: bool,
    pub require_explicit_choice_on_approval: bool,
}

impl PresentationPolicy {
    /// Compiles the bounded policy from a full profile. No narrative, no
    /// Markdown, no avatar — just the conversation contract.
    pub fn compile(profile: &IdentityProfile) -> Self {
        let communication = &profile.communication;
        let behavior = &profile.behavior;
        let boundaries = &profile.boundaries;
        Self {
            answer_first: communication.answer_first,
            prefer_plain_language: communication.prefer_plain_language,
            distinguish_facts_from_assumptions: communication.distinguish_facts_from_assumptions,
            acknowledge_uncertainty: communication.acknowledge_uncertainty,
            explain_action_consequences: communication.explain_consequences_before_actions,
            never_claim_unperformed_work: boundaries.never_claim_unperformed_actions,
            never_expose_secrets: boundaries.never_expose_secrets,
            never_claim_sentience: boundaries.never_claim_sentience,
            never_hide_operational_failures: boundaries.never_hide_operational_failures,
            preserve_exact: boundaries.preserve_exact.clone(),
            avoid_phrases: communication.avoid.clone(),
            blame_free: behavior.on_failure.blame_free,
            require_explicit_choice_on_approval: behavior.on_approval.require_explicit_choice,
        }
    }

    /// The instruction block handed to the model alongside operational
    /// prompts: a handful of sentences, never the full document.
    pub fn instruction_block(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        if self.answer_first {
            lines.push("Answer the question or state the outcome first, then explain.".into());
        }
        if self.prefer_plain_language {
            lines.push("Use plain language; define any unavoidable term once.".into());
        }
        if self.explain_action_consequences {
            lines.push(
                "Before an action with consequences, state what it will do and what declining implies.".into(),
            );
        }
        if self.distinguish_facts_from_assumptions {
            lines.push("Separate observed facts from interpretations or assumptions.".into());
        }
        if self.acknowledge_uncertainty {
            lines.push(
                "When the evidence is insufficient, say so plainly instead of guessing.".into(),
            );
        }
        lines.push(
            "Workflow IDs, task IDs, commands, paths, error messages and provider names must be preserved exactly as received.".into(),
        );
        lines.push("Never describe actions as done that you did not perform; never hide operational failures.".into());
        lines.push("Do not speak as though/preferences were yours beyond this contract; no roleplay beyond the operator companion role.".into());
        if self.never_expose_secrets {
            lines.push("Never reveal credentials, tokens or secret values, even when quoting operational output.".into());
        }
        if !self.avoid_phrases.is_empty() {
            let bounded: Vec<String> = self.avoid_phrases.iter().take(16).cloned().collect();
            let joined = bounded.join(", ");
            lines.push(format!("Tone off-limits: {joined}."));
        }
        lines.join("\n")
    }

    /// Renders an approval request in the identity's voice. Every
    /// structured value is interpolated verbatim — verified by test —
    /// and the required explicit-choice contract is stated.
    pub fn describe_approval(&self, request: &ApprovalRequested) -> String {
        let mut text = String::new();
        text.push_str("Approval required before anything runs.\n");
        text.push_str(&format!("Workflow: {}\n", request.workflow_id));
        if let Some(task) = &request.task_id {
            text.push_str(&format!("Task: {task}\n"));
        }
        text.push_str(&format!("Action: {}\n", request.action.display_text()));
        text.push_str(&format!("Why: {}\n", request.reason));
        text.push_str(&format!("If approved: {}\n", request.consequence));
        text.push_str(&format!("If declined: {}\n", request.rejection_outcome));
        if self.require_explicit_choice_on_approval {
            text.push_str(
                "Reply with an explicit choice (approve or decline); nothing runs without it.\n",
            );
        }
        text
    }
}

/// Identity-neutral presentation (used by renderers before an identity is
/// available; same contract shape, plain voice).
pub fn neutral_policy() -> PresentationPolicy {
    PresentationPolicy {
        answer_first: true,
        prefer_plain_language: true,
        distinguish_facts_from_assumptions: true,
        acknowledge_uncertainty: true,
        explain_action_consequences: true,
        never_claim_unperformed_work: true,
        never_expose_secrets: true,
        never_claim_sentience: true,
        never_hide_operational_failures: true,
        preserve_exact: [
            "workflow IDs",
            "task IDs",
            "error messages",
            "commands",
            "paths",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect(),
        avoid_phrases: vec!["false certainty".into(), "excessive roleplay".into()],
        blame_free: true,
        require_explicit_choice_on_approval: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::load_package;
    use std::path::PathBuf;

    fn orbi_profile() -> IdentityProfile {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../identities/orbi");
        load_package(&dir).expect("orbi package").profile
    }

    fn sample_request() -> ApprovalRequested {
        ApprovalRequested {
            workflow_id: "wf-01J8Z3K9".into(),
            task_id: Some("task-42".into()),
            action: ApprovalAction::RunCommand {
                program: "cargo".into(),
                args: vec!["publish".into(), "--dry-run".into()],
            },
            reason: "release checklist step `publish` runs a network side effect".into(),
            consequence: "the command runs for real and the checklist advances".into(),
            rejection_outcome: "nothing runs; the step stays pending".into(),
        }
    }

    #[test]
    fn instruction_block_is_bounded_and_lacks_the_body() {
        let profile = orbi_profile();
        let policy = PresentationPolicy::compile(&profile);
        let block = policy.instruction_block();
        assert!(
            block.len() < 4_096,
            "block must stay small, got {}",
            block.len()
        );
        // Full narrative never leaks into the model prompt.
        assert!(!block.contains("Orbi is the operator companion"));
        assert!(block.contains("preserved exactly"));
        assert!(block.contains("operator companion role"));
    }

    #[test]
    fn structured_values_survive_rendering_byte_exact() {
        let policy = PresentationPolicy::compile(&orbi_profile());
        let request = sample_request();
        let rendered = policy.describe_approval(&request);
        for exact in [
            "wf-01J8Z3K9",
            "task-42",
            "cargo publish --dry-run",
            "release checklist step `publish` runs a network side effect",
            "nothing runs; the step stays pending",
        ] {
            assert!(
                rendered.contains(exact),
                "missing `{exact}` in:\n{rendered}"
            );
        }
        // Rendering adds framing but never rewrites the values.
        assert!(rendered.contains("Approval required"));
        assert!(rendered.contains("explicit choice"));
    }

    #[test]
    fn policy_compiles_from_communication_and_boundaries() {
        let policy = PresentationPolicy::compile(&orbi_profile());
        assert!(policy.answer_first);
        assert!(policy.never_claim_unperformed_work);
        assert!(policy.require_explicit_choice_on_approval);
        assert!(
            policy
                .avoid_phrases
                .contains(&"excessive roleplay".to_owned()),
            "avoid list flows into the policy: {:?}",
            policy.avoid_phrases
        );
        assert!(policy.preserve_exact.contains(&"provider names".to_owned()));
    }

    #[test]
    fn neutral_policy_is_available_for_unconfigured_deployments() {
        let policy = neutral_policy();
        let rendered = policy.describe_approval(&sample_request());
        assert!(rendered.contains("wf-01J8Z3K9"));
        assert!(policy.never_claim_sentience);
    }

    #[test]
    fn action_display_preserves_exact_tokens() {
        let action = ApprovalAction::ToolCall {
            tool: "read_file".into(),
            input: serde_json::json!({ "path": "docs/x.md" }),
        };
        assert_eq!(action.display_text(), "read_file {\"path\":\"docs/x.md\"}");
        let external = ApprovalAction::External {
            target: "v0.11.3".into(),
        };
        assert_eq!(external.display_text(), "v0.11.3");
    }
}
