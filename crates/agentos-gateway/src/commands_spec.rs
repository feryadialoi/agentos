//! Central command registry (handoff §5): one typed description of the
//! gateway's slash-command surface, shared by every adapter. Adapters
//! serialize to their platform's shapes; the registration flow diffs
//! desired against registered and updates only on change.
//!
//! Shape: flat top-level commands (`/status`, `/workflows`, …) plus the
//! `/mcp` management group. State-changing commands carry their
//! authorization expectations in [`crate::domain::GatewayCommand`].

use serde_json::{Value, json};

use crate::i18n::Catalog;

/// One command option. `autocomplete` marks dynamic value sourcing (ids
/// resolved at interaction time, filtered to what the caller may use).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOption {
    pub name: &'static str,
    pub description: String,
    pub autocomplete: bool,
}

/// One subcommand (of the `/mcp` group).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubCommandSpec {
    pub name: &'static str,
    pub description: String,
    pub options: Vec<CommandOption>,
}

/// One top-level command. `options` carries string parameters directly;
/// `subcommands` (Discord SUB_COMMAND options) turns it into a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopCommandSpec {
    pub name: &'static str,
    pub description: String,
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
/// management group. Descriptions come from the message catalog
/// (`command.*` ids, at most 100 characters each).
pub fn command_set(catalog: &Catalog) -> Vec<TopCommandSpec> {
    let text = |id: &str| catalog.text(id);
    vec![
        TopCommandSpec {
            name: "status",
            description: text("command.status.description"),
            options: vec![],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "workflows",
            description: text("command.workflows.description"),
            options: vec![],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "workflow",
            description: text("command.workflow.description"),
            options: vec![CommandOption {
                name: "id",
                description: text("command.workflow.option.id"),
                autocomplete: true,
            }],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "workflow-cancel",
            description: text("command.workflow_cancel.description"),
            options: vec![CommandOption {
                name: "id",
                description: text("command.workflow_cancel.option.id"),
                autocomplete: true,
            }],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "approvals",
            description: text("command.approvals.description"),
            options: vec![CommandOption {
                name: "workflow",
                description: text("command.approvals.option.workflow"),
                autocomplete: true,
            }],
            subcommands: vec![],
        },
        mcp_command(catalog),
        TopCommandSpec {
            name: "skills",
            description: text("command.skills.description"),
            options: vec![
                CommandOption {
                    name: "name",
                    description: text("command.skills.option.name"),
                    autocomplete: true,
                },
                CommandOption {
                    name: "page",
                    description: text("command.skills.option.page"),
                    autocomplete: false,
                },
            ],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "skill",
            description: text("command.skill.description"),
            options: vec![
                CommandOption {
                    name: "name",
                    description: text("command.skill.option.name"),
                    autocomplete: true,
                },
                CommandOption {
                    name: "request",
                    description: text("command.skill.option.request"),
                    autocomplete: false,
                },
            ],
            subcommands: vec![],
        },
        TopCommandSpec {
            name: "auto",
            description: text("command.auto.description"),
            options: vec![],
            subcommands: [
                ("on", "command.auto.on.description"),
                ("off", "command.auto.off.description"),
                ("log", "command.auto.log.description"),
                ("report", "command.auto.report.description"),
            ]
            .map(|(name, description)| SubCommandSpec {
                name,
                description: text(description),
                options: vec![],
            })
            .into(),
        },
        TopCommandSpec {
            name: "help",
            description: text("command.help.description"),
            options: vec![],
            subcommands: vec![],
        },
    ]
}

/// The `/mcp` management group: operators manage servers from chat.
pub fn mcp_command(catalog: &Catalog) -> TopCommandSpec {
    let text = |id: &str| catalog.text(id);
    let server = || CommandOption {
        name: "name",
        description: text("command.mcp.option.name"),
        autocomplete: true,
    };
    TopCommandSpec {
        name: "mcp",
        description: text("command.mcp.description"),
        options: vec![],
        subcommands: vec![
            SubCommandSpec {
                name: "list",
                description: text("command.mcp.list.description"),
                options: vec![],
            },
            SubCommandSpec {
                name: "show",
                description: text("command.mcp.show.description"),
                options: vec![server()],
            },
            SubCommandSpec {
                name: "tools",
                description: text("command.mcp.tools.description"),
                options: vec![server()],
            },
            SubCommandSpec {
                name: "reconnect",
                description: text("command.mcp.reconnect.description"),
                options: vec![server()],
            },
            SubCommandSpec {
                name: "toggle",
                description: text("command.mcp.toggle.description"),
                options: vec![server()],
            },
            SubCommandSpec {
                name: "login",
                description: text("command.mcp.login.description"),
                options: vec![server()],
            },
            SubCommandSpec {
                name: "logout",
                description: text("command.mcp.logout.description"),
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
        let names: Vec<_> = command_set(&Catalog::english())
            .iter()
            .map(|c| c.name)
            .collect();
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
                "auto",
                "help"
            ]
        );
        let mcp = mcp_command(&Catalog::english());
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
        let workflow = command_set(&Catalog::english())
            .into_iter()
            .find(|c| c.name == "workflow")
            .expect("workflow");
        let payload = workflow.to_discord_json();
        assert_eq!(payload["name"], "workflow");
        let options = payload["options"].as_array().expect("options");
        assert_eq!(options[0]["type"], 3, "STRING option");
        assert_eq!(options[0]["autocomplete"], true);

        let mcp = mcp_command(&Catalog::english()).to_discord_json();
        let options = mcp["options"].as_array().expect("options");
        assert_eq!(options[0]["type"], 1, "SUB_COMMAND");
        assert_eq!(options[0]["name"], "list");
        let show = options.iter().find(|s| s["name"] == "show").expect("show");
        assert_eq!(show["options"][0]["autocomplete"], true);
    }
}
