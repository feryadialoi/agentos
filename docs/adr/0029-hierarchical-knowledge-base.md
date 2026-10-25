# ADR 0029: Hierarchical Knowledge Base

Date: 2026-10-25
Status: Accepted

## Context

Agents retrieve nothing beyond per-session memory (`agentos-session`,
ADR 0007) and progressive skill instructions (ADR 0028). Project truth —
architecture notes, decisions, domain rules — had no durable home for the
model to consult with citations and scope authority. The v0.9 objective is
a *trustworthy knowledge system*, not a document search feature: retrieval
must respect scope isolation (a project's documents never surface inside
another project), rank repository-specific material higher without
overriding mandatory higher-level policy, carry provenance, and never
publish generated content without explicit approval.

Constraints: no second memory system, no new execution engine, no vector
database without demonstrated evidence, no proprietary document format.

## Decision

New crate `crates/agentos-knowledge`; integration through
`agentos::knowledge_registration` (single construction site, mirroring
`mcp_registration`).

**Scopes.** Four scopes bind structurally from the execution context
(`scope::resolve`): Global (`~/.agentos/knowledge/global`), Workspace
(`<workspace>/.agentos/knowledge`), Project (`<project-root>/.agentos/
knowledge`), Repository (`<repo>/.agentos/knowledge`). Project membership
is **config-driven** in `agentos.jsonc` `[knowledge.project]` (name,
root, repositories) — Jev-consulted (0.67) over ancestor-manifest
directory walks; declared members fail deterministically instead of being
inferred, and a traversal-style config can never widen access beyond the
declared project root. When the workspace and repository roots coincide
(the common single-repo case), the two scopes collapse into one binding:
the `.agentos/knowledge` tree serves both purposes. Cross-project
isolation is a property of resolution, not a search filter.

**Storage.** Documents are ordinary Markdown; optional frontmatter
(`key: value`, hand-rolled parser consistent with `agentos-skills`)
carries OKF-compatible metadata under `spec_version: okf-0.1` (title,
status draft|stable|deprecated, generated, verified, source, revision,
ingested, source_hash, tags, author, kind). Documents without frontmatter
remain valid; structural references (`*.json`, OpenAPI) ingest
byte-identically with a sibling `.agentos-meta.json` sidecar recording
provenance, so no reformatting and no container format are invented.

**Indexing.** One JSON index per scope under
`~/.agentos/data/knowledge-index/` (Jev 0.52 for per-scope placement; the
spec's suggested centralized layout won). Index files store documents and
heading-delimited sections (text bounded at 16 KiB per section); term
frequencies are rebuilt in memory at load. Incremental updates keep
documents whose fingerprint (size + mtime + FNV-1a 64 content hash)
is unchanged; deletions disappear from the next pass; a `reindex --full`
deletes stored files and replays everything deterministically.

**Retrieval.** Tokenized full-text search: per-section TF·IDF with
heading (×2) and title/tag (×4) boosts, times query coverage, scope
specificity (repo 1.0 → global 0.45), document status (deprecated 0.5),
and a small freshness factor; deterministic ordering with id tie-breaks.
Retrieval is bounded (query → top hits → top-2 section snippets); the
entire KB is never injected into a request. Hits include citations
(document id, path, section anchor, heading path). Documents failing okf
validation are excluded from retrieval but stay visible in the catalog
with their errors (trust before convenience).

**Wiki operations.** Ingest (copy/import with provenance and dedupe by
stored content), Generate (proposals as `generated: true, verified: false,
status: draft` files under `proposals/`, built by the existing agent
runtime through `agentos knowledge generate --run` — no new engine), and
Maintain (staleness detection: deprecated status, missing/unreadable
source, source content drift versus the recorded `source_hash`). The
approval gate (`maintain::approve`) flips an unapproved generated draft to
`verified` + `status: stable` and refuses authoritative (`generated:
false`) documents; nothing is published automatically.

**Agent runtime.** Three read-only tools (`knowledge_list`,
`knowledge_search`, `knowledge_read`) registered by
`knowledge_registration::register`, plus a system-prompt note that lists
availability and carries the untrusted-data instruction; document bodies
only enter the conversation through `knowledge_read`, framed as untrusted
data (`BEGIN_DOCUMENT`/`END_DOCUMENT` with an explicit embedded-instruction
warning), matching the ADR 0011 untrusted-extension boundary. Skills,
Memory, and Knowledge stay logically separate.

**MCP.** `agentos-knowledge-mcp` (stdio bin) exposes documents as MCP
Resources (`resources/list`, `resources/read`) in the line-delimited
JSON-RPC dialect shared with the v0.8 client; the KnowledgeContext is
resolved once at server startup and no client parameter can widen it —
MCP connections gain nothing beyond native authorization (ADR 0030).

## Consequences

- Existing configurations keep working: the KB registers only when
  `[knowledge]` exists and is not disabled, or when bound scope roots
  contain documents; otherwise the tool set is unchanged (additive).
- Retrieval quality scales with document hygiene; no embeddings/opt-out
  vector infra until a measured retrieval-quality gap shows up.
- Staleness is honest but only provenance-driven; content-level staleness
  (facts inside docs) remains a human-review question.
- The index depends on `$HOME`; it is derived data everywhere and
  rebuildable deterministically, so a missing index is never truth loss.
- Markdown-with-frontmatter is the authoring truth; generated knowledge
  enters the same format so review diffs stay reviewable.
