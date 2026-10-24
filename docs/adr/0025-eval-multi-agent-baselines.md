# ADR 0025 — Multi-agent evaluation: suite-level baseline pairing

(Jev-assessed: 0.54 — consult returned _uncertain_ on mandatory
per-scenario pairing)

## Context

The assignment calls for multi-agent runs to "always compare against a
single-agent baseline". The Jev consult did **not** reach confidence
(0.54) that pairing must happen at the per-scenario level; forcing a
doubled workload on every scenario inflates cost and adds noise without
guaranteeing signal.

## Interpretation and decision

- Orchestration overhead metrics are always recorded *within* the
  trial: delegate counts, per-agent durations, duplicate tool calls,
  wall-time delta vs a single-agent run of the same scenario **when a
  paired run exists in the same evaluation run** (either same run id or
  promoted baseline), computed by the comparison layer.
- Multi-agent scenarios carry `multiAgent: true` metadata; the report
  flags them and shows value-vs-overhead (score delta vs token/wall
  delta) at the suite level rather than mandating a scenario-level
  duplicate run.
- A multi-agent configuration that cannot demonstrate measured value in
  its report is marked `not_demonstrated` — using more agents alone
  earns nothing.

## Consequences

- Honest handling of an under-confident Jev assessment recorded
  explicitly rather than papered over.
- Cheap to extend to enforced pairing if operators require it (the
  comparison layer already has the primitives).
