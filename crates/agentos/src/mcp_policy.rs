//! MCP tool policy (ADR 0036): layered `[permissions.mcp]` rules the Code
//! Mode gate consults for every underlying tool call, instead of the
//! session policy built for flat built-in tool names.
//!
//! Precedence is fixed: exact tool id → longest `flag_*` pattern → server
//! rule → `mcp.default`. An unmatched tool takes the session default, and an
//! `ask` default lets `ReadOnly` tools through, exactly like built-in read
//! tools. This resolver only decides: the Code Mode runtime parks the script
//! on `Ask` and asks a human through the run's approval path (ADR 0037).

use agentos_codemode::McpCallGate;
use agentos_core::SideEffect;

use crate::policies::Decision;

/// The `[permissions.mcp]` rule planes. Decisions flow from
/// `Config::mcp_permissions()`; the struct stays a plain lookup table so
/// precedence is one testable function.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpToolRules {
    /// Catch-all for unmatched tools; `None` delegates to the session
    /// default.
    default: Option<Decision>,
    /// Whole-server rule keyed by the namespace before the first dot.
    servers: Vec<(String, Decision)>,
    /// Exact ids (`server.tool`) or trailing-flag patterns
    /// (`server.flag_*`); config order preserved for diffs.
    tools: Vec<(String, Decision)>,
}

impl McpToolRules {
    pub fn new(
        default: Option<Decision>,
        servers: Vec<(String, Decision)>,
        tools: Vec<(String, Decision)>,
    ) -> Self {
        Self {
            default,
            servers,
            tools,
        }
    }

    /// Namespaces a server rule mentions — callers validate these
    /// against the configured servers so typos warn instead of
    /// silently never matching.
    pub fn server_names(&self) -> impl Iterator<Item = &str> {
        self.servers.iter().map(|(name, _)| name.as_str())
    }

    /// First match by the declared precedence; `None` = unmatched.
    /// Public: the CLI validates and the tests speak this vocabulary.
    pub fn decide(&self, id: &str) -> Option<Decision> {
        if let Some((_, decision)) = self.tools.iter().find(|(pattern, _)| pattern == id) {
            return Some(*decision);
        }
        // Flag patterns are trailing wildcards: `gateos.crm_*` matches a
        // prefix. Longest declared prefix wins the tie.
        let flags = self.tools.iter().filter_map(|(pattern, decision)| {
            let prefix = pattern.strip_suffix('*')?;
            if !id.starts_with(prefix) {
                return None;
            }
            Some((prefix.chars().count(), *decision))
        });
        if let Some((_, decision)) = flags.max_by_key(|(length, _)| *length) {
            return Some(decision);
        }
        if let Some((server, _)) = id.split_once('.') {
            if let Some((_, decision)) = self.servers.iter().find(|(name, _)| name == server) {
                return Some(*decision);
            }
        }
        self.default
    }
}

/// The Code Mode gate: one decision per underlying invocation, straight
/// from the rule planes. Deterministic over (id, class, rules); the approval
/// handoff for `Ask` belongs to the runtime that holds the run's context.
#[derive(Debug, Clone)]
pub struct McpToolPolicy {
    rules: McpToolRules,
    session_default: Decision,
}

impl McpToolPolicy {
    pub fn new(rules: McpToolRules, session_default: Decision) -> Self {
        Self {
            rules,
            session_default,
        }
    }

    /// Decision for one underlying call. The read-only pass exists only
    /// under an `ask` default: a `deny` default still denies read-only tools,
    /// as it does for built-ins.
    fn decision(&self, tool: &str, side_effect: SideEffect) -> Decision {
        self.rules
            .decide(tool)
            .unwrap_or(match (self.session_default, side_effect) {
                (Decision::Ask, SideEffect::ReadOnly) => Decision::Allow,
                (default, _) => default,
            })
    }
}

