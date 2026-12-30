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

/// Where in its input a tool has the real one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged, deny_unknown_fields, rename_all = "camelCase")]
pub enum Wrap {
    /// It runs one tool.
    One {
        /// The field with the name of the tool, without the server.
        tool: String,
        /// The field with the input of the tool.
        input: String,
    },
    /// It runs a script, and its server refuses every tool that the call
    /// does not name.
    Several {
        /// The field with the list of names, without the server.
        tools: String,
    },
}

/// So many tools one call may name and still be allowed for good.
const MOST_NAMED: usize = 50;

/// What the extensions say about such tools, by `server.tool`.
#[derive(Debug, Clone, Default)]
pub struct Wraps {
    pub tools: BTreeMap<String, Wrap>,
    /// Tools that do several things in one call, such as a script.
    pub each_time: BTreeSet<String>,
}

impl Wraps {
    /// The real tool and its input. `None` for an ordinary tool, for one
    /// that runs several, and when the call does not say it.
    pub fn open(&self, tool: &str, input: &Value) -> Option<(String, Value)> {
        let Wrap::One {
            tool: name,
            input: field,
        } = self.tools.get(tool)?
        else {
            return None;
        };
        let (server, _) = tool.split_once('.')?;
        let real = input[name].as_str().filter(|name| !name.is_empty())?;
        let input = input.get(field).cloned();
        // With the server in front it is never taken for a built-in tool.
        Some((
            format!("{server}.{real}"),
            input.unwrap_or_else(|| json!({})),
        ))
    }

    /// The real tools of a call that runs several. `None` for every other
    /// tool, `Some(None)` when the call does not name them properly.
    pub fn several(&self, tool: &str, input: &Value) -> Option<Option<BTreeSet<String>>> {
        let Wrap::Several { tools } = self.tools.get(tool)? else {
            return None;
        };
        let named = tool.split_once('.').and_then(|(server, _)| {
            let names = input[tools].as_array()?;
            let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
            let names = names.iter().map(|name| {
                let name = name.as_str().filter(|name| !name.is_empty())?;
                // The person reads them on the card.
                name.chars().all(plain).then(|| format!("{server}.{name}"))
            });
            let names = names.collect::<Option<BTreeSet<_>>>()?;
            (1..=MOST_NAMED).contains(&names.len()).then_some(names)
        });
        Some(named)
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
    pub fn asks_each_time(&self, tool: &str, input: &Value) -> bool {
        self.each_time.contains(tool)
            || match self.several(tool, input) {
                Some(named) => named.is_none(),
                None => self.tools.contains_key(tool),
            }
    }

    /// The strictest of `outer`, about the tool that is called, and what
    /// `rules` say about every real one.
    async fn decide<F: Future<Output = Decision>>(
        &self,
        (tool, input): (&str, &Value),
        outer: Decision,
        rules: impl Fn(String, Value) -> F,
    ) -> Decision {
        if let Some((tool, input)) = self.open(tool, input) {
            return stricter(outer, rules(tool, input).await);
        }
        match self.several(tool, input) {
            Some(Some(names)) => {
                let mut strictest = outer;
                for name in names {
                    // What each one gets is only known once the script runs.
                    strictest = stricter(strictest, rules(name, json!({})).await);
                }
                strictest
            }
            // It could be any tool behind the server, also a denied one.
            Some(None) => stricter(outer, Decision::Ask),
            None => outer,
        }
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
        let real = async |tool: String, input: Value| {
            self.rules.authorize(&tool, side_effect, &input).await
        };
        self.wraps.decide((tool, input), outer, real).await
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
        let real = async |tool: String, input: Value| {
            let real = PermissionRequest {
                tool,
                input,
                ..request.clone()
            };
            self.rules.evaluate(&real).await
        };
        let call = (&*request.tool, &request.input);
        self.wraps.decide(call, outer, real).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_policy::{McpToolPolicy, McpToolRules};

    fn wraps() -> Arc<Wraps> {
        let read = |wrap| serde_json::from_value::<Wrap>(wrap).unwrap();
        let one = read(json!({ "tool": "name", "input": "arguments" }));
        let several = read(json!({ "tools": "tools" }));
        assert!(serde_json::from_value::<Wrap>(json!({ "tools": "a", "tool": "b" })).is_err());
        Arc::new(Wraps {
            tools: BTreeMap::from([
                ("gate.call".to_owned(), one),
                ("gate.program".to_owned(), several),
            ]),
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
        let asks = |tool| wraps.asks_each_time(tool, &json!({}));
        assert!(asks("gate.call") && asks("gate.script") && asks("gate.program"));
        assert!(!asks("gate.notion__add"));
    }

    // spec: extensions.R-024
    #[test]
    fn a_script_is_about_the_tools_it_names() {
        let wraps = wraps();
        let named = |tools: Value| {
            let input = json!({ "tools": tools, "code": "1" });
            let named = wraps.several("gate.program", &input).unwrap();
            assert_eq!(
                wraps.asks_each_time("gate.program", &input),
                named.is_none()
            );
            named.map(|names| names.into_iter().collect::<Vec<_>>())
        };
        let two = named(json!(["notion__find", "notion__add", "notion__find"]));
        assert_eq!(two.unwrap(), ["gate.notion__add", "gate.notion__find"]);
        // Nothing that could hide a tool from the person is taken.
        for tools in [
            json!(null),
            json!([]),
            json!("notion__add"),
            json!(["notion__add", 1]),
            json!(["notion__add", ""]),
            json!(["notion__add\nnothing else"]),
            json!(
                (0..=MOST_NAMED)
                    .map(|n| format!("a__{n}"))
                    .collect::<Vec<_>>()
            ),
        ] {
            assert_eq!(named(tools.clone()), None, "{tools}");
        }
        assert_eq!(wraps.several("gate.call", &json!({ "tools": ["a"] })), None);
    }

    // spec: extensions.R-024
    #[tokio::test]
    async fn the_strictest_rule_of_a_script_counts() {
        let (allow, ask, deny) = (Decision::Allow, Decision::Ask, Decision::Deny);
        let tools = [
            ("gate.program", allow),
            ("gate.notion__find", allow),
            ("gate.notion__drop", deny),
        ];
        let tools = tools.map(|(name, decision)| (name.to_owned(), decision));
        let rules = McpToolRules::new(None, Vec::new(), tools.into_iter().collect());
        let gate = OpenedGate {
            wraps: wraps(),
            rules: Arc::new(McpToolPolicy::new(rules, Decision::Ask)),
        };
        for (tools, expected) in [
            (json!(["notion__find"]), allow),
            (json!(["notion__find", "notion__add"]), ask),
            (json!(["notion__add", "notion__drop"]), deny),
            // Not named: it could be the denied one.
            (json!(null), ask),
        ] {
            let input = json!({ "tools": tools, "code": "1" });
            let decision = gate.authorize("gate.program", SideEffect::Network, &input);
            assert_eq!(decision.await, expected, "{tools}");
        }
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
