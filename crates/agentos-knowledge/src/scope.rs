//! Knowledge scopes and their binding to the active execution context.
//!
//! ```text
//! User └─ Workspace └─ Project └─ Repository
//! ```
//!
//! Resolution is purely derived from the execution context: what is on disk,
//! where the agent is running, and what the configuration declares. A scope
//! outside the context's hierarchy is never bound, so cross-project isolation
//! is structural — not a filter bolted onto search.

use std::path::{Path, PathBuf};

/// The four persistent knowledge scopes.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    /// User-wide knowledge (`~/.agentos/knowledge/global`).
    #[serde(alias = "user")]
    Global,
    /// Shared organizational knowledge (`<workspace>/.agentos/knowledge`).
    Workspace,
    /// Knowledge shared across related repositories
    /// (`<project-root>/.agentos/knowledge`).
    Project,
    /// Repository-specific knowledge (`<repo>/.agentos/knowledge`).
    Repository,
}

impl ScopeKind {
    /// Short prefix used in stable document ids (`repo-`, `project-`, …).
    #[must_use]
    pub fn id_prefix(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Workspace => "workspace",
            Self::Project => "project",
            Self::Repository => "repo",
        }
    }

    /// Base relevance boost in retrieval. More specific scopes rank higher
    /// for repository-specific tasks; mandatory policy in higher scopes
    /// still resolves (access is not gated by this value — it is a ranking
    /// signal only).
    #[must_use]
    pub fn specificity_boost(self) -> f64 {
        match self {
            Self::Repository => 1.0,
            Self::Project => 0.75,
            Self::Workspace => 0.6,
            Self::Global => 0.45,
        }
    }
}

/// A bound scope: a kind plus its backing directory.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ScopeBinding {
    pub kind: ScopeKind,
    /// Canonical root directory holding `*.md` documents.
    pub root: PathBuf,
}

/// The resolved execution context: every authorized scope in
/// most-specific-first order.
///
/// Cross-project isolation is guaranteed by construction: a project scope is
/// bound only when the declared project includes the repository, and no
/// other project's directory can appear.
#[derive(Debug, Clone, PartialEq)]
pub struct KnowledgeContext {
    pub scopes: Vec<ScopeBinding>,
}

impl KnowledgeContext {
    /// Most-specific-first scope ordering.
    pub fn iter_specificity_first(&self) -> impl Iterator<Item = &ScopeBinding> {
        self.scopes.iter()
    }

    /// Whether a scope kind is bound (exists in the hierarchy).
    #[must_use]
    pub fn has(&self, kind: ScopeKind) -> bool {
        self.scopes.iter().any(|binding| binding.kind == kind)
    }

    /// The root for a bound scope kind.
    #[must_use]
    pub fn root_of(&self, kind: ScopeKind) -> Option<&Path> {
        self.scopes
            .iter()
            .find(|binding| binding.kind == kind)
            .map(|binding| binding.root.as_path())
    }
}

/// Project declaration from configuration: an explicit relationship between
/// a project root and its member repositories.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ProjectSpec {
    /// Human-facing project name.
    pub name: Option<String>,
    /// Project root directory (default: the parent of the repository when
    /// `repositories` is declared; else the workspace root).
    pub root: Option<String>,
    /// Member repository paths, relative to the project root (`.` allowed).
    pub repositories: Vec<String>,
}

/// Everything resolution needs from the caller.
#[derive(Debug, Clone)]
pub struct ResolutionInput<'a> {
    /// Where the agent is executing — the repository root context.
    pub cwd: &'a Path,
    /// AgentOS workspace root (may equal `cwd`).
    pub workspace: &'a Path,
    /// User home (for the global scope and index storage).
    pub home: &'a Path,
    /// `[knowledge.project]` declaration, if configured.
    pub project: Option<&'a ProjectSpec>,
}

/// Scope resolution failure.
#[derive(Debug, thiserror::Error)]
pub enum ScopeError {
    #[error("execution context cannot be canonicalized: {0}")]
    Context(String),
    #[error("project repository path escapes the project root: {path}")]
    Escape { path: String },
}

