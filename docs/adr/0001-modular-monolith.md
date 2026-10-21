# ADR 0001 — Modular monolith with a contracts-only core crate

## Context

AgentOS targets a Cargo workspace that will eventually hold 15+ crates.
Starting all of them empty would produce nonfunctional scaffolding; a single
crate would blur dependency boundaries early.

## Decision

Create only crates whose boundaries are already justified:

- `agentos-core` — contracts only (traits, normalized types, events, state
  machine). No I/O.
- `agentos-provider` — everything that talks to model providers.
- `agentos-tools` — tool implementations and registry.
- `agentos-runtime` — the execution loop.
- `agentos` — SDK facade.
- `agentos-cli` — the binary.

Deferred per roadmap: session/storage, orchestrator, MCP, skills,
telemetry, server crates.

## Consequences

- Tests run end-to-end against the mock provider, no network or keys.
- Dependency direction is enforced by can-not-compile instead of convention.
- Some types live in core "temporarily" (e.g. permission traits); moving
  them later is a mechanical `pub use` change.

## Revisit criteria

When the session-storage layer lands (Phase 2), evaluate splitting
permission traits into `agentos-permission` so third parties can implement
policies without depending on core's message types.
