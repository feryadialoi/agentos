//! The knowledge engine: index coordination, retrieval with citations, and
//! catalog views shared by the CLI, agent tools, and MCP.
//!
//! Design invariants (ADR 0029):
//! - the engine never writes document content except through the ingestion
//!   and maintenance flows (proposals); the index is derived data;
//! - retrieval is bounded: query → ranked sections → snippets, never the
//!   whole knowledge base;
//! - documents that fail validation are excluded from retrieval but stay
//!   visible in the catalog for operators (trust before convenience);
//! - scope isolation is structural: only scopes bound to the execution
//!   context (see [`crate::scope::resolve`]) are ever indexed or searched.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use crate::document::{DocStatus, validate};
use crate::hash::content_id;
use crate::index::{
    FORMAT_VERSION, IndexedDocument, ScopeIndex, fingerprint, index_document, is_indexable,
    read_document, tokenize,
};
use crate::maintain;
use crate::scope::{KnowledgeContext, ScopeBinding, ScopeError, ScopeKind};

/// A retrieval citation: originating document plus section.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Citation {
    pub doc_id: String,
    pub doc_title: String,
    /// Absolute path of the document on disk.
    pub path: String,
    pub scope: ScopeKind,
    pub rel_path: String,
    /// Section anchor within the document.
    pub section_anchor: String,
    /// Heading path of the cited section (closest heading first).
    pub heading_path: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Snippet {
    pub anchor: String,
    pub heading_path: Vec<String>,
    pub text: String,
}

/// A ranked retrieval result.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchHit {
    pub doc_id: String,
    pub title: String,
    pub scope: ScopeKind,
    pub rel_path: String,
    pub path: String,
    pub score: f64,
    pub status: DocStatus,
    pub generated: bool,
    pub verified: bool,
    pub stale: Option<String>,
    pub snippets: Vec<Snippet>,
    pub citation: Citation,
}

/// Catalog view for discovery (`knowledge list`, MCP `resources/list`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct CatalogEntry {
    pub doc_id: String,
    pub title: String,
    pub scope: ScopeKind,
    pub rel_path: String,
    pub path: String,
    pub status: DocStatus,
    pub generated: bool,
    pub verified: bool,
    /// Generated but not yet human-approved (never authoritative).
    pub generated_unapproved: bool,
    pub sections: usize,
    pub stale: Option<String>,
    pub validation_errors: Vec<String>,
    pub validation_warnings: Vec<String>,
}

/// A document (or one of its sections) opened for reading.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DocumentView {
    pub doc_id: String,
    pub title: String,
    pub scope: ScopeKind,
    pub path: String,
    pub rel_path: String,
    pub citation: Citation,
    /// Selected content (whole document bounded, or one section).
    pub content: String,
    pub truncated: bool,
    /// All section anchors of the document, in order.
    pub sections: Vec<SectionRef>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SectionRef {
    pub anchor: String,
    pub heading_path: Vec<String>,
}

/// Retrieval options.
#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    /// Restrict to these scope kinds (part of the authorization model).
    pub scopes: Option<Vec<ScopeKind>>,
    /// Maximum number of hits (default 8).
    pub limit: Option<usize>,
}

/// Engine failures.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("scope resolution failed: {0}")]
    Scope(String),
    #[error("unknown document id: {0}")]
    UnknownDocument(String),
    #[error("document {doc} is excluded from retrieval: {reason}")]
    Rejected { doc: String, reason: String },
    #[error("index storage failed: {0}")]
    Storage(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl From<ScopeError> for EngineError {
    fn from(error: ScopeError) -> Self {
        Self::Scope(error.to_string())
    }
}

/// ISO 8601 UTC timestamp, dependency-free and deterministic.
#[must_use]
pub fn iso_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("{}-{}", unix_date(secs), unix_time(secs))
}