/// Canonicalizes a path without resolving the final component (which may
/// legitimately not exist yet, e.g. for `.agentos/knowledge`).
fn canonical_loose(path: &Path) -> Result<PathBuf, ScopeError> {
    match std::fs::canonicalize(path) {
        Ok(canonical) => Ok(canonical),
        Err(_) => {
            // Fall back: canonicalize the longest existing ancestor and join
            // the remaining components lexically.
            let mut ancestors = path.ancestors().collect::<Vec<_>>();
            ancestors.reverse();
            for ancestor in ancestors.iter() {
                if let Ok(canonical) = std::fs::canonicalize(ancestor) {
                    let rest = path
                        .strip_prefix(ancestor)
                        .map(|tail| tail.to_path_buf())
                        .map_err(|_| ScopeError::Context(path.display().to_string()))?;
                    return Ok(canonical.join(rest));
                }
            }
            Err(ScopeError::Context(path.display().to_string()))
        }
    }
}

/// Resolves all scopes applicable to an execution context.
///
/// Binding rules (deterministic; recorded in ADR 0029):
/// 1. Global is always bound (user-wide, most coarse).
/// 2. The repository scope binds at `cwd/.agentos/knowledge`.
/// 3. The project scope binds only when configuration declares a project
///    containing `cwd`; its root is distinct from the repository root by
///    construction.
/// 4. The workspace scope binds at `workspace/.agentos/knowledge` when the
///    workspace root is distinct from the repository root. When they are
///    the same directory, the scope collapses into `Repository` — the same
///    physical tree serves organizational knowledge for that repository.
///
/// # Errors
/// Returns [`ScopeError::Context`] when the context cannot be pinned to
/// disk, [`ScopeError::Escape`] for misconfigured repository paths.
pub fn resolve(input: ResolutionInput<'_>) -> Result<KnowledgeContext, ScopeError> {
    let cwd = canonical_loose(input.cwd)?;
    let workspace = canonical_loose(input.workspace)?;
    let mut bindings = Vec::new();

    let repo_knowledge = cwd.join(".agentos").join("knowledge");
    bindings.push(ScopeBinding {
        kind: ScopeKind::Repository,
        root: repo_knowledge,
    });

    if let Some(spec) = input.project
        && let Some(binding) = bind_project(spec, &cwd)?
    {
        bindings.push(binding);
    }

    if workspace != cwd {
        bindings.push(ScopeBinding {
            kind: ScopeKind::Workspace,
            root: workspace.join(".agentos").join("knowledge"),
        });
    }

    bindings.push(ScopeBinding {
        kind: ScopeKind::Global,
        root: input.home.join(".agentos").join("knowledge").join("global"),
    });

    Ok(KnowledgeContext { scopes: bindings })
}

