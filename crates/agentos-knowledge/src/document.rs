//! Knowledge documents: Markdown with optional OKF-compatible frontmatter.
//!
//! Documents are plain Markdown. Frontmatter (a leading `key: value` block
//! between the first two `---` lines) is optional; documents without it are
//! valid ordinary Markdown with empty metadata. This keeps documents portable
//! and human-readable — the index carries identity, the files stay editable
//! by hand.
//!
//! Supported structured references (`*.json`, `*.openapi.yaml` etc.) ingest
//! as reference documents; no proprietary format is invented.

use std::collections::BTreeMap;

/// Publication state of a knowledge document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocStatus {
    /// Proposed or generated; not yet reviewed.
    Draft,
    /// Reviewed and authoritative.
    Stable,
    /// Explicitly aged out of authority.
    Deprecated,
}

impl DocStatus {
    /// Stable machine label (serde agreement).
    #[must_use]
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Stable => "stable",
            Self::Deprecated => "deprecated",
        }
    }
}

impl std::fmt::Display for DocStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_label())
    }
}

impl DocStatus {
    /// Relevance multiplier applied at retrieval time. Deprecation lowers
    /// user-facing relevance, never access or authority of higher scopes.
    #[must_use]
    pub fn relevance_multiplier(self) -> f64 {
        match self {
            Self::Stable | Self::Draft => 1.0,
            Self::Deprecated => 0.5,
        }
    }
}

/// Provenance of a document: where the original content came from.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Provenance {
    /// Original source path or URI (relative to its scope root when local).
    pub source: Option<String>,
    /// Source revision when available (git SHA, upstream mtime, ETag).
    pub revision: Option<String>,
    /// ISO ingestion timestamp.
    pub ingested: Option<String>,
}

/// Document metadata parsed from OKF-style frontmatter.
///
/// Field naming follows frontmatter keys (snake_case, as written in files).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
pub struct Metadata {
    /// Human-facing title.
    pub title: Option<String>,
    /// Advisory scope tag; the effective scope comes from storage location.
    pub scope: Option<String>,
    pub status: Option<DocStatus>,
    /// When true, content was produced by AgentOS generation, not copied.
    #[serde(default)]
    pub generated: bool,
    /// Verification metadata: true once a human approved generated content.
    #[serde(default)]
    pub verified: bool,
    /// OKF specification version this document claims.
    #[serde(default)]
    pub spec_version: Option<String>,
    /// Classification hint.
    #[serde(default)]
    pub kind: Option<String>,
    /// Free-form tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Author or generator identity.
    pub author: Option<String>,
    /// Flattened provenance keys (`source`, `revision`, `ingested`).
    #[serde(flatten)]
    pub provenance: Provenance,
    /// Content hash of the *source* at ingestion time (drift detection;
    /// for in-place documents this equals the document content hash).
    #[serde(default)]
    pub source_hash: Option<String>,
}

impl Metadata {
    /// Effective status: absent defaults to [`DocStatus::Stable`] for
    /// ordinary (non-generated) documents and [`DocStatus::Draft`] for
    /// generated ones.
    #[must_use]
    pub fn effective_status(&self) -> DocStatus {
        match self.status {
            Some(status) => status,
            None if self.generated => DocStatus::Draft,
            None => DocStatus::Stable,
        }
    }
}

/// A parsed knowledge document.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    /// Parsed frontmatter (possibly empty/default).
    pub metadata: Metadata,
    /// Full raw body text (frontmatter stripped).
    pub body: String,
    /// True when leading frontmatter was present.
    pub has_frontmatter: bool,
}

impl Document {
    /// Parses raw Markdown (with optional frontmatter) into a document.
    ///
    /// # Errors
    /// Returns [`ParseError::Frontmatter`] for malformed metadata blocks.
    pub fn from_text(text: &str) -> Result<Self, ParseError> {
        let (raw_front, body) = split_frontmatter(text);
        let has_frontmatter = raw_front.is_some();
        let mut metadata = match raw_front {
            Some(raw) => parse_metadata(&raw)?,
            None => Metadata::default(),
        };
        if metadata.title.is_none() {
            // Citability: fall back to the first Markdown heading.
            metadata.title = body
                .lines()
                .find_map(|line| {
                    let stripped = line.trim_start_matches('#').trim();
                    line.trim_start()
                        .starts_with('#')
                        .then_some(stripped.to_owned())
                        .filter(|t| !t.is_empty())
                })
                .or_else(|| {
                    body.trim_start_matches('\n').lines().next().and_then(|l| {
                        let t = l.trim();
                        (!t.is_empty()).then(|| t.chars().take(80).collect::<String>())
                    })
                });
        }
        Ok(Self {
            metadata,
            body: body.to_owned(),
            has_frontmatter,
        })
    }
}

/// Parse failure.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("frontmatter is not valid metadata: {0}")]
    Frontmatter(String),
}

