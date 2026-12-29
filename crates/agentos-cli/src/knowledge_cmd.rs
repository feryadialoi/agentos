//! `agentos knowledge …` CLI commands (v0.9, ADR 0029).
//!
//! Scope selection is explicit (`--scope`), resolution reuses the same
//! context machinery as agent retrieval, and all mutating flows (generate,
//! approve) respect the approval gate: generated drafts are stored in
//! `proposals/` and published only by `knowledge approve` — never
//! automatically.

use std::path::{Path, PathBuf};

use crate::config_resolve::ResolvedConfig;
use agentos_knowledge::engine::{KnowledgeEngine, SearchOptions};
use agentos_knowledge::ingest::{ingest_dir, ingest_file};
use agentos_knowledge::scope::ScopeKind;
use anyhow::{Context, Result};
use clap::Subcommand;

/// The `agentos knowledge` subcommand surface.
#[derive(Subcommand)]
pub enum CommandKind {
    /// Create the repository knowledge skeleton.
    Init,
    /// List documents across resolved scopes.
    List {
        /// Filter: global | workspace | project | repository.
        #[arg(long)]
        scope: Option<String>,
        /// Show validation diagnostics too (rejected documents).
        #[arg(long)]
        diagnostics: bool,
    },
    /// Inspect one document: provenance, status, sections.
    Inspect {
        /// Document id (from `knowledge list` / `search`).
        doc_id: String,
    },
    /// Ingest a file or directory into a scope.
    Ingest {
        /// Source path (markdown or structured reference).
        path: PathBuf,
        /// Target scope(s); repeatable. Default: repository.
        #[arg(long = "scope")]
        scopes: Vec<String>,
    },
    /// Full-text search with citations.
    Search {
        query: String,
        #[arg(long, default_value_t = 8)]
        limit: usize,
        #[arg(long)]
        scope: Option<String>,
    },
    /// Generate knowledge proposals (agent runtime drives content via
    /// `--run`; without it, print the staleness brief only).
    Generate {
        /// Drive the agent with a knowledge-maintenance prompt.
        #[arg(long)]
        run: bool,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        auto_approve: bool,
    },
    /// Show scope-graph health: staleness, unapproved drafts, rejected docs.
    Status,
    /// Force index materialization (`--full` replays every document).
    #[command(name = "reindex")]
    Reindex {
        /// Delete index files and replay every document.
        #[arg(long)]
        full: bool,
    },
    /// Approve a generated proposal (the publish gate; never automatic).
    Approve {
        /// Proposal document id (from `knowledge status`).
        doc_id: String,
    },
}

/// Parses an explicit scope argument.
fn scope_arg(spec: &str) -> Result<ScopeKind> {
    match spec {
        "global" => Ok(ScopeKind::Global),
        "workspace" => Ok(ScopeKind::Workspace),
        "project" => Ok(ScopeKind::Project),
        "repository" => Ok(ScopeKind::Repository),
        other => Err(anyhow::anyhow!(
            "unknown scope {other:?}: global|workspace|project|repository"
        )),
    }
}

/// Dispatches one parsed `agentos knowledge …` variant against the
/// resolved configuration snapshot.
pub async fn run(resolved: &ResolvedConfig, kind: CommandKind) -> Result<()> {
    let workspace = resolved.workspace.clone();
    let cwd = std::env::current_dir().unwrap_or_else(|_| workspace.clone());
    let home = home()?;
    let knowledge_cfg = agentos::config::Config::load(&workspace)
        .ok()
        .and_then(|config| config.knowledge);
    let engine = agentos::knowledge_registration::resolve_engine(
        &cwd,
        &workspace,
        &home,
        knowledge_cfg.as_ref(),
    )
    .map_err(|e| anyhow::anyhow!(e))?;

    match kind {
        CommandKind::Init => init(&workspace),
        CommandKind::List { scope, diagnostics } => list(&engine, scope.as_deref(), diagnostics),
        CommandKind::Inspect { ref doc_id } => inspect(&engine, doc_id),
        CommandKind::Ingest {
            ref path,
            ref scopes,
        } => ingest_all(&workspace, &home, path, scopes),
        CommandKind::Search {
            ref query,
            limit,
            ref scope,
        } => {
            let options = SearchOptions {
                scopes: scope
                    .as_deref()
                    .map(scope_arg)
                    .transpose()?
                    .map(|kind| vec![kind]),
                limit: Some(limit),
            };
            let hits = engine
                .search(query, &options)
                .map_err(|e| anyhow::anyhow!(e))?;
            if hits.is_empty() {
                println!("no matches for {query:?}");
                return Ok(());
            }
            for hit in hits {
                println!(
                    "{:>7.3}  [{}] {}\n          cite: {}#{} — {}\n          {}",
                    hit.score,
                    hit.scope.id_prefix(),
                    hit.doc_id,
                    hit.citation.path,
                    hit.citation.section_anchor,
                    hit.citation.heading_path.join(" > "),
                    hit.stale
                        .as_ref()
                        .map_or_else(String::new, |why| format!("STALE: {why}"))
                );
            }
            Ok(())
        }
        CommandKind::Generate {
            run,
            model,
            auto_approve,
        } => generate(resolved, &engine, run, model, auto_approve).await,
        CommandKind::Status => status(&engine),
        CommandKind::Reindex { full } => {
            let indexes = engine.reindex(full).map_err(|e| anyhow::anyhow!(e))?;
            for index in indexes {
                println!(
                    "indexed scope {}: {} document(s), built {}",
                    index.scope.id_prefix(),
                    index.docs.len(),
                    index.built_at
                );
            }
            Ok(())
        }
        CommandKind::Approve { ref doc_id } => approve_doc(&engine, doc_id),
    }
}

