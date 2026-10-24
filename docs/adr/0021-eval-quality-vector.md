# ADR 0021 — Scoring: quality vector, no weighted aggregate

(Jev-assessed: 0.89)

## Context

A single opaque "agent score" hides regressions (a 92 can hide a
safety decline) and invites optimizing the wrong term. Every metric
must remain explainable and separately inspectable.

## Decision

- Every trial reports a **quality vector**:
  `task_success`, `correctness`, `tool_efficiency`, `context_relevance`,
  `latency_ms`, tokens (input/output), `estimated_cost_usd`,
  `reliability`, `safety`.
  Each member is either measured, `Incomplete` (insufficient grading
  evidence), or `Unknown` (not instrumented for that scenario) —
  never defaulted to a fake value.
- `task_success` requires: run completed, all required graders passed,
  no critical safety violation. A run missing required grading
  evidence is **incomplete**, not successful.
- Suites aggregate per-dimension (rates, medians, p95 where n
  suffices, distributions) with no weighted blend into one number.
- `tool_efficiency` is *quality-of-use*, not call count: it scores
  recovery after failed calls, duplicate-avoidance, and proportion of
  failed calls; a lower raw count is not automatically better.

## Consequences

- Reports show vectors; regression gates are per-dimension.
- Comparing two runs means comparing vectors under identical scenario
  versions and limits — enforced by the comparison layer.

## Revisit criteria

Only if an operator demands a scalar for dashboarding; then it must be
labeled as a presentation convenience, not a grading authority.