/// Extracts the frontmatter block (raw text between the first two `---`
/// lines) and the body.
pub fn split_frontmatter(text: &str) -> (Option<String>, &str) {
    if !text.starts_with("---") {
        return (None, text);
    }
    // Accept both `---\n` and `---\r\n`.
    let after_open = &text[3..];
    let after_open = after_open
        .strip_prefix('\n')
        .or_else(|| after_open.strip_prefix("\r\n"))
        .unwrap_or(after_open);
    let mut close = None;
    for (idx, line) in after_open.split_inclusive('\n').enumerate() {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed == "---" || trimmed == "..." {
            close = Some((idx, line.len()));
            break;
        }
    }
    let Some((idx, closing_bytes)) = close else {
        // No terminator: treat the whole input as ordinary Markdown.
        return (None, text);
    };
    let raw_front = &after_open[..after_open
        .split_inclusive('\n')
        .take(idx)
        .map(str::len)
        .sum::<usize>()];
    let body = &after_open[closing_bytes.min(after_open.len())..];
    (Some(raw_front.to_owned()), body)
}

/// Parses a single `key: value` pair (list values are comma-separated).
fn parse_pair(line: &str) -> Option<(String, String)> {
    let (key, value) = line.split_once(':')?;
    let key = key.trim();
    if key.is_empty() || key.contains(' ') {
        return None;
    }
    let mut value = value.trim().to_owned();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        value = value[1..value.len() - 1].to_owned();
    }
    Some((key.to_owned(), value))
}

/// Parses frontmatter text into [`Metadata`]. Follows the AgentOS skills
/// crate convention: hand-rolled line parsing, no YAML dependency. Nested
/// YAML is not supported by design — documents stay simple.
///
/// # Errors
/// Returns [`ParseError::Frontmatter`] for malformed inside-block lines.
pub fn parse_metadata(raw: &str) -> Result<Metadata, ParseError> {
    let mut metadata = Metadata::default();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = parse_pair(line) else {
            return Err(ParseError::Frontmatter(format!(
                "cannot parse line: {line}"
            )));
        };
        match key.as_str() {
            "title" => metadata.title = Some(value),
            "scope" => metadata.scope = Some(value),
            "status" => {
                metadata.status = Some(
                    serde_json::from_value(serde_json::Value::String(value.clone()))
                        .map_err(|_| ParseError::Frontmatter(format!("unknown status: {value}")))?,
                );
            }
            "generated" | "verified" => {
                let flag = value.to_lowercase();
                let parsed = match flag.as_str() {
                    "true" | "yes" | "1" => true,
                    "false" | "no" | "0" => false,
                    _ => return Err(ParseError::Frontmatter(format!("bad boolean: {value}"))),
                };
                if key == "generated" {
                    metadata.generated = parsed;
                } else {
                    metadata.verified = parsed;
                }
            }
            "spec_version" => metadata.spec_version = Some(value),
            "kind" => metadata.kind = Some(value),
            "tags" => {
                metadata.tags = value
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
            }
            "author" => metadata.author = Some(value),
            "source_hash" => metadata.source_hash = Some(value),
            "source" | "revision" | "ingested" => {
                if key == "source" {
                    metadata.provenance.source = Some(value);
                } else if key == "revision" {
                    metadata.provenance.revision = Some(value);
                } else {
                    metadata.provenance.ingested = Some(value);
                }
            }
            unknown => {
                return Err(ParseError::Frontmatter(format!("unknown key: {unknown}")));
            }
        }
    }
    Ok(metadata)
}

/// Formal spec versions supported by the validator.
pub const SUPPORTED_OKF_VERSIONS: [&str; 1] = ["okf-0.1"];

/// Validates a document against the OKF specification version it claims.
/// Empty `spec_version` means ordinary Markdown: always valid, with warnings
/// only when metadata contradicts itself.
///
/// Returns (errors, warnings); a document with errors must not be indexed as
/// authoritative.
#[must_use]
pub fn validate(document: &Document) -> (Vec<String>, Vec<String>) {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let meta = &document.metadata;
    if let Some(version) = &meta.spec_version
        && !SUPPORTED_OKF_VERSIONS.contains(&version.as_str())
    {
        errors.push(format!(
            "unsupported okf spec_version: {version} (supported: {SUPPORTED_OKF_VERSIONS:?})"
        ));
    }
    if meta.generated && meta.verified && meta.effective_status() != DocStatus::Stable {
        errors.push("generated document is verified but not marked `status: stable`".into());
    }
    if meta.generated && !meta.verified && meta.effective_status() == DocStatus::Stable {
        errors.push("generated document is stable without verification; unapproved generated knowledge must be draft".into());
    }
    if !meta.generated && meta.provenance.ingested.is_some() && meta.provenance.source.is_none() {
        warnings.push("ingested document is missing its `source:` provenance key".into());
        errors.push("ingested document requires `source:` provenance (okf-0.1)".into());
    }
    if meta.status.is_some() && meta.status != Some(DocStatus::Draft) {
        // stable/deprecated documents must have a title for citability.
        if meta.title.is_none() {
            warnings.push(
                "non-draft document has no `title:`; the first heading will be used for citations"
                    .into(),
            );
        }
    }
    if meta.generated && meta.author.is_none() {
        warnings.push("generated document has no `author:` provenance".into());
    }
    (errors, warnings)
}

