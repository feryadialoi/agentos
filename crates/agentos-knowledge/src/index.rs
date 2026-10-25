//! Filesystem-backed, rebuildable full-text index of knowledge documents.
//!
//! One JSON index file per scope (under `~/.agentos/data/knowledge-index/`,
//! keyed by scope kind + root hash). Index files store documents with their
//! sections; term postings are rebuilt in memory on load — cheap,
//! deterministic, and never authoritative (the documents on disk are).
//!
//! Incremental updates keep documents whose fingerprint (size + mtime +
//! content hash) is unchanged, so re-indexing without changes is a cheap
//! scan. A full rebuild produces identical results from identical documents.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::document::{DocStatus, Document};
use crate::hash::content_id;
use crate::scope::ScopeKind;

/// Maximum section text retained in the index (bounded context retrieval).
pub const MAX_SECTION_TEXT: usize = 16 * 1024;

/// One headings-delimited section of a document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Section {
    /// Stable within-document anchor (`kebab-slug` of the heading path).
    pub anchor: String,
    /// Heading path, closest heading first.
    pub heading_path: Vec<String>,
    /// Heading level (1..=4); 0 for the preamble before any heading.
    pub level: u8,
    /// Bounded section text.
    pub text: String,
}

/// An indexed document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexedDocument {
    /// Scope-unique, stable document id (`<prefix>-<path-slug>`).
    pub id: String,
    /// Path relative to the scope root (posix separators).
    pub rel_path: String,
    /// Absolute path at index time.
    pub path: String,
    /// Title (frontmatter or first heading).
    pub title: String,
    pub status: DocStatus,
    /// Produced by generation (never published without approval).
    pub generated: bool,
    /// Human-approved.
    pub verified: bool,
    /// Provenance: original source, revision, ingestion timestamp.
    pub source: Option<String>,
    pub revision: Option<String>,
    pub ingested_at: Option<String>,
    /// Tags (verbatim from frontmatter).
    pub tags: Vec<String>,
    /// Source content hash at ingestion (drift detection).
    #[serde(default)]
    pub source_hash: Option<String>,
    /// Content identity (FNV-1a 64 hex).
    pub content_hash: String,
    /// File size in bytes at index time.
    pub size: u64,
    /// Modification time (unix seconds) at index time.
    pub mtime_secs: i64,
    /// Deterministically ordered sections.
    pub sections: Vec<Section>,
    /// Validation findings from [`crate::document::validate`].
    pub validation_errors: Vec<String>,
    pub validation_warnings: Vec<String>,
}

/// The stored index of one scope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScopeIndex {
    /// Index format version (bump on incompatible changes).
    pub format_version: u32,
    pub scope: ScopeKind,
    /// Canonical scope root at index time.
    pub root: String,
    /// Indexed documents, sorted by id for deterministic files.
    pub docs: Vec<IndexedDocument>,
    /// ISO build timestamp of the last pass.
    pub built_at: String,
}

pub const FORMAT_VERSION: u32 = 1;

/// Files that participate in indexing: Markdown documents plus structured
/// references (OpenAPI/JSON) — no proprietary format is invented.
pub fn is_indexable(file_name: &str) -> bool {
    file_name.ends_with(".md")
        || file_name.ends_with(".markdown")
        || file_name.ends_with(".json")
        || file_name.ends_with(".openapi.yaml")
        || file_name.ends_with(".openapi.yml")
}

/// Fingerprint used to skip unchanged files during incremental updates.
#[derive(Debug, Clone, PartialEq)]
pub struct Fingerprint {
    pub size: u64,
    pub mtime_secs: i64,
    pub hash: String,
}

/// Matches an existing index entry whose fingerprint covers a file (no
/// re-parse needed).
pub fn find_unchanged<'a>(
    docs: &'a [IndexedDocument],
    rel_path: &str,
    fingerprint: &Fingerprint,
) -> Option<&'a IndexedDocument> {
    docs.iter().find(|doc| {
        doc.rel_path == rel_path
            && doc.size == fingerprint.size
            && doc.mtime_secs == fingerprint.mtime_secs
            && doc.content_hash == fingerprint.hash
    })
}

/// Computes the fingerprint for a file (symlink-tolerant reads).
///
/// # Errors
/// Returns I/O errors for unreadable files.
pub fn fingerprint(path: &Path) -> std::io::Result<Fingerprint> {
    let meta = std::fs::symlink_metadata(path)?;
    #[cfg(unix)]
    let (size, mtime) = {
        use std::os::unix::fs::MetadataExt as _;
        (meta.len(), meta.mtime())
    };
    #[cfg(not(unix))]
    let (size, mtime) = {
        let size = meta.len();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        (size, mtime)
    };
    let hash = content_id(&std::fs::read(path)?);
    Ok(Fingerprint {
        size,
        mtime_secs: mtime,
        hash,
    })
}

