# ADR 0010 — Context compaction: pluggable strategies with pairing invariants

## Context

The Phase 2 budget guard fails runs fast on overflow (ADR 0008). With
skills and MCP payloads growing conversations further, a compactable path
is required between "fail" and "unbounded growth".

## Decision (Jev-assessed, 0.82)

- A `ContextCompactor` trait in `agentos-runtime`; the executor compacts
  when the soft threshold (`compaction_threshold`) is exceeded before the
  hard guard runs, emits `ContextCompacted`, and *re-measures* for the hard
  limit afterwards.
- **Pairing invariant**: tool-use/tool-result pairs may never straddle a
  compaction boundary; `droppable_prefix` computes the largest safe cut,
  `pairing_is_intact` validates output (executor enforces; compactors that
  break pairing bubble up as internal errors).
- Strategies: `NoCompaction` (default), `SlidingWindow` (drop the oldest
  pairable exchanges, keep the first user request + a breadcrumb),
  `SummarizingCompactor` (model-call summary over the dropped prefix,
  falls back to the breadcrumb on provider failure).
- Selection by name in config (`[context].compaction = none|sliding|summarize`)
  and in the builder.

## Consequences

- Long sessions now degrade gracefully: the active request survives, the
  dropped tail is reduced to a summary/breadcrumb, and overflow still
  fails loudly if compaction cannot get under the budget.
- `ContextCompacted` events let UIs show when compaction happened.

## Revisit criteria

Provider prompt-token reports (where available) should replace chars/4 in
estimations; hybrid strategies (window + summarize) follow if real workloads
show summarization dominating latency.
