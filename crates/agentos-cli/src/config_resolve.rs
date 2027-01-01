//! Configuration resolution for the CLI: JSONC file + env + flags.
//!
//! Precedence (highest first): CLI flags → environment → config file →
//! defaults. This module produces a resolved snapshot the command layer
//! consumes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentos::Config;
use agentos::config::{MascotColor, PermissionCards, ToolCallView};
use agentos::policies::Decision;

/// Resolved configuration snapshot after precedence application.
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub agent_name: String,
    /// What the agent calls the person at this machine. A server, which
    /// talks to others, has none.
    pub user_nickname: Option<String>,
    /// `theme`: the colors of the terminal chat.
    pub theme: Option<String>,
    /// `toolCalls`: how much of each one shows there.
    pub tool_calls: ToolCallView,
    /// `permissionCards`: how it asks there before a tool runs.
    pub permission_cards: PermissionCards,
    /// `mascotColor`: the color of the dragon there.
    pub mascot_color: MascotColor,
    /// `agent.profile`: which base system prompt the agent gets.
    pub agent_profile: agentos::config::AgentProfile,
    /// `agent.finish_check`: must pass before a run that changed files ends.
    pub finish_check: Option<String>,
    pub model: Option<String>,
    /// `fallback_models`: tried in order when `model` fails.
    pub fallback_models: Vec<String>,
    /// `fallback_cooldown_seconds`; `None` keeps the builder default.
    pub fallback_cooldown: Option<std::time::Duration>,
    pub workspace: PathBuf,
    /// `--max-turns` or `agent.max_turns`; `None` is no limit.
    pub max_turns: Option<u32>,
    /// `--nickname`: the name of the agent in this chat only.
    pub nickname: Option<String>,
    /// The options for the look of this chat, for the command that opens it
    /// again.
    pub started_with: Vec<String>,
    pub permission_default: Decision,
    pub tool_permissions: HashMap<String, Decision>,
    /// `[permissions.mcp]` rules resolved for the Code Mode gate
    /// (ADR 0036): exact ids, flag patterns, server rules.
    pub mcp_rules: agentos::mcp_policy::McpToolRules,
    pub remember_approvals: bool,
    /// `permissions.mode` and `permissions.reviewer_model`. Without a mode
    /// a chat of the person is in auto mode ([`Self::chat_mode`]), and
    /// everything else asks.
    pub auto_mode: Option<agentos::auto_mode::Mode>,
    pub reviewer_model: Option<String>,
    pub sessions_enabled: bool,
    pub session_db: PathBuf,
    /// Production PostgreSQL URL. `None` keeps the SQLite local default.
    pub session_database_url: Option<String>,
    pub skills_enabled: bool,
    pub use_global_skills: bool,
    /// Extra skill roots from `[skills].directories` (precedence after the
    /// built-in workspace root and before the global root).
    pub skill_directories: Vec<PathBuf>,
    pub mcp_servers: std::collections::BTreeMap<String, agentos::config::McpServerEntry>,
    /// None until [`ResolvedConfig::with_extensions`].
    pub extensions: agentos::extensions::Extensions,
    /// None until then either.
    pub hooks: Arc<agentos::hooks::HookSet>,
    pub compaction: Option<String>,
    pub compaction_soft_tokens: Option<u64>,
    /// v0.7: byte-exact unchanged-read elision for `read_file`.
    pub read_file_elide_unchanged: bool,
    /// Subagent runtime; `None` when `[agents]` is empty or disabled.
    pub agents: Option<AgentsRuntime>,
    /// Named provider instances from configuration.
    pub providers: std::collections::BTreeMap<String, agentos::config::ProviderEntry>,
    /// Operator companion identity package (`[identity].package`),
    /// resolved against the config source root.
    pub identity_package: Option<PathBuf>,
    /// `--settings`: what a program gave this chat.
    pub given: Arc<Given>,
}

