//! TOML configuration with documented precedence.
//!
//! Precedence (highest first), validated before execution:
//! 1. CLI flags (applied by the CLI layer)
//! 2. Environment variables (`AGENTOS_*`)
//! 3. Configuration file (`agentos.toml` or `.agentos/config.toml`)
//! 4. Builder defaults
//!
//! Secrets never appear in configuration; the API key comes from the
//! environment only.

use std::path::Path;

/// Validated configuration sections (all fields optional; `None` falls
/// through the precedence chain).
///
/// ```toml
/// [agent]
/// name = "default"
/// max_turns = 50
///
/// [model]
/// name = "anthropic/claude-sonnet-4-5"
///
/// [workspace]
/// root = "."
///
/// [permissions]
/// default = "ask"              # allow | ask | deny
/// remember_approvals = true
///
/// [permissions.tools]
/// shell = "allow"              # per-tool override
///
/// [sessions]
/// enabled = true
/// db = ".agentos/sessions.sqlite3"
///
/// [server]
/// host = "127.0.0.1"
/// port = 8089
/// api_key = "secret"           # prefer the AGENTOS_API_KEY env over files
///
/// [context]
/// compaction = "sliding"       # none | sliding | summarize
/// soft_tokens = 100000         # compaction trigger threshold
///
/// [skills]
/// enabled = true
/// global = true                # also read ~/.agents/skills
///
/// [mcp.servers.stdio-echo]
/// command = "/path/to/server"
/// args = ["--flag"]
/// env = { "KEY" = "value" }
/// ```
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub agent: Option<AgentSection>,
    pub model: Option<ModelSection>,
    #[serde(rename = "workspace")]
    pub workspace: Option<WorkspaceSection>,
    pub permissions: Option<PermissionsSection>,
    pub sessions: Option<SessionsSection>,
    pub server: Option<ServerSection>,
    pub context: Option<ContextSection>,
    pub skills: Option<SkillsSection>,
    pub mcp: Option<McpSection>,
    pub agents: Option<AgentsSection>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AgentSection {
    pub name: Option<String>,
    pub max_turns: Option<u32>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ModelSection {
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WorkspaceSection {
    pub root: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PermissionsSection {
    pub default: Option<String>,
    pub remember_approvals: Option<bool>,
    pub tools: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SessionsSection {
    pub enabled: Option<bool>,
    pub db: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServerSection {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ContextSection {
    pub compaction: Option<String>,
    pub soft_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SkillsSection {
    pub enabled: Option<bool>,
    pub global: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct McpSection {
    pub servers: Option<std::collections::BTreeMap<String, McpServerEntry>>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct McpServerEntry {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
}

/// The `[agents]` section: subagent identities available for delegation.
///
/// ```toml
/// [agents]
/// max_concurrent = 4
/// max_depth = 2
///
/// [agents.list.explorer]
/// model = "claude-haiku-4-5"
/// system = "You explore code and report facts tersely."
/// max_turns = 16
/// isolation = "shared"        # or "git_worktree"
/// ```
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AgentsSection {
    /// Defaults to true when `agents.list` is non-empty.
    pub enabled: Option<bool>,
    pub max_concurrent: Option<usize>,
    pub max_depth: Option<u8>,
    /// Identity name → entry.
    pub list: Option<std::collections::BTreeMap<String, AgentEntry>>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AgentEntry {
    pub model: Option<String>,
    pub system: Option<String>,
    pub tools: Option<Vec<String>>,
    pub max_turns: Option<u32>,
    /// `shared` (default) or `git_worktree`.
    pub isolation: Option<String>,
}

/// Parse/serialization errors surfaced by [`Config::from_str`]-style loaders.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading config file {0:?}: {1}")]
    Read(std::path::PathBuf, std::io::Error),
    #[error("parsing config: {0}")]
    Parse(toml::de::Error),
    #[error("invalid permission name {0:?}; expected allow, ask or deny")]
    InvalidPermission(String),
}

impl Config {
    /// Loads configuration from the first existing file among
    /// `agentos.toml` and `.agentos/config.toml` under `root`.
    pub fn load(root: &Path) -> Result<Config, ConfigError> {
        for candidate in [root.join("agentos.toml"), root.join(".agentos/config.toml")] {
            if candidate.is_file() {
                let text = std::fs::read_to_string(&candidate)
                    .map_err(|e| ConfigError::Read(candidate, e))?;
                let config: Config = toml::from_str(&text).map_err(ConfigError::Parse)?;
                return Ok(config);
            }
        }
        Ok(Config::default())
    }

    /// Parses the base permission decision name.
    pub fn base_decision(&self) -> Option<Result<crate::policies::Decision, ConfigError>> {
        self.permissions
            .as_ref()
            .and_then(|p| p.default.as_ref())
            .map(|name| parse_permission(name))
    }

    /// Per-tool permission overrides parsed as decisions.
    pub fn tool_decisions(
        &self,
    ) -> Result<std::collections::HashMap<String, crate::policies::Decision>, ConfigError> {
        let mut map = std::collections::HashMap::new();
        if let Some(tools) = self.permissions.as_ref().and_then(|p| p.tools.as_ref()) {
            for (tool, name) in tools {
                map.insert(tool.clone(), parse_permission(name)?);
            }
        }
        Ok(map)
    }
}

fn parse_permission(name: &str) -> Result<crate::policies::Decision, ConfigError> {
    match name.trim().to_ascii_lowercase().as_str() {
        "allow" => Ok(crate::policies::Decision::Allow),
        "ask" => Ok(crate::policies::Decision::Ask),
        "deny" => Ok(crate::policies::Decision::Deny),
        other => Err(ConfigError::InvalidPermission(other.to_owned())),
    }
}
