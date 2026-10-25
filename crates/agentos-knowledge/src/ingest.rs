//! Ingestion: importing local files and directories into a scope.
//!
//! - Markdown documents are copied into `imported/` under the scope root
//!   with provenance frontmatter (`source`, `revision`, `ingested`).
//! - Structured references (OpenAPI/JSON) are copied byte-identically (it
//!   is a reference, not a re-format); provenance is recorded in a sibling
//!   `.agentos-meta.json` sidecar so the file itself stays valid source.
//!   No proprietary document format is invented.
//! - Duplicate detection: identical content under its source name is
//!   skipped; a same-name but different-content import gets a
//!   content-id-suffixed name. Original files are never overwritten, so
//!   source identities are preserved.
//! - Files already living inside the scope tree are indexed in place; no
//!   copy is made.

use std::path::{Path, PathBuf};

use crate::document::{Document, render_frontmatter};
use crate::hash::content_id;
use crate::index::document_id;
use crate::scope::ScopeKind;

/// Record of one ingested document.
#[derive(Debug, Clone)]
pub struct IngestedRecord {
    /// Absolute path of the (possibly copied) document in the scope.
    pub path: PathBuf,
    /// Path relative to the scope root.
    pub rel_path: String,
    /// Stable document id assigned at index time.
    pub doc_id: String,
    /// True when an identical prior import made this a no-op.
    pub skipped_duplicate: bool,
    /// In-place document: already lives inside the scope tree (no copy).
    pub in_place: bool,
}

/// Ingestion failures.
#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("document {0} cannot be parsed as markdown")]
    Parse(String),
}

const SIDECAR_SUFFIX: &str = ".agentos-meta.json";

fn sidecar_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map_or_else(|| String::from("ref"), |n| n.to_string_lossy().into_owned());
    target.with_file_name(format!("{name}{SIDECAR_SUFFIX}"))
}

/// Writes the provenance sidecar for a structured reference.
fn write_sidecar(
    target: &Path,
    source: &Path,
    ingested: &str,
    source_hash: &str,
) -> std::io::Result<()> {
    let provenance = serde_json::json!({
        "source": source.display().to_string(),
        "revision": mtime_revision(source),
        "ingested": ingested,
        "kind": "reference",
        "source_hash": source_hash,
    });
    std::fs::write(
        sidecar_path(target),
        serde_json::to_vec_pretty(&provenance).unwrap_or_else(|_| Vec::new()),
    )
}

fn mtime_revision(path: &Path) -> String {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|meta| {
            use std::os::unix::fs::MetadataExt as _;
            meta.mtime()
        })
        .map_or_else(crate::engine::iso_now, crate::engine::iso_timestamp)
}

/// Ingests one file into a scope.
///
/// # Errors
/// I/O failures or unreadable markdown.
pub fn ingest_file(
    source: &Path,
    scope_root: &Path,
    scope: ScopeKind,
    title: Option<&str>,
) -> Result<IngestedRecord, IngestError> {
    let source = std::fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
    let scope_root = std::fs::canonicalize(scope_root).unwrap_or_else(|_| scope_root.to_path_buf());
    let name = source.file_name().map_or_else(
        || String::from("document"),
        |n| n.to_string_lossy().into_owned(),
    );
    let structured = !(name.ends_with(".md") || name.ends_with(".markdown"));

    // In-place: the source already lives inside the scope root.
    if source.starts_with(&scope_root) {
        let rel = source
            .strip_prefix(&scope_root)
            .map_or(name.clone(), |tail| tail.to_string_lossy().into_owned());
        let doc_id = document_id(scope, &rel);
        return Ok(IngestedRecord {
            path: source,
            rel_path: rel,
            doc_id,
            skipped_duplicate: false,
            in_place: true,
        });
    }

    let target_dir = scope_root.join("imported");
    std::fs::create_dir_all(&target_dir)?;
    let ingested_at = crate::engine::iso_now();
    let bytes = std::fs::read(&source)?;

    let rendered_bytes: Vec<u8> = if structured {
        bytes.clone()
    } else {
        render_ingested(&source, &bytes, title, &ingested_at)
            .map_err(IngestError::Parse)?
            .into_bytes()
    };
    let mut target = target_dir.join(&name);

    if target.exists() {
        let existing = std::fs::read(&target)?;
        if content_id(&existing) == content_id(&rendered_bytes) {
            let rel = rel_of(&scope_root, &target);
            return Ok(IngestedRecord {
                doc_id: document_id(scope, &rel),
                path: target,
                skipped_duplicate: true,
                in_place: false,
                rel_path: rel,
            });
        }
        // Same name, different content: keep the import, never overwrite.
        let (stem, ext) = name.rsplit_once('.').unwrap_or((name.as_str(), "md"));
        target = target_dir.join(format!(
            "{stem}-{}.{ext}",
            &content_id(&rendered_bytes)[..8]
        ));
    }

    if structured {
        // Copied byte-identically; provenance only in the sidecar.
        std::fs::write(&target, &bytes)?;
        write_sidecar(&target, &source, &ingested_at, &content_id(&bytes))?;
    } else {
        std::fs::write(&target, &rendered_bytes)?;
    }
    let rel = rel_of(&scope_root, &target);
    Ok(IngestedRecord {
        doc_id: document_id(scope, &rel),
        path: target,
        skipped_duplicate: false,
        in_place: false,
        rel_path: rel,
    })
}