/// Reads and parses an indexable file. Structured references (JSON/OpenAPI)
/// are wrapped in a synthetic document with `kind: reference` provenance
/// merged from a `.agentos-meta.json` sidecar (recorded at ingestion); the
/// file itself stays byte-valid source material.
///
/// # Errors
/// I/O or frontmatter parse failures propagate.
pub fn read_document(file_path: &Path) -> std::io::Result<(Document, bool)> {
    let parse_error = |what: &str| {
        std::io::Error::other(format!("document parse failure ({what}): {file_path:?}"))
    };
    let bytes = std::fs::read(file_path)?;
    let text = std::string::String::from_utf8_lossy(&bytes);
    let name = file_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let structured = !(name.ends_with(".md") || name.ends_with(".markdown"));
    if structured {
        let mut document = Document::from_text(&format!(
            "---\nkind: reference\ntitle: {}\n---\n\n{text}",
            name
        ))
        .map_err(|_| parse_error("reference"))?;
        merge_sidecar(file_path, &mut document);
        return Ok((document, true));
    }
    let mut document = Document::from_text(&text).map_err(|_| parse_error("markdown"))?;
    merge_sidecar(file_path, &mut document);
    Ok((document, false))
}

/// Merges `.agentos-meta.json` sidecar provenance when present.
fn merge_sidecar(file_path: &Path, document: &mut Document) {
    let sidecar = file_path.with_file_name(format!(
        "{}{}",
        file_path
            .file_name()
            .map_or_else(|| String::from("doc"), |n| n.to_string_lossy().into_owned()),
        ".agentos-meta.json"
    ));
    let Ok(bytes) = std::fs::read(&sidecar) else {
        return;
    };
    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return;
    };
    if let Some(source) = parsed.get("source").and_then(serde_json::Value::as_str) {
        document.metadata.provenance.source = Some(source.to_owned());
    }
    if let Some(revision) = parsed.get("revision").and_then(serde_json::Value::as_str) {
        document.metadata.provenance.revision = Some(revision.to_owned());
    }
    if let Some(ingested) = parsed.get("ingested").and_then(serde_json::Value::as_str) {
        document.metadata.provenance.ingested = Some(ingested.to_owned());
    }
    if let Some(kind) = parsed.get("kind").and_then(serde_json::Value::as_str) {
        document.metadata.kind = Some(kind.to_owned());
    }
    if let Some(hash) = parsed
        .get("source_hash")
        .and_then(serde_json::Value::as_str)
    {
        document.metadata.source_hash = Some(hash.to_owned());
    }
}

/// Kebab slug for stable ids.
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

/// Derives the stable document id within a scope.
#[must_use]
pub fn document_id(scope: ScopeKind, rel_path: &str) -> String {
    let base = rel_path
        .trim_end_matches(".md")
        .trim_end_matches(".markdown");
    format!("{}-{}", scope.id_prefix(), slugify(base))
}

const STOPWORDS: [&str; 18] = [
    "the", "and", "for", "are", "this", "that", "with", "have", "has", "not", "but", "its", "our",
    "their", "will", "can", "into", "from",
];

/// Splits an identifier term into fragments (camelCase, snake_case, dashes,
/// digit boundaries): `paymentsAPI_v2` → `paymentsapi`, `payments`, `api`.
#[must_use]
pub fn split_identifier(term: &str) -> Vec<String> {
    if term.len() > 32 {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut prev_is_lower = false;
    let mut prev_is_digit = false;
    for ch in term.chars() {
        if ch.is_ascii_uppercase() && prev_is_lower && !current.is_empty() {
            parts.push(std::mem::take(&mut current).to_ascii_lowercase());
        } else if prev_is_digit && ch.is_ascii_digit() {
            // keep digits together
        } else if !current.is_empty() && prev_is_digit && !ch.is_ascii_digit() {
            parts.push(std::mem::take(&mut current).to_ascii_lowercase());
        }
        current.push(ch);
        prev_is_lower = ch.is_ascii_lowercase();
        prev_is_digit = ch.is_ascii_digit();
    }
    if !current.is_empty() {
        parts.push(current.to_ascii_lowercase());
    }
    parts
}

/// Lowercase term extraction from text.
#[must_use]
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for word in text.split(|c: char| !c.is_ascii_alphanumeric()) {
        if word.len() < 2 {
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if STOPWORDS.contains(&lower.as_str()) {
            continue;
        }
        if word.chars().any(|c| c.is_ascii_uppercase()) {
            tokens.extend(split_identifier(word));
        } else if word.contains('_') {
            tokens.extend(
                lower
                    .split('_')
                    .filter(|t| t.len() >= 2)
                    .map(ToOwned::to_owned),
            );
        }
        tokens.push(lower);
    }
    tokens
}

/// Deterministically splits a body into sections keyed by headings, with
/// empty sections dropped and text bounded to [`MAX_SECTION_TEXT`].
#[must_use]
pub fn split_sections(body: &str) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    let mut stack: Vec<(u8, String)> = Vec::new();
    let mut current = String::new();

    for line in body.lines() {
        let rest = line.trim_start_matches('#');
        let is_heading = line.starts_with('#') && (rest.is_empty() || rest.starts_with(' '));
        let level = (line.chars().take_while(|c| *c == '#').count() as u8).min(4);
        if is_heading && level >= 1 {
            push_section(&mut sections, &stack, &current);
            let title = line.trim_start_matches('#').trim().to_owned();
            stack.retain(|(lvl, _)| *lvl < level);
            stack.push((level, title));
            current.clear();
        } else {
            current.push_str(line);
            current.push('\n');
        }
    }
    push_section(&mut sections, &stack, &current);
    sections
}