#[async_trait::async_trait]
impl McpCallGate for McpToolPolicy {
    async fn authorize(
        &self,
        tool: &str,
        side_effect: SideEffect,
        _input: &serde_json::Value,
    ) -> Decision {
        self.decision(tool, side_effect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(
        default: Option<Decision>,
        servers: &[(&str, Decision)],
        tools: &[(&str, Decision)],
    ) -> McpToolRules {
        McpToolRules::new(
            default,
            servers
                .iter()
                .map(|(name, decision)| ((*name).into(), *decision))
                .collect(),
            tools
                .iter()
                .map(|(pattern, decision)| ((*pattern).into(), *decision))
                .collect(),
        )
    }

    #[test]
    fn exact_rule_beats_every_plane() {
        let rules = rules(
            Some(Decision::Deny),
            &[("gateos", Decision::Deny)],
            &[("gateos.jev__jev_health", Decision::Allow)],
        );
        assert_eq!(
            rules.decide("gateos.jev__jev_health"),
            Some(Decision::Allow)
        );
    }

    #[test]
    fn longest_flag_wins_over_shorter_flag() {
        let rules = rules(
            None,
            &[],
            &[
                ("gateos.crm_*", Decision::Ask),
                ("gateos.crm_read_*", Decision::Allow),
            ],
        );
        assert_eq!(rules.decide("gateos.crm_read_file"), Some(Decision::Allow));
        assert_eq!(rules.decide("gateos.crm_delete_all"), Some(Decision::Ask));
    }

    #[test]
    fn server_rule_covers_namespaced_ids_but_never_strangers() {
        let server_rule = Decision::Allow;
        let rules = rules(None, &[("gateos", server_rule)], &[]);
        assert_eq!(rules.decide("gateos.jev__jev_health"), Some(server_rule));
        // Segment boundary is real: `gateosx.*` is not the gateos rule.
        assert_eq!(rules.decide("gateosx.jev__jev_health"), None);
    }

    #[test]
    fn mcp_default_catches_all_when_nothing_else_matches() {
        let rules = rules(Some(Decision::Deny), &[], &[]);
        assert_eq!(
            rules.decide("playwright.browser_navigate"),
            Some(Decision::Deny)
        );
    }

    #[test]
    fn missing_rules_fall_to_caller_fallback() {
        assert_eq!(
            rules(None, &[], &[]).decide("playwright.browser_navigate"),
            None
        );
    }

    #[test]
    fn unmatched_read_only_auto_allows_but_side_effecting_asks() {
        let policy = McpToolPolicy::new(rules(None, &[], &[]), Decision::Ask);
        assert_eq!(
            policy.decision("gateos.jev__jev_health", SideEffect::ReadOnly),
            Decision::Allow
        );
        assert_eq!(
            policy.decision("gateos.crm_delete_all", SideEffect::ExternalProcess),
            Decision::Ask
        );
    }

    #[test]
    fn explicit_rules_still_decide_read_only_tools() {
        // A deny rule must stand even for read-only classification: the
        // auto-allow exists only for unmatched tools.
        let policy = McpToolPolicy::new(
            rules(None, &[], &[("gateos.jev__secrets_read", Decision::Deny)]),
            Decision::Ask,
        );
        assert_eq!(
            policy.decision("gateos.jev__secrets_read", SideEffect::ReadOnly),
            Decision::Deny
        );
    }

    #[test]
    fn explicit_ask_asks_even_for_read_only_tools() {
        let policy = McpToolPolicy::new(
            rules(None, &[], &[("gateos.jev__jev_health", Decision::Ask)]),
            Decision::Allow,
        );
        assert_eq!(
            policy.decision("gateos.jev__jev_health", SideEffect::ReadOnly),
            Decision::Ask
        );
        let policy = McpToolPolicy::new(rules(Some(Decision::Ask), &[], &[]), Decision::Allow);
        assert_eq!(
            policy.decision("gateos.jev__jev_health", SideEffect::ReadOnly),
            Decision::Ask,
            "mcp.default is an explicit rule"
        );
    }

    #[test]
    fn unmatched_tools_follow_the_session_default() {
        for side_effect in [SideEffect::ReadOnly, SideEffect::ExternalProcess] {
            let deny = McpToolPolicy::new(rules(None, &[], &[]), Decision::Deny);
            assert_eq!(
                deny.decision("a.b", side_effect),
                Decision::Deny,
                "a deny default has no read-only hole"
            );
            let allow = McpToolPolicy::new(rules(None, &[], &[]), Decision::Allow);
            assert_eq!(allow.decision("a.b", side_effect), Decision::Allow);
        }
    }

    #[test]
    fn tool_deny_beats_a_server_allow_and_rules_beat_the_session_default() {
        let policy = McpToolPolicy::new(
            rules(
                None,
                &[("gateos", Decision::Allow)],
                &[
                    ("gateos.crm_delete", Decision::Deny),
                    ("gateos.billing_*", Decision::Ask),
                ],
            ),
            Decision::Deny,
        );
        let side_effect = SideEffect::ExternalProcess;
        assert_eq!(
            policy.decision("gateos.crm_delete", side_effect),
            Decision::Deny
        );
        assert_eq!(
            policy.decision("gateos.billing_refund", side_effect),
            Decision::Ask
        );
        assert_eq!(
            policy.decision("gateos.crm_read", side_effect),
            Decision::Allow,
            "the server rule beats a deny session default"
        );
    }
}
