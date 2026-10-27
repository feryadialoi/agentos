//! Central command registry (handoff §5): one typed description of the
//! gateway's slash-command surface, shared by every adapter. Adapters
//! serialize to their platform's shapes; the registration flow diffs
//! desired against registered and updates only on change.
//!
//! Phase 1 scope: one top-level `agentos` group exposing the read-only
//! command set. State-changing commands join as the intervention phases
//! land (they bring confirmation rules this registry will also carry).

use serde_json::{Value, json};

/// One command option. `autocomplete` marks dynamic value sourcing (ids
/// resolved at interaction time, filtered to what the caller may use).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOption {
    pub name: &'static str,
    pub description: &'static str,
    pub autocomplete: bool,
}

/// One subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubCommandSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub options: Vec<CommandOption>,
}

/// A top-level command group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandGroupSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub subcommands: Vec<SubCommandSpec>,
}

/// The canonical `/agentos` group.
pub fn agentos_group() -> CommandGroupSpec {
    CommandGroupSpec {
        name: "agentos",
        description: "AgentOS gateway — read-only operational command set (phase 1)",
        subcommands: vec![
            SubCommandSpec {
                name: "status",
                description: "Gateway readiness summary",
                options: vec![],
            },
            SubCommandSpec {
                name: "workflows",
                description: "Recent workflows being executed by the team",
                options: vec![],
            },
            SubCommandSpec {
                name: "workflow",
                description: "Inspect one workflow in detail",
                options: vec![CommandOption {
                    name: "id",
                    description: "The workflow id to inspect",
                    autocomplete: true,
                }],
            },
            SubCommandSpec {
                name: "approvals",
                description: "Pending approvals, optionally scoped to a workflow",
                options: vec![CommandOption {
                    name: "workflow",
                    description: "Scope to one workflow",
                    autocomplete: true,
                }],
            },
            SubCommandSpec {
                name: "help",
                description: "List gateway commands",
                options: vec![],
            },
        ],
    }
}

impl CommandGroupSpec {
    /// Discord payload shape (SUB_COMMAND options; STRING value type).
    pub fn to_discord_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "options": self.subcommands.iter()
                .map(|sub| json!({
                    "name": sub.name,
                    "description": sub.description,
                    "type": 1, // SUB_COMMAND
                    "options": sub.options.iter()
                        .map(|opt| json!({
                            "name": opt.name,
                            "description": opt.description,
                            "type": 3, // STRING
                            "autocomplete": opt.autocomplete,
                        }))
                        .collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>(),
        })
    }

    /// Canonical fingerprint for diff-sync: registry-order subcommand
    /// names, descriptions, and option shapes.
    pub fn canonical(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "subcommands": self.subcommands.iter()
                .map(|sub| json!({
                    "name": sub.name,
                    "description": sub.description,
                    "options": sub.options.iter()
                        .map(|opt| json!({
                            "name": opt.name,
                            "autocomplete": opt.autocomplete,
                        }))
                        .collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_covers_the_phase1_readonly_set() {
        let group = agentos_group();
        let names: Vec<_> = group.subcommands.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            ["status", "workflows", "workflow", "approvals", "help"]
        );
    }

    #[test]
    fn discord_json_spreads_subcommands_and_autocomplete() {
        let payload = agentos_group().to_discord_json();
        assert_eq!(payload["name"], "agentos");
        let subs = payload["options"].as_array().expect("subcommands");
        assert_eq!(subs[0]["type"], 1, "SUB_COMMAND");
        let inspect = subs
            .iter()
            .find(|s| s["name"] == "workflow")
            .expect("workflow");
        assert_eq!(inspect["options"][0]["autocomplete"], true);
        assert_eq!(subs[0]["options"].as_array().expect("empty").len(), 0);
    }
}
