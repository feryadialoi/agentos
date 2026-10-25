# ADR 0026: Efficiency levers for agent execution (v0.7)

Status: accepted · Instrument: Jev (jev-1.14.0 via jev_rank / jev_ask over
re-analyzed persisted trials) · Supersedes nothing · Relates to ADR 0008
(context budgeting), 0010 (compaction), 0016 (provider neutrality).

## Context

The v0.6.2b campaign left a standing cost finding: coding-task cost is
dominated by verification loops; the median deepseek refactor trial
consumed 117.9k input tokens (~8× a navigation trial). Optimization
mandate: measure first, no speculative features, no correctness/safety
regressions, provider-neutral, JSONC conventions.

## Evidence → candidate mapping

Re-analysis of all 76 persisted trials showed 95%+ of input tokens on a
typical coding turn are resent system prompt + history, not new result
data (tool outputs are already capped). Candidates proposed with the
evidence attached:

| Candidate | Evidence for | Jev verdict |
|---|---|---|
| C1 trace+metric evidence growth | prerequisite for attributing waste at all | jev_rank #1 (0.96 batch relevance) → implement |
| C5 registry/validator re-clone removal | per-turn CPU waste, semantics-neutral | jev_rank #2 → implement |
| C3 opt-in compaction threshold | already wired (100k default) — recheck only | verified, docs only |
| C4 prompt caching fields | cost lever, not token lever; live samples billed $0 | jev_ask 0.49 → defer |
| C2 read elision default-on | traces show a ~0 no-op re-read rate on this workload | jev_ask 0.56 → implement, default off |
| C6 prompt-wording nudge | unmeasurable off-line, rejected as speculation | not taken |
| C7 no-change + doc attribution | the honest baseline contribution | partially taken (docs) |

## Decision

1. Ship C1 (metrics token counters + trace arg echoes), C3 (guarded),
   C5 (memoized definitions + compiled validators), C2 behind
   `[context] read_file_elide_unchanged` (default `false`), env override
   shared by CLI and eval for A/B campaigns.
2. Do not change compaction defaults or prompt wording absent paired
   evidence; both are recorded as measurement-first follow-ups.
3. Verification policy stays: never skip a verification whose inputs
   changed; elide only exact byte-identical re-reads.

## Consequences

- Operators get token totals in `/v1/metrics` and per-call argument
  evidence in traces; efficiency claims become falsifiable.
- Zero behavior change by default (verified offline; all gates green).
- Remaining risk: the env override couples CLI and eval behavior —
  intentional (single A/B switch), documented in the architecture note.
- Deferred: prompt caching; elision default-on; lowered soft thresholds.

## Honest uncertainties

- The A/B sample (10 glm refactor trials) cannot attribute savings to
  any tool-level change; only the offline parity claim is asserted.
- Long-lived tools now hold small state (≤256 ledgered files); bounded
  and fail-open, but a behavior to watch in long-running servers.
