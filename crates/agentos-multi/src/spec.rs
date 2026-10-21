//! Subagent specifications and the registry that binds identities.

use std::path::{Path, PathBuf};

/// How a subagent's file operations are isolated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    /// The subagent shares the parent's workspace.
    #[default]
    Shared,
    /// A detached git worktree is created for the subagent and removed
    /// when its run finishes. Requires the workspace to be a git
    /// repository with at least one commit.
    GitWorktree,
}

/// Declares one subagent identity: what it is called, how it works, and
/// under which constraints it runs. Actual construction (providers,
/// tools) is the [`crate::AgentFactory`]'s job.
#[derive(Debug, Clone, Default)]
pub struct AgentSpec {
    /// Registry-wide unique name; used by `delegate` calls.
    pub name: String,
    /// Model override; `None` = the factory's default model.
    pub model: Option<String>,
    /// System prompt override; `None` = the factory's default.
    pub system: Option<String>,
    /// Per-run turn limit override; `None` = factory default.
    pub max_turns: Option<u32>,
    /// Tool names the factory should enable (hints; the factory decides).
    pub tools: Vec<String>,
    /// File-level isolation strategy.
    pub isolation: Isolation,
}

impl AgentSpec {
    /// Convenience constructor with just a name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// Sets the model override.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Sets the system prompt override.
    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    /// Sets the turn limit override.
    pub fn max_turns(mut self, turns: u32) -> Self {
        self.max_turns = Some(turns);
        self
    }

    /// Appends a tool hint.
    pub fn tool(mut self, name: impl Into<String>) -> Self {
        self.tools.push(name.into());
        self
    }

    /// Selects git-worktree isolation.
    pub fn git_worktree(mut self) -> Self {
        self.isolation = Isolation::GitWorktree;
        self
    }
}

/// Unique name → spec map. Registry entries are identities, not running
/// agents; every delegation instantiates a fresh run.
#[derive(Debug, Default)]
pub struct AgentRegistry {
    specs: std::collections::HashMap<String, AgentSpec>,
}

impl AgentRegistry {
    /// Empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a spec; names must be unique.
    pub fn register(&mut self, spec: AgentSpec) -> Result<(), crate::MultiAgentError> {
        if spec.name.trim().is_empty() {
            return Err(crate::MultiAgentError::UnknownAgent(
                "agent name must be non-empty".into(),
            ));
        }
        if self.specs.contains_key(&spec.name) {
            return Err(crate::MultiAgentError::UnknownAgent(format!(
                "subagent {:?} is already registered",
                spec.name
            )));
        }
        self.specs.insert(spec.name.clone(), spec);
        Ok(())
    }

    /// Looks up a spec by name.
    pub fn get(&self, name: &str) -> Result<&AgentSpec, crate::MultiAgentError> {
        self.specs
            .get(name)
            .ok_or_else(|| crate::MultiAgentError::UnknownAgent(name.to_owned()))
    }

    /// All registered names, sorted.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.specs.keys().cloned().collect();
        names.sort();
        names
    }

    /// Number of registered identities.
    pub fn len(&self) -> usize {
        self.specs.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }
}

/// Resolves the concrete workspace a child run operates in.
#[derive(Debug)]
pub struct WorkspaceResolution {
    /// Effective workspace (canonical already for the shared case).
    pub path: PathBuf,
    /// Set when a git worktree was created and must be removed later.
    pub worktree: Option<PathBuf>,
}

impl WorkspaceResolution {
    /// Cleans up an isolation resource (git worktree), best effort.
    pub fn cleanup(self) {
        if let Some(worktree) = self.worktree {
            if let Err(e) = crate::isolation::remove_worktree(&worktree) {
                tracing::warn!(worktree = %worktree.display(), error = %e, "worktree cleanup failed");
            }
        }
    }

    /// True when the child runs in an isolated copy.
    pub fn is_isolated(&self) -> bool {
        self.worktree.is_some()
    }
}

/// Validates that `parent` looks like a git repository before creating a
/// worktree; used for early, clear errors.
pub fn ensure_git_repo(parent: &Path) -> Result<(), crate::MultiAgentError> {
    if !parent.join(".git").exists() {
        return Err(crate::MultiAgentError::Git(format!(
            "{} is not a git repository (no .git); use Isolation::Shared",
            parent.display()
        )));
    }
    Ok(())
}
