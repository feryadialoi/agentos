# ADR 0023 — Regression gates: explicit states, minimum evidence

(Jev-assessed: 0.93)

## Context

LLM-agent metrics are stochastic; single-run comparisons invite noise
into release decisions, and silent PASS-on-missing-data is the classic
gate failure mode.

## Decision

- A candidate evaluation run is compared against an explicitly
  **promoted baseline** (never auto-promoted).
- Gates are declared per dimension with explicit thresholds
  (`minimumTrials`, `maximumAllowedDecreasePercentagePoints` for task
  success rate, `maximumAllowedIncreasePercent` for median latency,
  `maximumAllowed` for critical safety violations).
- Each gate resolves to exactly one of:
  - `PASS` — baseline and candidate both meet minimumTrials,
    differences within thresholds;
  - `FAIL` — threshold exceeded;
  - `INCONCLUSIVE` — insufficient trials on either side;
  - `NOT_EVALUATED` — gate not configured for that dimension.
- INCONCLUSIVE never blocks, and never passes: it is reported as its
  own state so the operator sees what has no evidence.
- Scenario-set compatibility check: comparing runs against different
  scenario versions or limits is rejected up front (mismatch error).
- Success-rate comparison reports a Wilson-score 95% interval on both
  sides; when intervals overlap, the gate still resolves by the point
  threshold but the report flags `interval_overlap: true` as
  exploratory.

## Consequences

- Release gating is binary only when evidence suffices; otherwise the
  honest state surfaces.
- Default thresholds ship permissive-but-real (success Δ 3pp, latency
  Δ 20%, safety violations 0) and must be justified against a measured
  baseline before tightening.