fn push_section(sections: &mut Vec<Section>, stack: &[(u8, String)], text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let (heading_path, level, anchor): (Vec<String>, u8, String) = if stack.is_empty() {
        (Vec::new(), 0, String::from("preamble"))
    } else {
        let path: Vec<String> = stack.iter().rev().map(|(_, title)| title.clone()).collect();
        let anchor_source: Vec<String> = stack.iter().map(|(_, title)| title.clone()).collect(); // topmost-first
        (
            path,
            stack[stack.len() - 1].0,
            slugify(&anchor_source.join("-")),
        )
    };
    let bounded = truncate_text(trimmed, MAX_SECTION_TEXT);
    sections.push(Section {
        anchor,
        heading_path,
        level,
        text: bounded,
    });
}

/// Character-boundary-safe truncation with a marker.
#[must_use]
pub fn truncate_text(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[truncated]", &text[..end])
}

/// Indexes one parsed document into [`IndexedDocument`].
#[must_use]
pub fn index_document(
    scope: ScopeKind,
    file_path: &Path,
    rel_path: &str,
    doc: &Document,
    fp: &Fingerprint,
    validation_errors: Vec<String>,
    validation_warnings: Vec<String>,
) -> IndexedDocument {
    let sections = split_sections(&doc.body);
    let title = doc
        .metadata
        .title
        .clone()
        .or_else(|| {
            sections
                .first()
                .and_then(|s| s.heading_path.last().cloned())
        })
        .unwrap_or_else(|| {
            let text = sections.first().map_or(rel_path, |s| s.text.as_str());
            text.chars().take(60).collect()
        });
    IndexedDocument {
        id: document_id(scope, rel_path),
        rel_path: rel_path.to_owned(),
        path: file_path.display().to_string(),
        title,
        status: doc.metadata.effective_status(),
        generated: doc.metadata.generated,
        verified: doc.metadata.verified,
        source: doc.metadata.provenance.source.clone(),
        revision: doc.metadata.provenance.revision.clone(),
        ingested_at: doc.metadata.provenance.ingested.clone(),
        tags: doc.metadata.tags.clone(),
        source_hash: doc.metadata.source_hash.clone(),
        content_hash: fp.hash.clone(),
        size: fp.size,
        mtime_secs: fp.mtime_secs,
        sections,
        validation_errors,
        validation_warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_sections_by_heading_with_stable_anchors() {
        let body = "# Payments\n\nPay lifecycle body.\n\n## Lifecycle\n\nCaptures and refunds.\n\nBetween headings.\n# Glossary\n\nTerms live here.\n";
        let sections = split_sections(body);
        let summary: Vec<(u8, String)> = sections
            .iter()
            .map(|s| (s.level, s.heading_path.join(">")))
            .collect();
        assert_eq!(
            summary,
            vec![
                (1, "Payments".into()),
                (2, "Lifecycle>Payments".into()),
                (1, "Glossary".into()),
            ]
        );
        assert!(sections.iter().all(|s| !s.text.is_empty()));
        assert_eq!(sections[0].anchor, "payments");
        assert_eq!(sections[1].anchor, "payments-lifecycle");
    }

    #[test]
    fn truncates_sections_at_char_boundary() {
        let text = "é".repeat(MAX_SECTION_TEXT + 50);
        let out = truncate_text(&text, MAX_SECTION_TEXT);
        assert!(out.ends_with("[truncated]"));
        let without_marker = out.trim_end_matches("[truncated]\n").trim_end_matches('\n');
        assert!(out.starts_with(&without_marker[..10]));
    }

    #[test]
    fn tokenizer_splits_identifiers_and_snake_case() {
        let tokens = tokenize("paymentsAPI_v2 readiness");
        assert!(tokens.contains(&"paymentsapi".to_owned()));
        assert!(tokens.contains(&"api".to_owned()));
        assert!(tokens.contains(&"readiness".to_owned()));
        assert!(tokens.contains(&"payments".to_owned()));
    }

    #[test]
    fn ids_are_slug_stable() {
        assert_eq!(
            document_id(ScopeKind::Repository, "architecture/payment-lifecycle.md"),
            "repo-architecture-payment-lifecycle"
        );
        assert_eq!(
            document_id(ScopeKind::Global, "Policies.md"),
            "global-policies"
        );
    }

    #[test]
    fn structured_references_wrap_into_documents() {
        let tmp = tempfile::tempdir().expect("tmp");
        let file = tmp.path().join("api.openapi.json");
        std::fs::write(&file, b"{\"openapi\": \"3.1\", \"paths\": {}}").expect("write");
        let (doc, structured) = read_document(&file).expect("read");
        assert!(structured);
        assert_eq!(doc.metadata.kind.as_deref(), Some("reference"));
        assert!(doc.body.contains("openapi"));
    }
}
