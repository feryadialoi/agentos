//! Central command registry (handoff §5): one typed description of the
//! gateway's slash-command surface, shared by every adapter. Adapters
//! serialize to their platform's shapes; the registration flow diffs
//! desired against registered and updates only on change.
//!
//! Shape: flat top-level commands (`/status`, `/workflows`, …) plus the
//! `/mcp` management group. State-changing commands carry their
//! authorization expectations in [`crate::domain::GatewayCommand`].

use serde_json::{Value, json};

/// One command option. `autocomplete` marks dynamic value sourcing (ids
/// resolved at interaction time, filtered to what the caller may use).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOption {
    pub name: &'static str,
    pub description: &'static str,
    pub autocomplete: bool,
}

/// One subcommand (of the `/mcp` group).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubCommandSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub options: Vec<CommandOption>,
}

/// One top-level command. `options` carries string parameters directly;
/// `subcommands` (Discord SUB_COMMAND options) turns it into a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopCommandSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub options: Vec<CommandOption>,
    pub subcommands: Vec<SubCommandSpec>,
}

impl TopCommandSpec {
    pub fn to_discord_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "options": self.options.iter()
                .map(|opt| json!({
                    "name": opt.name,
                    "description": opt.description,
                    "type": 3, // STRING
                    "autocomplete": opt.autocomplete,
                }))
                .chain(self.subcommands.iter().map(|sub| json!({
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
                })))
                .collect::<Vec<_>>(),
        })
    }
}

/// The flat surface (the former `/agentos` group) plus the `/mcp`
/// management group.
pub fn command_set() -> Vec<TopCommandSpec> {
    vec![
        TopCommandSpec {
            name: "status",
            description: "AgentOS gateway status",
            options: vec![],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "workflows",
            description: "Recent workflows being executed by the team",
            options: vec![],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "workflow",
            description: "Inspect one workflow in detail",
            options: vec![CommandOption {
                name: "id",
                description: "The workflow id to inspect",
                autocomplete: true,
            }],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "workflow-cancel",
            description: "Preview cancelling one workflow, then confirm or keep it running",
            options: vec![CommandOption {
                name: "id",
                description: "The workflow id to cancel",
                autocomplete: true,
            }],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "approvals",
            description: "Pending approvals, optionally scoped to a workflow",
            options: vec![CommandOption {
                name: "workflow",
                description: "Scope to one workflow",
                autocomplete: true,
            }],
            subcommands: vec![],
        },
        mcp_command(),
        TopCommandSpec {
            name: "skills",
            description: "List the skills an agent turn can load",
            options: vec![
                CommandOption {
                    name: "name",
                    description: "Filter by skill name or description",
                    autocomplete: true,
                },
                CommandOption {
                    name: "page",
                    description: "Page number",
                    autocomplete: false,
                },
            ],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "skill",
            description: "Start a chat turn that follows one skill",
            options: vec![
                CommandOption {
                    name: "name",
                    description: "The skill to use",
                    autocomplete: true,
                },
                CommandOption {
                    name: "request",
                    description: "What to do with it",
                    autocomplete: false,
                },
            ],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "help",
            description: "List gateway commands",
            options: vec![],
            subcommands: vec![],
        },
    ]
}

/// The `/mcp` management group: operators manage servers from chat.
pub fn mcp_command() -> TopCommandSpec {
    let server = || CommandOption {
        name: "name",
        description: "Configured MCP server name",
        autocomplete: true,
    };
    TopCommandSpec {
        name: "mcp",
        description: "Manage MCP servers (list/show/tools are read-only; changes are operator actions)",
        options: vec![],
        subcommands: vec![
            SubCommandSpec {
                name: "list",
                description: "Configured servers with status and tool counts",
                options: vec![],
            },
            SubCommandSpec {
                name: "show",
                description: "One server's detail (status, last probe, error)",
                options: vec![server()],
            },
            SubCommandSpec {
                name: "tools",
                description: "The tool catalog of a connected server",
                options: vec![server()],
            },
            SubCommandSpec {
                name: "reconnect",
                description: "Force a fresh connection probe (operator)",
                options: vec![server()],
            },
            SubCommandSpec {
                name: "toggle",
                description: "Enable or disable for future runs (operator; confirm button)",
                options: vec![server()],
            },
            SubCommandSpec {
                name: "login",
                description: "Start the OAuth sign-in for a remote server (operator)",
                options: vec![server()],
            },
            SubCommandSpec {
                name: "logout",
                description: "Discard the stored OAuth tokens (operator)",
                options: vec![server()],
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_set_covers_the_flattened_surface() {
        let names: Vec<_> = command_set().iter().map(|c| c.name).collect();
        assert_eq!(
            names,
            [
                "status",
                "workflows",
                "workflow",
                "workflow-cancel",
                "approvals",
                "mcp",
                "skills",
                "skill",
                "help"
            ]
        );
        let mcp = mcp_command();
        let mcp_subs: Vec<_> = mcp.subcommands.iter().map(|s| s.name).collect();
        assert_eq!(
            mcp_subs,
            [
                "list",
                "show",
                "tools",
                "reconnect",
                "toggle",
                "login",
                "logout"
            ]
        );
    }

    #[test]
    fn discord_json_carries_string_options_and_subcommands() {
        let workflow = command_set()
            .into_iter()
            .find(|c| c.name == "workflow")
            .expect("workflow");
        let payload = workflow.to_discord_json();
        assert_eq!(payload["name"], "workflow");
        let options = payload["options"].as_array().expect("options");
        assert_eq!(options[0]["type"], 3, "STRING option");
        assert_eq!(options[0]["autocomplete"], true);

        let mcp = mcp_command().to_discord_json();
        let options = mcp["options"].as_array().expect("options");
        assert_eq!(options[0]["type"], 1, "SUB_COMMAND");
        assert_eq!(options[0]["name"], "list");
        let show = options.iter().find(|s| s["name"] == "show").expect("show");
        assert_eq!(show["options"][0]["autocomplete"], true);
    }
}
