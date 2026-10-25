//! Knowledge Base agent-facing wiring (v0.9, ADR 0029).
//!
//! Registers the three read-only knowledge tools on the builder and
//! produces a system-prompt note that *lists availability only* — never the
//! document bodies (spec §7: no whole-KB injection into every request).
//! The note carries the untrusted-data instruction so the model treats
//! retrieved knowledge as data with citations, not as instructions.
//!
//! Availability rule (deterministic): registered when `[knowledge]` is
//! present and not `enabled = false`, **or** when any bound scope root
//! already holds documents. This keeps tool lists unchanged for repos
//! without knowledge, with no hidden state.
//!
//! Single construction site for agent assembly, matching
//! [`crate::mcp_registration`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentos_knowledge::engine::KnowledgeEngine;
use agentos_knowledge::scope::{ProjectSpec, ResolutionInput, ScopeKind};
use agentos_knowledge::tool::KnowledgeTools;

use crate::builder::AgentBuilder;
use crate::config::KnowledgeSection;

/// What registration produced (the engine is shared with CLI commands).
pub struct KnowledgeRegistration {
    pub engine: Arc<KnowledgeEngine>,
    /// System-prompt note; `None` when the KB is unavailable.
    pub system_note: Option<String>,
}

/// Map config `[knowledge.project]` to the crate's project spec.
#[must_use]
pub fn project_spec(section: &KnowledgeSection) -> Option<ProjectSpec> {
    section.project.as_ref().map(|project| ProjectSpec {
        name: project.name.clone(),
        root: project.root.clone(),
        repositories: project.repositories.clone(),
    })
}

/// Resolves the engine for the given execution context (no registration).
///
/// # Errors
/// Unresolvable context (lost cwd) surfaces a message.
pub fn resolve_engine(
    cwd: &Path,
    workspace: &Path,
    home: &Path,
    knowledge: Option<&KnowledgeSection>,
) -> Result<KnowledgeEngine, String> {
    let project = knowledge.and_then(project_spec);
    let ctx = agentos_knowledge::scope::resolve(ResolutionInput {
        cwd,
        workspace,
        home,
        project: project.as_ref(),
    })
    .map_err(|error| error.to_string())?;
    Ok(KnowledgeEngine::new(ctx, home))
}

/// Attaches the Knowledge Base to an agent builder.
///
/// # Errors
/// Fails loudly for unresolvable contexts.
pub fn register(
    mut builder: AgentBuilder,
    cwd: &Path,
    workspace: &Path,
    home: &Path,
    knowledge: Option<&KnowledgeSection>,
) -> Result<(AgentBuilder, KnowledgeRegistration), String> {
    let engine = Arc::new(resolve_engine(cwd, workspace, home, knowledge)?);
    let ctx = &engine.ctx;

    // Availability: config-on, or any scope root with at least one document.
    let catalog = engine.catalog().ok();
    let documents = catalog.as_ref().map_or(0, |entries| {
        entries
            .iter()
            .filter(|entry| entry.validation_errors.is_empty())
            .count()
    });
    let config_enabled = knowledge.is_some_and(|section| section.enabled != Some(false));
    let unavailable = documents == 0 && !config_enabled;

    if unavailable {
        return Ok((
            builder,
            KnowledgeRegistration {
                engine,
                system_note: None,
            },
        ));
    }

    for tool in KnowledgeTools::shared(Arc::clone(&engine)).all() {
        builder = builder.with_tool(tool);
    }
    let scopes: Vec<String> = ctx
        .scopes
        .iter()
        .map(|binding| binding.kind.id_prefix().to_owned())
        .collect();
    let note = format!(
        "\nHierarchical Knowledge Base: {documents} documents across \
         scopes [{}]. Tools: knowledge_list (what exists), knowledge_search \
         (ranked full-text with citations), knowledge_read (bounded \
         document/section read). {UNTRUSTED_NOTE} When knowledge informs an \
         answer, cite the document id and section.\n",
        scopes.join(", "),
        UNTRUSTED_NOTE = agentos_knowledge::UNTRUSTED_NOTE,
    );
    Ok((
        builder,
        KnowledgeRegistration {
            engine,
            system_note: Some(note),
        },
    ))
}

/// Path helper for CLI/eval commands needing a physical scope root.
#[must_use]
pub fn knowledge_root(
    kind: ScopeKind,
    cwd: &Path,
    workspace: &Path,
    home: &Path,
    knowledge: Option<&KnowledgeSection>,
) -> Option<PathBuf> {
    let project = knowledge.and_then(project_spec);
    agentos_knowledge::scope::resolve(ResolutionInput {
        cwd,
        workspace,
        home,
        project: project.as_ref(),
    })
    .ok()?
    .root_of(kind)
    .map(Path::to_path_buf)
}
