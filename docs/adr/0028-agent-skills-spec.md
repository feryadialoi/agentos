# ADR 0028: Agent Skills spec compatibility

Date: 2026-10-25
Status: Accepted

## Context

AgentOS v0.8 aligns the existing skills crate with the official Agent Skills
specification (SKILL.md + frontmatter, progressive disclosure, bundled
references/scripts/assets). The current implementation parses only `name` and
`description`, scans flat directories without validation, and has no CLI.

## Decision

- Extend parsing to the spec frontmatter: `name`, `description` (required,
  validated), optional `license` and optional `allowed-tools` (recorded,
  advisory only). Unknown fields cause validation errors, warnings-free parse
  failures are surfaced as skill errors, not silently skipped.
- Discovery walks nested directories (walkdir) with deterministic precedence:
  earlier roots win; within a root the same deterministic walk order. Names must
  match `[a-z0-9][a-z0-9-]{0,63}` as per spec limits.
- Progressive disclosure is preserved: discovery returns metadata only; the
  `load_skill` tool loads the body on demand. `Skill` exposes the root dir so
  bundled `scripts/`, `references/`, `assets/` can be read through existing
  tools (read_file, glob) or executed via the existing `shell` tool.
- Skill content remains untrusted instructions (ADR 0011): it gains **no**
  permissions. Scripts invoked through `shell` pass the existing sandbox and
  permission evaluation like any agent-driven shell call.
- CLI: `agentos skill list|inspect|validate|add|remove`, living under the
  existing clap command tree with existing config resolution.

## Consequences

- Invalid skills surface as clear validation errors instead of silent fallbacks.
- Existing configurations keep working; new capabilities are additive.
