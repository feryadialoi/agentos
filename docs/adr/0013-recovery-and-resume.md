# ADR 0013 — Recovery semantics for interrupted runs

## Context

ADR 0007 made resume-loading a hard failure (surface backend errors) and
kept persistence best-effort. That combination can strand a durable
session in an unresumable state: a crash (or cancel) between persisting
an assistant `tool_use` block and its tool result leaves a dangling pair
at the conversation tail, which providers reject on the next call.

## Decision

- Loading a session for resume first repairs the *tail*, not the middle:
  `resume_safe_tail` pops trailing messages until tool-use/result
  pairing is intact again, dropping as little as possible.
- Mid-history invalidity is never rewritten; it would indicate a broken
  store and remains a hard failure.
- The repair leaves durable storage untouched (persistence stays
  best-effort); every resume re-derives and re-trims in memory.
- No dedicated event; the repair is logged via `tracing` with the drop
  count.

## Consequences

- Cancelled or crashed runs are always resumable; `run_resuming` now
  self-heals interrupted tails (validated by the crash-recovery
  executor test with a capture-provider).
- No write-back means the store keeps the raw crash state; audit
  sideways checks remain possible.