/// `--settings`: what the program that opens a chat gives it, for that chat
/// only. In the form of the configuration file, which it does not change.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct Given {
    pub hooks: agentos::hooks::HookGroups,
    pub mcp_servers: std::collections::BTreeMap<String, agentos::config::McpServerEntry>,
    pub permissions: GivenPermissions,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GivenPermissions {
    pub mode: Option<agentos::auto_mode::Mode>,
}

impl Given {
    /// Reads `text`, which is the settings or the path of a file with them.
    pub fn read(text: &str) -> Result<Self, String> {
        let text = match text.trim_start().starts_with('{') {
            true => text.to_owned(),
            false => std::fs::read_to_string(text).map_err(|e| format!("{text}: {e}"))?,
        };
        json5::from_str(&text).map_err(|e| e.to_string())
    }
}

/// Runtime-level agent registry knobs pulled out of `[agents]`.
#[derive(Debug, Clone, Default)]
pub struct AgentsRuntime {
    pub max_concurrent: usize,
    pub max_depth: u8,
    /// Spec name → entry.
    pub specs: std::collections::BTreeMap<String, agentos::config::AgentEntry>,
}

impl ResolvedConfig {
    /// With the extensions of the person at this computer. Not for a server,
    /// where several people talk to the agent.
    #[must_use]
    pub fn with_extensions(mut self) -> Self {
        let mut hooks = agentos::hooks::HookSet::load(&self.workspace);
        hooks.add(self.given.hooks.clone(), "--settings");
        self.hooks = Arc::new(hooks);
        self.extensions = agentos::extensions::Extensions::load();
        // Who gives the server of a channel brings the messages too. Through
        // both, each would come twice.
        for extension in &mut self.extensions.found {
            let given = |channel: &agentos::extensions::Channel| {
                self.given.mcp_servers.contains_key(&channel.server)
            };
            extension.channel = extension.channel.take().filter(|channel| !given(channel));
        }
        self.extensions.add_servers(&mut self.mcp_servers);
        self
    }

    /// With what `--settings` gives this chat. Before the extensions, whose
    /// servers give way to these.
    #[must_use]
    pub fn with_settings(mut self, given: Arc<Given>) -> Self {
        self.mcp_servers.extend(given.mcp_servers.clone());
        self.auto_mode = given.permissions.mode.or(self.auto_mode);
        self.given = given;
        self
    }

    /// The mode of a chat with the person at this computer.
    pub fn chat_mode(&self) -> agentos::auto_mode::Mode {
        self.auto_mode.unwrap_or(agentos::auto_mode::Mode::Auto)
    }