/// Renders metadata as frontmatter text for writing documents back to disk.
#[must_use]
pub fn render_frontmatter(metadata: &Metadata) -> String {
    fn write(lines: &mut String, key: &str, value: Option<&String>) {
        let Some(value) = value else { return };
        lines.push_str(key);
        lines.push_str(": ");
        // Quote values containing YAML-hostile characters conservatively.
        let quote = value.contains(": ") || value.starts_with(['#', '[', '&', '*', '?']);
        if quote {
            lines.push_str(&format!(
                "\"{}\"\n",
                value.replace('\\', "\\\\").replace('"', "\\\"")
            ));
        } else {
            lines.push_str(value);
            lines.push('\n');
        }
    }
    let mut lines = String::from("---\n");
    write(&mut lines, "title", metadata.title.as_ref());
    write(&mut lines, "scope", metadata.scope.as_ref());
    write(&mut lines, "spec_version", metadata.spec_version.as_ref());
    write(&mut lines, "kind", metadata.kind.as_ref());
    if let Some(status) = metadata.status {
        let text = match status {
            DocStatus::Draft => "draft",
            DocStatus::Stable => "stable",
            DocStatus::Deprecated => "deprecated",
        };
        lines.push_str("status: ");
        lines.push_str(text);
        lines.push('\n');
    }
    if metadata.generated {
        lines.push_str("generated: true\n");
    }
    if metadata.verified {
        lines.push_str("verified: true\n");
    }
    write(&mut lines, "author", metadata.author.as_ref());
    if let Some(source_hash) = &metadata.source_hash {
        lines.push_str(&format!("source_hash: {source_hash}\n"));
    }
    if let Some(source) = &metadata.provenance.source {
        lines.push_str(&format!("source: {source}\n"));
    }
    if let Some(revision) = &metadata.provenance.revision {
        lines.push_str(&format!("revision: {revision}\n"));
    }
    if let Some(ingested) = &metadata.provenance.ingested {
        lines.push_str(&format!("ingested: {ingested}\n"));
    }
    if !metadata.tags.is_empty() {
        lines.push_str("tags: [");
        lines.push_str(&metadata.tags.join(", "));
        lines.push_str("]\n");
    }
    lines.push_str("---\n");
    lines
}

/// A serialized-collection helper for tools that list extra document data.
pub type ExtraFields = BTreeMap<String, String>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_markdown_stays_valid() {
        let (front, body) = split_frontmatter("# Title\n\nNo frontmatter here.\n---\nstill body\n");
        assert!(front.is_none());
        assert!(body.contains("still body"));
        let doc = Document {
            metadata: Metadata::default(),
            body: body.into(),
            has_frontmatter: false,
        };
        let (errors, _) = validate(&doc);
        assert!(errors.is_empty());
        assert_eq!(doc.metadata.effective_status(), DocStatus::Stable);
    }

    #[test]
    fn parses_and_roundtrips() {
        let raw = "---\ntitle: Payments\nstatus: stable\ngenerated: false\nverified: true\nsource: docs/pay.md\nrevision: abc123\ntags: [payments, billing]\nspec_version: okf-0.1\n---\n\nBody.";
        let doc = Document::from_text(raw).expect("parses");
        assert_eq!(doc.metadata.title.as_deref(), Some("Payments"));
        assert!(doc.metadata.verified);
        assert_eq!(doc.metadata.tags, ["payments", "billing"]);
        assert_eq!(doc.metadata.effective_status(), DocStatus::Stable);
        assert!(doc.body.trim().contains("Body."));
        let (errors, warnings) = validate(&doc);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(warnings.is_empty());
        let round = Document::from_text(&format!("{}\n\nBody.", render_frontmatter(&doc.metadata)))
            .expect("roundtrip");
        assert_eq!(round.metadata, doc.metadata);
    }

    #[test]
    fn generated_unverified_defaults_draft_and_must_not_be_stable() {
        let doc =
            Document::from_text("---\ngenerated: true\ntitle: Proposal\nstatus: stable\n---\n")
                .expect("parses");
        let (errors, _) = validate(&doc);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("without verification"));
    }

    #[test]
    fn ingested_requires_source() {
        let doc =
            Document::from_text("---\ningested: 2026-01-01T00:00:00Z\n---\n").expect("parses");
        let (errors, warnings) = validate(&doc);
        assert!(errors.iter().any(|e| e.contains("requires `source:`")));
        assert!(warnings.iter().any(|w| w.contains("missing its `source:`")));
    }

    #[test]
    fn rejects_unknown_keys() {
        let err = Document::from_text("---\nbogus: yes\n---\n");
        assert!(err.is_err());
    }

    #[test]
    fn unclosed_frontmatter_is_ordinary_markdown() {
        let (front, body) = split_frontmatter("---\ntitle: Lost");
        assert!(front.is_none());
        assert_eq!(body, "---\ntitle: Lost");
    }
}