fn home() -> Result<PathBuf> {
    std::env::var("HOME")
        .map(PathBuf::from)
        .map_err(|_| anyhow::anyhow!("HOME is not set (the global knowledge scope needs it)"))
}

fn repository_root(workspace: &Path) -> PathBuf {
    workspace.join(".agentos").join("knowledge")
}

fn init(workspace: &Path) -> Result<()> {
    let root = repository_root(workspace);
    for dir in ["architecture", "decisions", "domain"] {
        std::fs::create_dir_all(root.join(dir))?;
    }
    let index_md = root.join("index.md");
    if !index_md.exists() {
        std::fs::write(
            &index_md,
            "---\ntitle: Knowledge index\nstatus: stable\nspec_version: okf-0.1\n---\n\n\
             # Knowledge index\n\nThis file catalogs knowledge for this \
             repository; it is also a normal knowledge document and is \
             indexed like the rest.\n\n\
             - `architecture/` — how the system is put together\n\
             - `decisions/` — what was decided and why\n\
             - `domain/` — business rules and vocabulary\n",
        )?;
        println!("initialized knowledge at {}", root.display());
    } else {
        println!("knowledge already initialized at {}", root.display());
    }
    Ok(())
}

fn list(engine: &KnowledgeEngine, scope: Option<&str>, diagnostics: bool) -> Result<()> {
    let filter = scope.map(scope_arg).transpose()?;
    let entries = engine.catalog().map_err(|e| anyhow::anyhow!(e))?;
    let mut shown = 0;
    for entry in entries {
        if let Some(allowed) = filter {
            if entry.scope != allowed {
                continue;
            }
        }
        if !diagnostics && !entry.validation_errors.is_empty() {
            continue;
        }
        shown += 1;
        let flags = match (entry.stale.as_deref(), entry.generated_unapproved) {
            (Some(why), _) => format!("  [STALE: {why}]"),
            (None, true) => String::from("  [UNAPPROVED DRAFT]"),
            (None, false) => String::new(),
        };
        println!(
            "[{:>9}] {}\n           {} · {} · {} · {} section(s){flags}",
            entry.scope.id_prefix(),
            entry.doc_id,
            entry.title,
            entry.rel_path,
            entry.status,
            entry.sections,
        );
        if diagnostics {
            for warning in &entry.validation_warnings {
                println!("           ⚠ {warning}");
            }
            for error in &entry.validation_errors {
                println!("           ✗ {error}");
            }
        }
    }
    if shown == 0 {
        println!("no knowledge documents in this context (agentos knowledge init / ingest)");
    }
    Ok(())
}

fn inspect(engine: &KnowledgeEngine, doc_id: &str) -> Result<()> {
    let view = engine
        .read(doc_id, None, 96 * 1024)
        .map_err(|e| anyhow::anyhow!(e))?;
    println!("document {} ({})", view.doc_id, view.scope.id_prefix());
    println!("  path: {}", view.citation.path);
    println!("  sections:");
    for section in &view.sections {
        let headings = section.heading_path.join(" > ");
        if headings.is_empty() {
            println!("    {}", section.anchor);
        } else {
            println!("    — {headings} ({})", section.anchor);
        }
    }
    println!();
    println!(
        "{}",
        agentos_knowledge::frame_untrusted(&view.title, &view.content)
    );
    Ok(())
}