    /// Resolves from `workspace` (config source) and CLI overrides.
    pub fn resolve(
        workspace: Option<PathBuf>,
        model_flag: Option<String>,
        max_turns_flag: Option<u32>,
        auto_approve: bool,
        remember_flag: bool,
    ) -> Result<Self, String> {
        let workspace = workspace.unwrap_or_else(|| PathBuf::from("."));
        let config = match Config::load(&workspace) {
            Ok(config) => config,
            Err(e) => return Err(format!("config: {e}")),
        };

        let model = model_flag
            .or_else(|| std::env::var("AGENTOS_MODEL").ok())
            .or_else(|| config.model_name());

        let agent_name = config
            .agent
            .as_ref()
            .and_then(|a| a.nickname.clone().or_else(|| a.name.clone()))
            .unwrap_or_else(|| "AgentOS".into());

        let configured = config.agent.as_ref().and_then(|a| a.max_turns);
        let max_turns = max_turns_flag.or(configured);

        let permission_default = match config.base_decision().transpose() {
            Ok(d) => d.unwrap_or(Decision::Ask),
            Err(e) => return Err(e.to_string()),
        };
        let tool_permissions = config.tool_decisions().map_err(|e| e.to_string())?;
        let mcp_rules = config.mcp_permissions().map_err(|e| e.to_string())?;

        let remember_approvals = remember_flag
            || auto_approve
            || config
                .permissions
                .as_ref()
                .and_then(|p| p.remember_approvals)
                .unwrap_or(false);

        let sessions_enabled = config
            .sessions
            .as_ref()
            .and_then(|s| s.enabled)
            .unwrap_or(true);

        let session_db = match std::env::var("AGENTOS_SESSION_DB") {
            Ok(env_path) => PathBuf::from(env_path),
            Err(_) => config
                .sessions
                .as_ref()
                .and_then(|s| s.db.clone())
                .map(|db| resolve_relative(&workspace, &db))
                .unwrap_or_else(|| workspace.join(".agentos").join("sessions.sqlite3")),
        };
        let configured_database_env = config
            .sessions
            .as_ref()
            .and_then(|sessions| sessions.database_url_env.as_deref());
        let session_database_url = match std::env::var("AGENTOS_DATABASE_URL") {
            Ok(url) => Some(url),
            Err(_) => match configured_database_env {
                Some(name) => Some(std::env::var(name).map_err(|_| {
                    format!("sessions.database_url_env names missing environment variable {name:?}")
                })?),
                None => None,
            },
        };

        let skill_directories = config
            .skills
            .as_ref()
            .and_then(|s| s.directories.clone())
            .unwrap_or_default()
            .into_iter()
            .map(|d| match (d.strip_prefix("~/"), std::env::var_os("HOME")) {
                (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
                _ => resolve_relative(&workspace, &d),
            })
            .collect();

        let identity_package = config
            .identity
            .as_ref()
            .and_then(|section| section.package.clone())
            .map(|package| resolve_relative(&workspace, &package));

        Ok(Self {
            user_nickname: config.user.as_ref().and_then(|u| u.nickname.clone()),
            theme: config.theme.clone(),
            tool_calls: config.tool_calls.unwrap_or_default(),
            permission_cards: config.permission_cards.unwrap_or_default(),
            mascot_color: config.mascot_color.unwrap_or_default(),
            agent_name,
            agent_profile: config
                .agent
                .as_ref()
                .and_then(|a| a.profile)
                .unwrap_or_default(),
            finish_check: config.agent.as_ref().and_then(|a| a.finish_check.clone()),
            model,
            fallback_models: config.fallback_models.clone().unwrap_or_default(),
            fallback_cooldown: config
                .fallback_cooldown_seconds
                .map(std::time::Duration::from_secs),
            workspace,
            max_turns,
            nickname: None,
            started_with: Vec::new(),
            permission_default,
            tool_permissions,
            mcp_rules,
            remember_approvals,
            auto_mode: config.permissions.as_ref().and_then(|p| p.mode),
            reviewer_model: config
                .permissions
                .as_ref()
                .and_then(|p| p.reviewer_model.clone()),
            sessions_enabled,
            session_db,
            session_database_url,
            skills_enabled: config
                .skills
                .as_ref()
                .and_then(|s| s.enabled)
                .unwrap_or(true),
            use_global_skills: config
                .skills
                .as_ref()
                .and_then(|s| s.global)
                .unwrap_or(true),
            skill_directories,
            mcp_servers: config
                .mcp
                .as_ref()
                .and_then(|m| m.servers.clone())
                .unwrap_or_default(),
            extensions: agentos::extensions::Extensions::default(),
            hooks: Arc::default(),
            given: Arc::default(),
            compaction: config.context.as_ref().and_then(|c| c.compaction.clone()),
            compaction_soft_tokens: config.context.as_ref().and_then(|c| c.soft_tokens),
            read_file_elide_unchanged: config
                .context
                .as_ref()
                .and_then(|c| c.read_file_elide_unchanged)
                .unwrap_or(false),
            providers: config.providers.unwrap_or_default(),
            identity_package,
            agents: config.agents.as_ref().and_then(|a| {
                let specs = a.list.clone().unwrap_or_default();
                // Present-but-empty or explicitly disabled -> no runtime.
                if specs.is_empty() || a.enabled == Some(false) {
                    return None;
                }
                Some(AgentsRuntime {
                    max_concurrent: a.max_concurrent.unwrap_or(4),
                    max_depth: a.max_depth.unwrap_or(2),
                    specs,
                })
            }),
        })
    }
}

/// Interprets config-declared relative paths against the config source root.
fn resolve_relative(root: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    }
}
