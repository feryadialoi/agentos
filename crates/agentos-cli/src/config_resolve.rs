//! Configuration resolution for the CLI: TOML file + env + flags.
//!
//! Precedence (highest first): CLI flags → environment → config file →
//! defaults. This module produces a resolved snapshot the command layer
//! consumes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use agentos::Config;
use agentos::policies::Decision;

/// Resolved configuration snapshot after precedence application.
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub agent_name: String,
    pub model: Option<String>,
    pub workspace: PathBuf,
    pub max_turns: u32,
    pub permission_default: Decision,
    pub tool_permissions: HashMap<String, Decision>,
    pub remember_approvals: bool,
    pub sessions_enabled: bool,
    pub session_db: PathBuf,
}

impl ResolvedConfig {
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
            .or_else(|| config.model.as_ref().and_then(|m| m.name.clone()));

        let agent_name = config
            .agent
            .as_ref()
            .and_then(|a| a.name.clone())
            .unwrap_or_else(|| "agentos-cli".into());

        let max_turns = max_turns_flag
            .or_else(|| config.agent.as_ref().and_then(|a| a.max_turns))
            .unwrap_or(32);

        let permission_default = match config.base_decision().transpose() {
            Ok(d) => d.unwrap_or(Decision::Ask),
            Err(e) => return Err(e.to_string()),
        };
        let tool_permissions = config.tool_decisions().map_err(|e| e.to_string())?;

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

        Ok(Self {
            agent_name,
            model,
            workspace,
            max_turns,
            permission_default,
            tool_permissions,
            remember_approvals,
            sessions_enabled,
            session_db,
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