fn unix_date(secs: u64) -> String {
    // Civil-from-days (Howard Hinnant's algorithm).
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn unix_time(secs: u64) -> String {
    let rem = secs % 86_400;
    format!(
        "{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// ISO timestamp for a unix seconds value (negative values clamp to epoch).
#[must_use]
pub fn iso_timestamp(secs: i64) -> String {
    format!(
        "{}-{}",
        unix_date(u64::try_from(secs.max(0)).unwrap_or(0)),
        unix_time(u64::try_from(secs.max(0)).unwrap_or(0))
    )
}

/// The engine over one resolved knowledge context.
pub struct KnowledgeEngine {
    /// Resolved scopes, most-specific first.
    pub ctx: KnowledgeContext,
    index_dir: std::path::PathBuf,
    cached: Mutex<Option<Vec<ScopeIndex>>>,
}

/// A document with its scope pre-materialized for scoring.
struct PreparedDoc {
    scope: ScopeKind,
    scope_root: String,
    doc: IndexedDocument,
    /// Title + tag terms (strongly boosted).
    title_terms: BTreeSet<String>,
    /// Per-section body term frequencies (section order preserved).
    body_tf: Vec<BTreeMap<String, u32>>,
    /// Per-section heading-term frequencies.
    heading_tf: Vec<BTreeMap<String, u32>>,
}

/// Writes bytes atomically (temp + rename) so an index is never partial.
fn write_atomic(path: &Path, bytes: Vec<u8>) -> std::io::Result<()> {
    let tmp_dir = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "index path has no parent")
    })?;
    std::fs::create_dir_all(tmp_dir)?;
    let tmp = tmp_dir.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        &content_id(&bytes)[..8]
    ));
    {
        use std::io::Write as _;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

impl KnowledgeEngine {
    /// Builds an engine for a resolved context.
    #[must_use]
    pub fn new(ctx: KnowledgeContext, home: &Path) -> Self {
        Self {
            ctx,
            index_dir: home.join(".agentos").join("data").join("knowledge-index"),
            cached: Mutex::new(None),
        }
    }

    /// Stored index file path for a scope. Global is unkeyed; scope-keyed
    /// files carry a root-path hash (deterministic, rebuild-safe).
    #[must_use]
    pub fn index_path(&self, binding: &ScopeBinding) -> std::path::PathBuf {
        let name = match binding.kind {
            ScopeKind::Global => "global".to_owned(),
            other => format!(
                "{}-{}",
                other.id_prefix(),
                &content_id(binding.root.display().to_string().as_bytes())[..8]
            ),
        };
        self.index_dir.join(format!("{name}.json"))
    }

    /// Loads cached scope indexes, materializing them if needed.
    ///
    /// # Errors
    /// Propagates scope or storage failures.
    pub fn ensure_indexed(&self) -> Result<Vec<ScopeIndex>, EngineError> {
        let mut cache = self.cached.lock().expect("index mutex poisoned");
        if let Some(indexes) = cache.as_ref() {
            return Ok(indexes.clone());
        }
        let indexes = self.build_all()?;
        *cache = Some(indexes.clone());
        Ok(indexes)
    }

    /// Forces reindexing (`agentos knowledge reindex`). `full` drops stored
    /// index files first so the next pass replays every document.
    ///
    /// # Errors
    /// Propagates storage failures.
    pub fn reindex(&self, full: bool) -> Result<Vec<ScopeIndex>, EngineError> {
        if full {
            for binding in &self.ctx.scopes {
                let _ = std::fs::remove_file(self.index_path(binding));
            }
        }
        *self.cached.lock().expect("index mutex poisoned") = None;
        let indexes = self.build_all()?;
        *self.cached.lock().expect("index mutex poisoned") = Some(indexes.clone());
        Ok(indexes)
    }

    fn build_all(&self) -> Result<Vec<ScopeIndex>, EngineError> {
        self.ctx
            .scopes
            .iter()
            .map(|binding| self.build_scope(binding))
            .collect()
    }

    /// Incrementally (re)indexes one scope and persists its index file:
    /// unchanged fingerprints skip re-parse, removed files leave the index,
    /// and a full rebuild is deterministic.
    fn build_scope(&self, binding: &ScopeBinding) -> Result<ScopeIndex, EngineError> {
        let path = self.index_path(binding);
        let previous: Option<ScopeIndex> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ScopeIndex>(&bytes).ok())
            .filter(|index| {
                index.format_version == FORMAT_VERSION
                    && index.root == binding.root.display().to_string()
            });
        let kept: Vec<IndexedDocument> = previous
            .as_ref()
            .map_or_else(Vec::new, |index| index.docs.clone());

        // Walk the scope root for indexable files (sorted for determinism).
        let mut walked: Vec<(std::path::PathBuf, String)> = Vec::new();
        if binding.root.is_dir() {
            for entry in walkdir::WalkDir::new(&binding.root)
                .follow_links(false)
                .max_depth(6)
                .sort_by_file_name()
            {
                let entry = entry.map_err(|e| EngineError::Storage(e.to_string()))?;
                if !entry.file_type().is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if !is_indexable(&name) {
                    continue;
                }
                let rel = entry
                    .path()
                    .strip_prefix(&binding.root)
                    .map_or(name.clone(), |tail| tail.to_string_lossy().into_owned());
                walked.push((entry.path().to_path_buf(), rel));
            }
        }

        let mut docs: Vec<IndexedDocument> = Vec::with_capacity(walked.len());
        let mut changed = false;
        for (abs_path, rel_path) in walked {
            let existing = kept.iter().find(|doc| doc.rel_path == rel_path);
            let fp = fingerprint(&abs_path).map_err(EngineError::Io)?;
            if let Some(kept_doc) = existing.filter(|doc| {
                doc.size == fp.size
                    && doc.mtime_secs == fp.mtime_secs
                    && doc.content_hash == fp.hash
            }) {
                docs.push(kept_doc.clone());
                continue;
            }
            changed = true;
            let (document, structured) = read_document(&abs_path).map_err(EngineError::Io)?;
            let mut document = document;
            if structured {
                // Preserve true source identity for structured references.
                if document.metadata.provenance.source.is_none() {
                    document.metadata.provenance.source = Some(rel_ref(&binding.root, &abs_path));
                }
                if document.metadata.kind.is_none() {
                    document.metadata.kind = Some("reference".into());
                }
            }
            let (errors, warnings) = validate(&document);
            if !errors.is_empty() {
                tracing::warn!(path = %abs_path.display(), errors = ?errors, "knowledge document failed okf validation");
            }
            docs.push(index_document(
                binding.kind,
                &abs_path,
                &rel_path,
                &document,
                &fp,
                errors,
                warnings,
            ));
        }
        // Deleted files are excluded naturally: they are no longer walked,
        // so their index entries simply disappear — the docs comparison
        // below marks the pass changed when content moved.
        docs.sort_by(|a, b| a.id.cmp(&b.id));
        docs.dedup_by(|a, b| a.id == b.id);

        let built_at = match (changed, previous.as_ref()) {
            (true, _) | (false, None) => iso_now(),
            (false, Some(prev)) => prev.built_at.clone(),
        };
        let index = ScopeIndex {
            format_version: FORMAT_VERSION,
            scope: binding.kind,
            root: binding.root.display().to_string(),
            docs,
            built_at,
        };
        let unchanged = previous
            .as_ref()
            .is_some_and(|prev| prev.docs == index.docs);
        if changed || !unchanged {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(EngineError::Io)?;
            }
            write_atomic(
                &path,
                serde_json::to_vec_pretty(&index)
                    .map_err(|e| EngineError::Storage(e.to_string()))?,
            )
            .map_err(EngineError::Io)?;
        }
        Ok(index)
    }

    /// Ranked full-text search with scope-aware filtering and citations.
    ///
    /// Ranking: per-section TF·IDF with heading (×2) and title/tag (×4)
    /// boosts, times query coverage, scope specificity, document status,
    /// and a small freshness factor. Ordering is deterministic with id
    /// tie-breaks.
    ///
    /// # Errors
    /// Propagates indexing failures.
    pub fn search(
        &self,
        query: &str,
        options: &SearchOptions,
    ) -> Result<Vec<SearchHit>, EngineError> {
        let limit = options.limit.unwrap_or(8).max(1);
        let indexes = self.ensure_indexed()?;

        // Prepare candidates: valid documents in authorized scopes.
        let mut prepared: Vec<PreparedDoc> = Vec::new();
        for index in &indexes {
            if let Some(allowed) = &options.scopes
                && !allowed.contains(&index.scope)
            {
                continue;
            }
            for doc in &index.docs {
                if !doc.validation_errors.is_empty() {
                    continue;
                }
                let title_terms: BTreeSet<String> = tokenize(&doc.title)
                    .into_iter()
                    .chain(doc.tags.iter().flat_map(|tag| tokenize(tag)))
                    .collect();
                let mut body_tf = Vec::with_capacity(doc.sections.len());
                let mut heading_tf = Vec::with_capacity(doc.sections.len());
                for section in &doc.sections {
                    body_tf.push(term_counts(&section.text));
                    heading_tf.push(term_counts(&section.heading_path.join(" ")));
                }
                prepared.push(PreparedDoc {
                    scope: index.scope,
                    scope_root: index.root.clone(),
                    doc: doc.clone(),
                    title_terms,
                    body_tf,
                    heading_tf,
                });
            }
        }

        let unique_terms: Vec<String> = {
            let mut set: Vec<String> = tokenize(query);
            set.sort();
            set.dedup();
            set
        };
        if unique_terms.is_empty() {
            return Ok(Vec::new());
        }
        let n_docs = prepared.len() as f64;
        let doc_freq: HashMap<&str, usize> = {
            let mut freq: HashMap<&str, usize> = HashMap::new();
            for prep in &prepared {
                let mut seen: HashSet<&str> = HashSet::new();
                for term in prep.title_terms.iter().map(String::as_str) {
                    if unique_terms.binary_search(&term.to_owned()).is_ok() {
                        seen.insert(term);
                    }
                }
                for (body, heading) in prep.body_tf.iter().zip(&prep.heading_tf) {
                    for term in body.keys().map(String::as_str) {
                        seen.insert(term);
                    }
                    for term in heading.keys().map(String::as_str) {
                        seen.insert(term);
                    }
                }
                for term in seen {
                    *freq.entry(term).or_default() += 1;
                }
            }
            freq
        };
        let idf = |term: &str| {
            let df = doc_freq.get(term).copied().unwrap_or(0) as f64;
            (1.0 + n_docs / (df + 1.0)).ln()
        };

        #[derive(Clone)]
        struct BestSection {
            anchor: String,
            heading_path: Vec<String>,
            text: String,
            score: f64,
        }
        #[derive(Clone)]
        struct RankedDoc {
            scope: ScopeKind,
            root: String,
            doc: IndexedDocument,
        }
        let mut ranked: Vec<(RankedDoc, Vec<BestSection>, f64, String)> = Vec::new();
        for prep in &prepared {
            let mut matched: HashSet<&str> = HashSet::new();
            let mut best: Vec<BestSection> = Vec::new();
            let mut total = 0.0;
            for (sec_idx, section) in prep.doc.sections.iter().enumerate() {
                let body = &prep.body_tf[sec_idx];
                let heading = &prep.heading_tf[sec_idx];
                let mut section_score = 0.0;
                for term in &unique_terms {
                    let tf = body.get(term.as_str()).copied().map_or(0.0, |tf| tf as f64);
                    let hf = heading
                        .get(term.as_str())
                        .copied()
                        .map_or(0.0, |hf| hf as f64);
                    if tf + hf == 0.0 {
                        continue;
                    }
                    matched.insert(term.as_str());
                    section_score += tf.min(3.0) * idf(term) + hf.min(6.0) * 2.0 * idf(term);
                }
                if section_score > 0.0 {
                    best.push(BestSection {
                        anchor: section.anchor.clone(),
                        heading_path: section.heading_path.clone(),
                        text: section.text.clone(),
                        score: section_score,
                    });
                    total += section_score;
                }
            }
            for term in &unique_terms {
                if prep.title_terms.contains(term) {
                    matched.insert(term.as_str());
                    total += 4.0 * idf(term);
                }
            }
            if matched.is_empty() || total <= 0.0 {
                continue;
            }
            let coverage = matched.len() as f64 / unique_terms.len() as f64;
            let freshness = 1.0 + 0.1 / (1.0 + age_days(prep.doc.mtime_secs));
            let score = total
                * coverage
                * prep.scope.specificity_boost()
                * prep.doc.status.relevance_multiplier()
                * freshness;
            best.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            ranked.push((
                RankedDoc {
                    scope: prep.scope,
                    doc: prep.doc.clone(),
                    root: prep.scope_root.clone(),
                },
                best,
                score,
                prep.doc.id.clone(),
            ));
        }

        ranked.sort_by(|a, b| {
            b.2.partial_cmp(&a.2)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.3.cmp(&b.3))
        });

        let hits = ranked
            .into_iter()
            .take(limit)
            .map(|(prep, best, score, _)| {
                let top = best.first().expect("at least one scored section").clone();
                SearchHit {
                    doc_id: prep.doc.id.clone(),
                    title: prep.doc.title.clone(),
                    scope: prep.scope,
                    rel_path: prep.doc.rel_path.clone(),
                    path: prep.doc.path.clone(),
                    score,
                    status: prep.doc.status,
                    generated: prep.doc.generated,
                    verified: prep.doc.verified,
                    stale: maintain::staleness(Path::new(&prep.root), &prep.doc),
                    snippets: best
                        .into_iter()
                        .take(2)
                        .map(|section| Snippet {
                            anchor: section.anchor,
                            heading_path: section.heading_path,
                            text: crate::index::truncate_text(&section.text, 512),
                        })
                        .collect(),
                    citation: Citation {
                        doc_id: prep.doc.id.clone(),
                        doc_title: prep.doc.title.clone(),
                        path: prep.doc.path.clone(),
                        scope: prep.scope,
                        rel_path: prep.doc.rel_path.clone(),
                        section_anchor: top.anchor.clone(),
                        heading_path: top.heading_path.clone(),
                    },
                }
            })
            .collect();
        Ok(hits)
    }

    /// Reads a document (or a specific section) with bounded output.
    ///
    /// # Errors
    /// Unknown ids, validation-rejected documents, or I/O failures.
    pub fn read(
        &self,
        doc_id: &str,
        section_anchor: Option<&str>,
        max_bytes: usize,
    ) -> Result<DocumentView, EngineError> {
        let indexes = self.ensure_indexed()?;
        for index in &indexes {
            for doc in &index.docs {
                if doc.id != doc_id {
                    continue;
                }
                if !doc.validation_errors.is_empty() {
                    return Err(EngineError::Rejected {
                        doc: doc_id.to_owned(),
                        reason: doc.validation_errors.join("; "),
                    });
                }
                return self.read_inner(index, doc, section_anchor, max_bytes);
            }
        }
        Err(EngineError::UnknownDocument(doc_id.to_owned()))
    }

    fn read_inner(
        &self,
        index: &ScopeIndex,
        doc: &IndexedDocument,
        section_anchor: Option<&str>,
        max_bytes: usize,
    ) -> Result<DocumentView, EngineError> {
        let citation_for = |anchor: String, heading: Vec<String>| Citation {
            doc_id: doc.id.clone(),
            doc_title: doc.title.clone(),
            path: doc.path.clone(),
            scope: index.scope,
            rel_path: doc.rel_path.clone(),
            section_anchor: anchor,
            heading_path: heading,
        };
        let sections = doc
            .sections
            .iter()
            .map(|section| SectionRef {
                anchor: section.anchor.clone(),
                heading_path: section.heading_path.clone(),
            })
            .collect();
        if let Some(anchor) = section_anchor {
            let section = doc
                .sections
                .iter()
                .find(|section| section.anchor == anchor)
                .ok_or_else(|| EngineError::UnknownDocument(format!("{}#{anchor}", doc.id)))?;
            let (content, truncated) = truncate_with_marker(&section.text, max_bytes);
            return Ok(DocumentView {
                doc_id: doc.id.clone(),
                title: section
                    .heading_path
                    .last()
                    .cloned()
                    .unwrap_or_else(|| doc.title.clone()),
                scope: index.scope,
                path: doc.path.clone(),
                rel_path: doc.rel_path.clone(),
                citation: citation_for(section.anchor.clone(), section.heading_path.clone()),
                content,
                truncated,
                sections,
            });
        }
        let raw = std::fs::read(&doc.path)
            .map_err(EngineError::Io)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())?;
        let (content, truncated) = truncate_with_marker(&raw, max_bytes);
        let first = doc.sections.first();
        let (anchor, heading) = first.map_or_else(
            || (String::from("preamble"), vec![String::from("(preamble)")]),
            |section| (section.anchor.clone(), section.heading_path.clone()),
        );
        Ok(DocumentView {
            doc_id: doc.id.clone(),
            title: doc.title.clone(),
            scope: index.scope,
            path: doc.path.clone(),
            rel_path: doc.rel_path.clone(),
            citation: citation_for(anchor, heading),
            content,
            truncated,
            sections,
        })
    }

    /// Discovery catalog across all bound scopes.
    ///
    /// # Errors
    /// Propagates indexing failures.
    pub fn catalog(&self) -> Result<Vec<CatalogEntry>, EngineError> {
        let indexes = self.ensure_indexed()?;
        let mut entries = Vec::new();
        for index in &indexes {
            for doc in &index.docs {
                entries.push(CatalogEntry {
                    doc_id: doc.id.clone(),
                    title: doc.title.clone(),
                    scope: index.scope,
                    rel_path: doc.rel_path.clone(),
                    path: doc.path.clone(),
                    status: doc.status,
                    generated: doc.generated,
                    verified: doc.verified,
                    generated_unapproved: doc.generated && !doc.verified,
                    sections: doc.sections.len(),
                    stale: maintain::staleness(Path::new(&index.root), doc),
                    validation_errors: doc.validation_errors.clone(),
                    validation_warnings: doc.validation_warnings.clone(),
                });
            }
        }
        Ok(entries)
    }
}

fn term_counts(text: &str) -> BTreeMap<String, u32> {
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    for term in tokenize(text) {
        *counts.entry(term).or_default() += 1;
    }
    counts
}

fn age_days(mtime_secs: i64) -> f64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    (now - mtime_secs).max(0) as f64 / 86_400.0
}

/// Source-relative display for provenance of structured references.
fn rel_ref(root: &Path, file_path: &Path) -> String {
    match file_path.strip_prefix(root) {
        Ok(tail) => tail.display().to_string(),
        Err(_) => file_path.display().to_string(),
    }
}

/// Bound-safe truncation returning `(content, truncated)`.
fn truncate_with_marker(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    (crate::index::truncate_text(text, max_bytes), true)
}