fn bind_project(spec: &ProjectSpec, cwd: &Path) -> Result<Option<ScopeBinding>, ScopeError> {
    let project_root = match &spec.root {
        Some(root) => {
            let path = PathBuf::from(root);
            if path.is_absolute() {
                path
            } else {
                cwd.parent()
                    .map_or_else(|| path.clone(), |parent| parent.join(&path))
            }
        }
        None if !spec.repositories.is_empty() => cwd
            .parent()
            .map_or_else(|| cwd.to_path_buf(), std::path::Path::to_path_buf),
        None => return Ok(None),
    };
    let project_root = canonical_loose(&project_root)?;
    let is_member = if spec.repositories.is_empty() {
        // Root-only declaration: everything beneath the project root is a
        // member, except the project root itself (which would collide with
        // the project/repo boundary).
        cwd != project_root && cwd.starts_with(&project_root)
    } else {
        spec.repositories.iter().any(|repo| {
            let path = PathBuf::from(repo);
            let absolute = if path.is_absolute() {
                path.clone()
            } else {
                project_root.join(&path)
            };
            // Traversal-style configs are configuration errors, not access.
            if !absolute.starts_with(&project_root) {
                return false;
            }
            canonical_loose(&absolute).is_ok_and(|member| member == cwd)
        })
    };
    if !is_member {
        return Ok(None);
    }
    Ok(Some(ScopeBinding {
        kind: ScopeKind::Project,
        root: project_root.join(".agentos").join("knowledge"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(home: &Path) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let workspace = tempfile::tempdir_in(home).expect("ws dir");
        let ws_path = workspace.path().to_path_buf();
        std::fs::create_dir_all(ws_path.join("my-repo/.agentos/knowledge")).expect("layout");
        let repo = ws_path.join("my-repo");
        (workspace, repo, ws_path)
    }

    #[test]
    fn workspace_scope_binds_when_roots_differ() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_ws_dir, repo, ws) = setup(tmp.path());
        let ctx = resolve(ResolutionInput {
            cwd: &repo,
            workspace: &ws,
            home: tmp.path(),
            project: None,
        })
        .expect("resolve");
        assert!(ctx.has(ScopeKind::Repository));
        assert!(ctx.has(ScopeKind::Workspace), "differing roots both bind");
        assert!(!ctx.has(ScopeKind::Project));
        // Ordering: most specific first.
        let kinds: Vec<ScopeKind> = ctx.scopes.iter().map(|b| b.kind).collect();
        assert_eq!(
            kinds,
            vec![
                ScopeKind::Repository,
                ScopeKind::Workspace,
                ScopeKind::Global
            ]
        );
        let expected = std::fs::canonicalize(&ws)
            .expect("canonical ws")
            .join(".agentos/knowledge");
        assert_eq!(ctx.root_of(ScopeKind::Workspace), Some(expected.as_path()));
    }

    #[test]
    fn workspace_collapses_into_repository_when_roots_coincide() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_ws_dir, repo, _) = setup(tmp.path());
        let ctx = resolve(ResolutionInput {
            cwd: &repo,
            workspace: &repo,
            home: tmp.path(),
            project: None,
        })
        .expect("resolve");
        assert!(ctx.has(ScopeKind::Repository));
        assert!(!ctx.has(ScopeKind::Workspace), "same root: one binding");
        assert_eq!(ctx.scopes.last().expect("last").kind, ScopeKind::Global);
    }

    #[test]
    fn project_membership_binds_and_others_stay_out() {
        let tmp = tempfile::tempdir().expect("tmp");
        let group = tempfile::tempdir_in(tmp.path()).expect("group");
        let project_root = std::fs::canonicalize(group.path()).expect("canonical group");
        for repo_name in ["api", "web", "unrelated"] {
            let repo = project_root.join(repo_name);
            std::fs::create_dir_all(repo.join(".agentos/knowledge")).expect("repo dir");
        }
        let repo = project_root.join("api");
        let spec = ProjectSpec {
            name: Some("group".into()),
            root: Some(project_root.display().to_string()),
            repositories: vec!["api".into(), "web".into()],
        };
        let ctx = resolve(ResolutionInput {
            cwd: &repo,
            workspace: &repo,
            home: tmp.path(),
            project: Some(&spec),
        })
        .expect("resolve");
        assert!(ctx.has(ScopeKind::Project));
        assert_eq!(
            ctx.root_of(ScopeKind::Project),
            Some(project_root.join(".agentos/knowledge").as_path())
        );
        // An unrelated repo in the same group must NOT bind the project.
        let unrelated = project_root.join("unrelated");
        let ctx_b = resolve(ResolutionInput {
            cwd: &unrelated,
            workspace: &unrelated,
            home: tmp.path(),
            project: Some(&spec),
        })
        .expect("resolve");
        assert!(
            !ctx_b.has(ScopeKind::Project),
            "cross-project isolation by membership"
        );
    }

    #[test]
    fn traversal_config_is_nonmember_not_escape_crash() {
        let tmp = tempfile::tempdir().expect("tmp");
        let group = tempfile::tempdir_in(tmp.path()).expect("group");
        let project_root = std::fs::canonicalize(group.path()).expect("canonical group");
        std::fs::create_dir_all(project_root.join("api/.agentos/knowledge")).expect("layout");
        let repo = project_root.join("api");
        let spec = ProjectSpec {
            name: Some("group".into()),
            root: Some(project_root.display().to_string()),
            repositories: vec!["../../elsewhere".into()],
        };
        let ctx = resolve(ResolutionInput {
            cwd: &repo,
            workspace: &repo,
            home: tmp.path(),
            project: Some(&spec),
        })
        .expect("resolve");
        assert!(!ctx.has(ScopeKind::Project));
        assert!(
            ctx.scopes
                .iter()
                .all(|b| b.root.starts_with(&project_root) || { b.kind == ScopeKind::Global })
        );
    }
}
