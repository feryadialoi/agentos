# ADR 0006 — Workspace containment: lexical + canonical double-check

## Context

File tools must survive hostile paths produced by models (and one day,
malicious skill or MCP content): `../` traversal, absolute paths, and
symlinks pointing outside the workspace.

## Decision

`resolve_in_workspace(root, requested)` enforces, in order:

1. **Lexical normalization first** — split on `/`, process `.` / `..`
   components without touching the filesystem; any `..` climbing above the
   root rejects deterministically, *even if the target does not exist*.
   Absolute paths are treated as root-relative because `Path::join` with an
   absolute argument silently replaces the workspace prefix.
2. **Canonicalization second** — resolves symlinks; a link inside the
   workspace pointing outside fails the `starts_with(root)` check.

Parent directories are resolved for future write tools; the check ordering
covers both existing and planned file-mutating tools.

## Consequences

- Escape attempts fail with identical behavior whether or not the target
  exists — important because a model probing boundaries gets no
  filesystem-existence oracle.
- The shell tool binds cwd through the same resolver, so `cd ../..` style
  cwd arguments are rejected as well.

## Revisit criteria

When the write/edit tools land (Phase 2), add temp-file + atomic rename
semantics and conflict detection (mtime comparing) to the same helper
module so containment and write-safety evolve together.
