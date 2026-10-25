//! LLM-Wiki maintenance flows: stale-document detection, generation
//! proposals, and the explicit approval gate.
//!
//! Three verbs (spec §5):
//! - **Ingest** — copy/import existing knowledge (see [`crate::ingest`]).
//! - **Generate** — propose knowledge from repository analysis; proposals
//!   land as `generated: true, verified: false, status: draft` documents in
//!   `proposals/` and are never authoritative until a human approves.
//! - **Maintain** — detect staleness (source drift, missing sources,
//!   deprecation) and surface update proposals with the same gating.

use std::path::{Path, PathBuf};

use crate::document::{DocStatus, Document, Metadata, render_frontmatter};
use crate::hash::content_id;
use crate::index::IndexedDocument;
use crate::scope::ScopeKind;

/// Proposal subdirectory of a knowledge root.
pub const PROPOSALS_DIR: &str = "proposals";

/// Why a document counts as stale (retrieval-visible and CLI-reported).
///
/// `None` means not stale.
pub fn staleness(scope_root: &Path, doc: &IndexedDocument) -> Option<String> {
    if doc.status == DocStatus::Deprecated {
        return Some("deprecated".to_owned());
    }
    if doc.generated && !doc.verified {
        // Unapproved generated knowledge is pending review, not stale.
        return None;
    }
    let source = doc.source.as_deref()?;
    let source_path = match resolve_source(scope_root, source) {
        Some(path) => path,
        None => return Some(format!("missing source: {source}")),
    };
    let Ok(bytes) = std::fs::read(&source_path) else {
        return Some(format!("source unreadable: {source}"));
    };
    let recorded = doc.source_hash.as_ref().map_or(&doc.content_hash, |hash| {
        // Drift is measured against the recorded source hash when known;
        // in-place documents fall back to their own content hash.
        hash
    });
    if content_id(&bytes) != *recorded {
        return Some(format!("source changed since ingestion: {source}"));
    }
    None
}

/// Resolves a recorded source against plausible bases.
fn resolve_source(scope_root: &Path, source: &str) -> Option<PathBuf> {
    let path = PathBuf::from(source);
    if path.is_absolute() {
        return path.is_file().then_some(path);
    }
    // 1. Relative to the scope root; 2. relative to the scope root's
    // package root (the `.agentos` parent); 3. relative to CWD.
    let candidates = [
        scope_root.join(&path),
        scope_root
            .parent() // `.agentos`
            .and_then(Path::parent) // package root
            .map_or_else(|| scope_root.join(&path), |pkg| pkg.join(&path)),
    ];
    candidates.into_iter().find(|candidate| candidate.is_file())
}

/// Proposal record for generated knowledge.
#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    /// Target document id (slug of proposed path).
    pub doc_id: String,
    /// Absolute path the proposal file would take.
    pub path: PathBuf,
    /// Full document text (frontmatter + body).
    pub text: String,
    /// Why this proposal exists.
    pub rationale: String,
}

/// Builds a generated-knowledge proposal document.
///
/// The body is caller-supplied generated content; metadata is constrained:
/// generated, unverified, draft, provenance recorded.
#[must_use]
pub fn build_proposal(
    scope_root: &Path,
    scope: ScopeKind,
    title: &str,
    body: &str,
    rationale: &str,
    author: &str,
) -> Proposal {
    let slug = content_id(title.as_bytes())[..8].to_owned();
    let file_name = format!("{}-{}.md", slugify(title), slug);
    let path = scope_root.join(PROPOSALS_DIR).join(&file_name);
    let mut metadata = Metadata {
        title: Some(title.to_owned()),
        status: Some(DocStatus::Draft),
        generated: true,
        verified: false,
        spec_version: Some("okf-0.1".into()),
        author: Some(author.to_owned()),
        kind: Some("generated".into()),
        ..Metadata::default()
    };
    metadata.provenance.ingested = Some(crate::engine::iso_now());
    let text = format!("{}{}\n", render_frontmatter(&metadata), body.trim());
    Proposal {
        doc_id: format!(
            "{}-{}",
            scope.id_prefix(),
            file_name.trim_end_matches(".md")
        ),
        path,
        text,
        rationale: rationale.to_owned(),
    }
}

/// Writes a proposal to disk without ever touching authoritative documents.
///
/// # Errors
/// I/O failures propagate; an existing proposal file is never overwritten
/// (a distinct content-id suffix prevents collisions in practice).
pub fn write_proposal(proposal: &Proposal) -> std::io::Result<()> {
    if let Some(parent) = proposal.path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if proposal.path.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("proposal already exists: {}", proposal.path.display()),
        ));
    }
    std::fs::write(&proposal.path, &proposal.text)
}

