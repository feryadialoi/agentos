# ADR 0008 — Context budgeting: estimation + fail-fast overflow guard

## Context

Compaction strategies arrive in Phase 4. Phase 2 needs context management
that does not spawn half-finished framework code but still prevents the two
real failure modes: sending a request the provider rejects/truncates, and
silently growing a conversation past the effective context window through
many large tool results.

## Decision

- Cheap, deterministic estimation: `chars ≈ tokens/4` per text fragment plus
  per-message overhead, computed over the full message list plus system
  prompt before every model request (`estimate_conversation` in the
  runtime).
- `ExecutionConfig::max_context_tokens` (optional) defines the budget; when
  the estimate exceeds it, the run fails fast with
  `AgentError::ContextOverflow { estimate, limit }` — no silent truncation,
  no provider-side surprise.
- Tool outputs are already size-capped at the tool layer (64 KiB default for
  shell/git), bounding single-event growth.

## Consequences

- Estimates are deliberately conservative approximations, not billing data
  (usage reporting stays separate).
- Between now and Phase 4 the agent can hit `ContextOverflow` on long
  sessions; the remediation is a new session (or a smaller tool cap), which
  is an honest, visible failure — the compaction strategies
  (SlidingWindow / Summarization / Hybrid) replace the fail-fast behavior
  incrementally.

## Revisit criteria

Phase 4: when `NoCompaction/SlidingWindow/Summarization/Hybrid` strategies
land, the guard becomes the trigger condition for compaction instead of a
terminal error; estimation accuracy then matters more and provider prompt
token reports should feed it.