fn ingest_all(workspace: &Path, home: &Path, path: &Path, scopes: &[String]) -> Result<()> {
    let effective = if scopes.is_empty() {
        vec![ScopeKind::Repository]
    } else {
        scopes
            .iter()
            .map(|spec| scope_arg(spec))
            .collect::<Result<Vec<_>>>()?
    };
    for kind in effective {
        let Some(root) =
            agentos::knowledge_registration::knowledge_root(kind, workspace, workspace, home, None)
        else {
            println!("scope {} is not bound here; skipped", kind.id_prefix());
            continue;
        };
        let records = if path.is_dir() {
            ingest_dir(path, &root, kind)
        } else {
            ingest_file(path, &root, kind, None).map(|record| vec![record])
        }
        .with_context(|| {
            format!(
                "ingesting {} into scope {}",
                path.display(),
                kind.id_prefix()
            )
        })?;
        for record in &records {
            let action = if record.skipped_duplicate {
                "skipped duplicate import"
            } else if record.in_place {
                "indexed in place"
            } else {
                "imported"
            };
            println!(
                "[{}] {} — {} ({})",
                kind.id_prefix(),
                action,
                record.rel_path,
                record.doc_id
            );
        }
    }
    Ok(())
}

fn status(engine: &KnowledgeEngine) -> Result<()> {
    let mut stale = 0;
    let mut drafts = 0;
    let mut rejected = 0;
    let mut healthy = 0;
    for entry in engine.catalog().map_err(|e| anyhow::anyhow!(e))? {
        if !entry.validation_errors.is_empty() {
            rejected += 1;
            println!(
                "{:>28} {} ({} error(s))",
                "REJECTED",
                entry.doc_id,
                entry.validation_errors.len()
            );
        } else if let Some(why) = &entry.stale {
            stale += 1;
            println!("{:>28} {} — {why}", "STALE", entry.doc_id);
        } else if entry.generated_unapproved {
            drafts += 1;
            println!("{:>28} {}", "UNAPPROVED DRAFT", entry.doc_id);
        } else {
            healthy += 1;
        }
    }
    println!(
        "healthy: {healthy}, stale: {stale}, unapproved drafts: {drafts}, rejected: {rejected}"
    );
    if stale > 0 {
        println!(
            "update flow: agentos knowledge generate --run, review proposals/, then agentos knowledge approve <id>"
        );
    }
    Ok(())
}

async fn generate(
    resolved: &ResolvedConfig,
    engine: &KnowledgeEngine,
    run: bool,
    model: Option<String>,
    auto_approve: bool,
) -> Result<()> {
    let mut stale = Vec::new();
    for entry in engine.catalog().map_err(|e| anyhow::anyhow!(e))? {
        if let Some(why) = &entry.stale {
            stale.push(format!(
                "- {} — {why} (source {})",
                entry.doc_id, entry.rel_path
            ));
        }
    }
    if stale.is_empty() {
        println!(
            "nothing detected as stale; propose new topics with: agentos run \"Write a knowledge proposal into .agentos/knowledge/proposals/ with generated: true frontmatter\""
        );
        return Ok(());
    }
    println!("staleness brief ({}):", stale.len());
    for item in &stale {
        println!("  {item}");
    }
    if !run {
        println!("\ndrive proposals with the agent runtime: agentos knowledge generate --run");
        return Ok(());
    }
    // Generation uses the existing agent runtime (no new execution engine):
    // build the same CLI agent and hand it the maintenance brief.
    let resolved_for_agent = crate::config_resolve::ResolvedConfig::resolve(
        Some(resolved.workspace.clone()),
        model,
        None,
        auto_approve,
        false,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    let agent = crate::build_agent(&resolved_for_agent, None).await?;
    let prompt = format!(
        "Knowledge maintenance. The following knowledge documents are stale:\n{}\n\n\
         For each one, write an updated knowledge PROPOSAL as a markdown file in \
         .agentos/knowledge/proposals/ with frontmatter `generated: true`, \
         `status: draft` and a source: pointing at the stale document's rel \
         path. Read the relevant source material first. Do not modify \
         authoritative documents anywhere else.",
        stale.join("\n")
    );
    crate::run_streaming(&agent, None, &prompt, crate::OutputFormat::Text, None).await?;
    println!(
        "proposals written under .agentos/knowledge/proposals/. Review, then `agentos knowledge approve <id>`"
    );
    Ok(())
}

fn approve_doc(engine: &KnowledgeEngine, doc_id: &str) -> Result<()> {
    let mut target = None;
    for entry in engine.catalog().map_err(|e| anyhow::anyhow!(e))? {
        if entry.doc_id == doc_id {
            if !entry.generated || entry.verified {
                anyhow::bail!(
                    "{doc_id} is not an unapproved generated draft (status: {}; approve only drafts)",
                    entry.status
                );
            }
            target = Some(std::path::PathBuf::from(&entry.path));
            break;
        }
    }
    let path = target.ok_or_else(|| anyhow::anyhow!("unknown document id {doc_id:?}"))?;
    let approved =
        agentos_knowledge::maintain::approve(&path).map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("approved and published: {}", approved.title);
    println!("reindex to refresh retrieval: agentos knowledge reindex");
    Ok(())
}
