# ADR 0002 — async-trait for object-safe async contracts

## Context

`Tool`, `Provider`, `PermissionPolicy` and `ApprovalHandler` must be usable
as `Arc<dyn T>` because registries and executors accept user-supplied
implementations at runtime (SDK extensibility requirement). Rust supports
async fn in traits (RPITIT) since 1.75, but such methods are not
dyn-compatible.

Alternatives:

1. `async-trait` crate (Box<Future> desugaring).
2. Native `async fn` in trait plus hand-written `Box::pin` shims for dyn.
3. Enum of built-in tools (no dyn) — breaks custom-tool extensibility.

## Decision

Jev-assessed (0.62 noul): use `async-trait` for all four traits.

## Trade-offs

- One allocation per call at async boundaries; negligible next to model
  round-trips and file I/O.
- Alternatively (2) removes a dependency but adds boilerplate with identical
  runtime behavior.

## Revisit criteria

When/if Rust stabilizes dyn-compatible async dispatch (or if profiling shows
tool-call allocation hotspots in tight loops), migrate mechanically.