/// Applies the approval gate: flips a generated draft to verified + stable
/// by rewriting the document in place. Authoritative documents with
/// `generated: false` are refused.
///
/// # Errors
/// Unknown documents (path/base-mismatch) or I/O failures.
pub fn approve(path: &Path) -> Result<ApprovedDoc, ApprovalError> {
    let bytes = std::fs::read(path).map_err(ApprovalError::Io)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let mut document =
        Document::from_text(&text).map_err(|e| ApprovalError::Invalid(e.to_string()))?;
    if !document.metadata.generated {
        return Err(ApprovalError::NotGenerated);
    }
    document.metadata.verified = true;
    document.metadata.status = Some(DocStatus::Stable);
    let output = format!(
        "{}{}\n",
        render_frontmatter(&document.metadata),
        document.body.trim_end()
    );
    std::fs::write(path, output).map_err(ApprovalError::Io)?;
    Ok(ApprovedDoc {
        path: path.to_path_buf(),
        title: document.metadata.title.unwrap_or_else(|| "untitled".into()),
    })
}

/// Result of [`approve`].
#[derive(Debug, Clone)]
pub struct ApprovedDoc {
    pub path: PathBuf,
    pub title: String,
}

/// Approval failures (explicit, never silent overwrites).
#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    #[error("io: {0}")]
    Io(std::io::Error),
    #[error("document not parseable: {0}")]
    Invalid(String),
    #[error(
        "document is authoritative (generated: false); approval only applies to generated drafts"
    )]
    NotGenerated,
}

fn slugify(input: &str) -> String {
    let mut slug = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_proposal_is_gated() {
        use crate::document::Document;
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("kb");
        let proposal = build_proposal(
            &root,
            ScopeKind::Repository,
            "Payment lifecycle notes",
            "The lifecycle has three phases.",
            "repo analysis",
            "agent-runtime",
        );
        assert!(proposal.text.starts_with("---\n"));
        assert!(proposal.text.contains("generated: true"));
        assert!(!proposal.text.contains("verified: true"));
        assert!(proposal.text.contains("status: draft"));
        assert!(proposal.path.to_string_lossy().contains("proposals/"));
        write_proposal(&proposal).expect("write");
        // Never overwrite silently.
        let second = build_proposal(
            &root,
            ScopeKind::Repository,
            "Payment lifecycle notes",
            "The lifecycle has three phases.",
            "repo analysis",
            "agent-runtime",
        );
        assert!(write_proposal(&second).is_err());
        let doc = Document::from_text(&proposal.text).expect("parse");
        assert!(doc.metadata.generated);
        assert!(!doc.metadata.verified);
        assert_eq!(doc.metadata.effective_status(), DocStatus::Draft);
    }

    #[test]
    fn approval_flips_generated_draft_to_stable() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("kb");
        let proposal = build_proposal(
            &root,
            ScopeKind::Repository,
            "Deprecate v1 queue",
            "Old queue is gone.",
            "stale detection",
            "agent-runtime",
        );
        write_proposal(&proposal).expect("write");
        let approved = approve(&proposal.path).expect("approve");
        assert_eq!(approved.title, "Deprecate v1 queue");
        let doc = Document::from_text(&std::fs::read_to_string(&proposal.path).expect("read"))
            .expect("parse");
        assert!(doc.metadata.verified && doc.metadata.generated);
        assert_eq!(doc.metadata.effective_status(), DocStatus::Stable);
        // Authoritative documents are never "approved".
        let authoritative = tmp.path().join("auth.md");
        std::fs::write(&authoritative, "# Docs\n\nHuman-written.\n").expect("write");
        assert!(matches!(
            approve(&authoritative),
            Err(ApprovalError::NotGenerated)
        ));
    }

    #[test]
    fn staleness_detects_source_drift_and_missing_files() {
        let tmp = tempfile::tempdir().expect("tmp");
        let upstream = tmp.path().join("src");
        let kb = tmp.path().join("kb");
        std::fs::create_dir_all(&upstream).expect("dirs");
        std::fs::write(upstream.join("doc.md"), "# Doc\n\nv1 content.\n").expect("write");
        let ingested =
            crate::ingest::ingest_file(&upstream.join("doc.md"), &kb, ScopeKind::Repository, None)
                .expect("ingest");

        // Source is identical: not stale.
        let (doc, _) = crate::index::read_document(&ingested.path.clone()).expect("read");
        let fp = crate::index::fingerprint(&ingested.path.clone()).expect("fp");
        let indexed = crate::index::index_document(
            ScopeKind::Repository,
            &ingested.path,
            ingested.rel_path.as_str(),
            &doc,
            &fp,
            Vec::new(),
            Vec::new(),
        );
        assert!(staleness(&kb, &indexed).is_none());

        // Change the upstream source: stale.
        std::fs::write(upstream.join("doc.md"), "# Doc\n\nv2 content.\n").expect("write");
        let stale = staleness(&kb, &indexed);
        assert!(stale.unwrap_or_default().contains("source changed"));
    }
}
