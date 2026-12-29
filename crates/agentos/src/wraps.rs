//! Tools that run another tool, such as the one of a gateway that takes the
//! name of the real tool as an argument. Rules, cards and grants are about
//! the real one.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use agentos_codemode::{GateRef, McpCallGate};
use agentos_core::permission::{Decision, PermissionPolicy, PermissionRequest};
use agentos_core::tool::SideEffect;
use serde::Deserialize;
use serde_json::{Value, json};

/// Where in its input a tool has the real tool.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Wrap {
    /// The field with the name of the tool, without the server.
    pub tool: String,
    /// The field with the input of the tool.
    pub input: String,
}

/// What the extensions say about such tools, by `server.tool`.
#[derive(Debug, Clone, Default)]
pub struct Wraps {
    pub tools: BTreeMap<String, Wrap>,
    /// Tools that do several things in one call, such as a script.
    pub each_time: BTreeSet<String>,
}

impl Wraps {
    /// The real tool and its input. `None` for an ordinary tool, and when
    /// the call does not say it.
    pub fn open(&self, tool: &str, input: &Value) -> Option<(String, Value)> {
        let wrap = self.tools.get(tool)?;
        let (server, _) = tool.split_once('.')?;
        let real = input[&wrap.tool].as_str().filter(|name| !name.is_empty())?;
        let input = input.get(&wrap.input).cloned();
        // With the server in front it is never taken for a built-in tool.
        Some((
            format!("{server}.{real}"),
            input.unwrap_or_else(|| json!({})),
        ))
    }

    /// The request about the real tool.
    pub fn open_request(&self, request: &PermissionRequest) -> PermissionRequest {
        let mut request = request.clone();
        if let Some((tool, input)) = self.open(&request.tool, &request.input) {
            (request.tool, request.input) = (tool, input);
        }
        request
    }

    /// Whether a person must answer for each call of `tool`, as it stands
    /// in an opened request.
    pub fn asks_each_time(&self, tool: &str) -> bool {
        self.each_time.contains(tool) || self.tools.contains_key(tool)
    }
}

/// The stricter of the two.
fn stricter(one: Decision, other: Decision) -> Decision {
    match (one, other) {
        (Decision::Deny, _) | (_, Decision::Deny) => Decision::Deny,
        (Decision::Ask, _) | (_, Decision::Ask) => Decision::Ask,
        _ => Decision::Allow,
    }
}

/// Decides about the tool that is called and the real one.
pub struct OpenedGate {
    pub wraps: Arc<Wraps>,
    pub rules: GateRef,
}

#[async_trait::async_trait]
impl McpCallGate for OpenedGate {
    async fn authorize(&self, tool: &str, side_effect: SideEffect, input: &Value) -> Decision {
        let outer = self.rules.authorize(tool, side_effect, input).await;
        match self.wraps.open(tool, input) {
            Some((tool, input)) => {
                let real = self.rules.authorize(&tool, side_effect, &input).await;
                stricter(outer, real)
            }
            None => outer,
        }
    }
}

/// The same for tools that the model calls without a script.
pub struct OpenedPolicy {
    pub wraps: Arc<Wraps>,
    pub rules: Arc<dyn PermissionPolicy>,
}

#[async_trait::async_trait]
impl PermissionPolicy for OpenedPolicy {
    async fn evaluate(&self, request: &PermissionRequest) -> Decision {
        let outer = self.rules.evaluate(request).await;
        let real = self.wraps.open_request(request);
        match real.tool == request.tool {
            true => outer,
            false => stricter(outer, self.rules.evaluate(&real).await),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_policy::{McpToolPolicy, McpToolRules};

    fn wraps() -> Arc<Wraps> {
        let wrap = Wrap {
            tool: "name".into(),
            input: "arguments".into(),
        };
        Arc::new(Wraps {
            tools: BTreeMap::from([("gate.call".to_owned(), wrap)]),
            each_time: BTreeSet::from(["gate.script".to_owned()]),
        })
    }

    // spec: extensions.R-020
    #[test]
    fn a_call_is_about_the_real_tool() {
        let wraps = wraps();
        let input = json!({ "name": "notion__add", "arguments": { "title": "x" } });
        let opened = wraps.open("gate.call", &input).unwrap();
        assert_eq!(
            opened,
            ("gate.notion__add".to_owned(), json!({ "title": "x" }))
        );
        // The name of a built-in tool stays one of the server.
        let shell = wraps.open("gate.call", &json!({ "name": "shell" }));
        assert_eq!(shell, Some(("gate.shell".to_owned(), json!({}))));
        assert_eq!(wraps.open("gate.other", &input), None);
        assert_eq!(wraps.open("gate.call", &json!({ "name": 1 })), None);
        // Nothing to allow for good when it is not said, or for a script.
        assert!(wraps.asks_each_time("gate.call") && wraps.asks_each_time("gate.script"));
        assert!(!wraps.asks_each_time("gate.notion__add"));
    }

    // spec: extensions.R-021
    #[tokio::test]
    async fn the_stricter_rule_counts() {
        let rules = |tools: &[(&str, Decision)]| {
            let tools = tools.iter().map(|(name, d)| ((*name).to_owned(), *d));
            let rules = McpToolRules::new(None, Vec::new(), tools.collect());
            OpenedGate {
                wraps: wraps(),
                rules: Arc::new(McpToolPolicy::new(rules, Decision::Ask)),
            }
        };
        let decide = async |gate: OpenedGate| {
            let input = json!({ "name": "notion__add", "arguments": {} });
            gate.authorize("gate.call", SideEffect::Network, &input)
                .await
        };
        let (allow, deny) = (Decision::Allow, Decision::Deny);
        let denied = rules(&[("gate.call", allow), ("gate.notion__*", deny)]);
        assert_eq!(decide(denied).await, deny);
        let outer = rules(&[("gate.call", deny), ("gate.notion__add", allow)]);
        assert_eq!(decide(outer).await, deny);
        let half = rules(&[("gate.notion__add", allow)]);
        assert_eq!(decide(half).await, Decision::Ask);
        let both = rules(&[("gate.*", allow)]);
        assert_eq!(decide(both).await, allow);
    }
}