/// Renders an ingested markdown source into its stored form: provenance is
/// filled only where missing (hand-maintained metadata stays authoritative).
pub fn render_ingested(
    source: &Path,
    bytes: &[u8],
    title: Option<&str>,
    ingested_at: &str,
) -> Result<String, String> {
    let text = String::from_utf8(bytes.to_vec()).map_err(|_| source.display().to_string())?;
    let mut document = Document::from_text(&text).map_err(|_| source.display().to_string())?;
    if title.is_some() && document.metadata.title.is_none() {
        document.metadata.title = title.map(ToOwned::to_owned);
    }
    if document.metadata.provenance.source.is_none() {
        document.metadata.provenance.source = Some(source.display().to_string());
    }
    if document.metadata.provenance.revision.is_none() {
        document.metadata.provenance.revision = Some(mtime_revision(source));
    }
    document.metadata.provenance.ingested = Some(ingested_at.to_owned());
    document.metadata.source_hash = Some(content_id(bytes));
    Ok(format!(
        "{}{}\n",
        render_frontmatter(&document.metadata),
        document.body.trim_end()
    ))
}

fn rel_of(scope_root: &Path, target: &Path) -> String {
    match target.strip_prefix(scope_root) {
        Ok(tail) => tail.display().to_string(),
        Err(_) => target.display().to_string(),
    }
}

/// Ingests a directory recursively (all supported files).
///
/// # Errors
/// Any per-file error aborts ingestion (bounded, no partial silent state:
/// files already copied stay valid documents).
pub fn ingest_dir(
    source_dir: &Path,
    scope_root: &Path,
    scope: ScopeKind,
) -> Result<Vec<IngestedRecord>, IngestError> {
    let mut records = Vec::new();
    for entry in walkdir::WalkDir::new(source_dir)
        .follow_links(false)
        .max_depth(6)
        .sort_by_file_name()
    {
        let entry =
            entry.map_err(|error| IngestError::Io(std::io::Error::other(error.to_string())))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if crate::index::is_indexable(&name) {
            records.push(ingest_file(entry.path(), scope_root, scope, None)?);
        }
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_markdown_with_provenance_and_dedupes() {
        let tmp = tempfile::tempdir().expect("tmp");
        let scope_root = tmp.path().join("kb");
        let src_dir = tempfile::tempdir_in(tmp.path()).expect("src");
        let src = src_dir.path().join("payments.md");
        std::fs::write(&src, "# Payments\n\nCaptures and refunds.\n").expect("write");

        let first = ingest_file(&src, &scope_root, ScopeKind::Repository, None).expect("ingest");
        assert!(!first.skipped_duplicate && !first.in_place);
        assert!(first.rel_path.starts_with("imported/"));
        let stored = std::fs::read_to_string(&first.path).expect("read");
        assert!(stored.contains("source: "));
        assert!(stored.contains("ingested: "));

        let second =
            ingest_file(&src, &scope_root, ScopeKind::Repository, None).expect("re-ingest");
        assert!(second.skipped_duplicate, "identical content is deduped");

        // Different content, same name: new doc, no overwrite.
        std::fs::write(&src, "# Payments\n\nv2 lifecycle.\n").expect("write");
        let third = ingest_file(&src, &scope_root, ScopeKind::Repository, None).expect("ingest");
        assert_ne!(third.path, first.path);
        assert!(third.rel_path.contains('-'));
    }

    #[test]
    fn structured_refs_kept_byte_identical_with_sidecar() {
        let tmp = tempfile::tempdir().expect("tmp");
        let scope_root = tmp.path().join("kb");
        let src = tmp.path().join("api.openapi.json");
        std::fs::write(&src, b"{\"openapi\":\"3.1\"}").expect("write");
        let record = ingest_file(&src, &scope_root, ScopeKind::Repository, None).expect("ingest");
        assert_eq!(
            std::fs::read(&record.path).expect("read"),
            b"{\"openapi\":\"3.1\"}".to_vec(),
            "structured reference is not reformatted"
        );
        let sidecar = std::fs::read_to_string(sidecar_path(&record.path)).expect("sidecar");
        assert!(sidecar.contains("\"source\""));
        assert!(sidecar.contains("revision"));
    }

    #[test]
    fn in_place_files_are_not_copied() {
        let tmp = tempfile::tempdir().expect("tmp");
        let scope_root = tmp.path().join("kb");
        std::fs::create_dir_all(scope_root.join("domain")).expect("scope");
        let src = scope_root.join("domain/auth.md");
        std::fs::write(&src, "# Auth\n\nSessions and tokens.\n").expect("write");
        let record = ingest_file(&src, &scope_root, ScopeKind::Repository, None).expect("ingest");
        assert!(record.in_place);
        assert_eq!(record.rel_path, "domain/auth.md");
    }

    #[test]
    fn directories_ingest_all_supported_files() {
        let tmp = tempfile::tempdir().expect("tmp");
        let scope_root = tmp.path().join("kb");
        let src_dir = tempfile::tempdir_in(tmp.path()).expect("src");
        std::fs::write(src_dir.path().join("a.md"), "# A\n\nAlpha.\n").expect("write");
        std::fs::write(src_dir.path().join("b.txt"), "not ingestable").expect("write");
        std::fs::create_dir_all(src_dir.path().join("nested")).expect("dir");
        std::fs::write(src_dir.path().join("nested/c.md"), "# C\n\nGamma.\n").expect("write");
        let records =
            ingest_dir(src_dir.path(), &scope_root, ScopeKind::Repository).expect("ingest");
        assert_eq!(records.len(), 2, "only supported files index");
    }
}
