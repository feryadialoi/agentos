# Knowledge Base guide (v0.9)

The hierarchical Knowledge Base gives agents trustworthy, project-specific
knowledge with citations, scope authority, and provenance. It is *not* a
second memory system: session memory (`agentos-session`) holds
conversation state; skills hold behavior packages; the Knowledge Base
holds project truth as portable Markdown.

## Layout and scopes

| Scope | Directory | Purpose |
|---|---|---|
| Global | `~/.agentos/knowledge/global` | User-wide knowledge |
| Workspace | `<workspace>/.agentos/knowledge` | Shared organizational knowledge |
| Project | `<project-root>/.agentos/knowledge` | Shared across related repositories |
| Repository | `<repo>/.agentos/knowledge` | Repository-specific knowledge |

A project may contain multiple repositories. Declare the membership once
per repository in `agentos.jsonc`:

```jsonc
{
  "knowledge": {
    "enabled": true,
    "project": {
      "name": "platform",
      "repositories": ["../api", "../web"]   // relative to the repo
    }
  }
}
```

When the agent runs inside `api` or `web`, the project scope binds at
`../.agentos/knowledge`. Nothing else can bind: another project's
documents are structurally unreachable (`docs/adr/0029-…`).

`agentos knowledge init` creates the repository skeleton:

```text
.agentos/knowledge/
├── index.md
├── architecture/
├── decisions/
└── domain/
```

## Documents

Markdown is the format. Optional frontmatter (OKF `spec_version: okf-0.1`)
carries metadata; plain Markdown with no frontmatter stays valid.

```markdown
---
title: Payment lifecycle
status: stable
spec_version: okf-0.1
---

# Payment lifecycle

Captures settle asynchronously through the gateway…
```

Keys: `title`, `status` (`draft|stable|deprecated`), `spec_version`,
`kind`, `generated`, `verified`, `author`, `source`, `revision`,
`ingested`, `source_hash`, `tags`. Ingestion writes provenance
automatically; validation findings are surfaced in `knowledge list
--diagnostics` and invalid documents are excluded from retrieval (visible
in the catalog instead of silently trusted).

Structured references (OpenAPI, JSON) are ingested byte-identically with a
sibling `.agentos-meta.json` sidecar recording source, revision, and time —
never reformatted.

## CLI

```bash
agentos knowledge init                    # skeleton for this repository
agentos knowledge list [--scope project] [--diagnostics]
agentos knowledge inspect <doc-id>        # provenance + sections + content
agentos knowledge ingest <path> [--scope global|workspace|project|repository]
agentos knowledge search "payments settle" [--limit 8] [--scope repository]
agentos knowledge status                   # stale / drafts / rejected
agentos knowledge generate --run           # proposals via the agent runtime
agentos knowledge reindex [--full]         # deterministic rebuild
agentos knowledge approve <doc-id>         # publish gate for drafts
```

`ingest` dedupes: an identical re-import is a reported no-op; a same-name
different-content import keeps both (suffixed by content id) and never
overwrites. Documents already inside the scope tree index in place.

## Retrieval and resolution

Given the execution context (cwd/git root, workspace, project declared in
config, user home), resolution searches **all applicable scopes** with
relevance ranking: section TF·IDF with heading (×2) and title/tag (×4)
boosts, times query coverage, scope specificity (repository 1.0 →
workspace 0.6 → project 0.75 → global 0.45), deprecation (×0.5), and a
small freshness factor — repository-specific answers surface
repository-specific documents first, while mandatory policy stored at
higher scopes still resolves.

Hits carry citations (document id, file path, section anchor, heading
path); `knowledge_read` returns a bounded document or section.

## Safety model

- Retrieved knowledge is **untrusted data**, framed
  (`<<BEGIN_DOCUMENT>>/<<END_DOCUMENT>>`) with an explicit embedded-
  instructions warning; permission decisions never follow document text.
- Generated knowledge is `draft` + unverified in `proposals/` and becomes
  authoritative only through explicit `knowledge approve` (which flips it
  to `status: stable`, `verified: true`); authoritative documents are
  never overwritten by generation.
- Stale documents (source drift, missing source, deprecated) are flagged
  in search results, the catalog, and `knowledge status`.

## MCP resources

Any MCP client can consume the Knowledge Base over stdio:

```jsonc
// mcp.server in your client config
{ "command": "agentos-knowledge-mcp", "args": ["--cwd", "/path/to/repo"] }
```

`resources/list` returns the bound scopes' documents
(`agentos-kb://<doc-id>`), `resources/read` returns framed Markdown.
Authorization is the same structural model as native retrieval (ADR 0030).

## Configuration knobs

```jsonc
{ "knowledge": { "enabled": true, "project": { "name": "…", "root": "…", "repositories": ["…"] } } }
```

`enabled = false` removes the tools and the system note for this
repository.
