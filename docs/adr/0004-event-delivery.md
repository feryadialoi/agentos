# ADR 0004 — Event delivery: bounded channel, backpressure, best-effort

## Context

Runtime activities must be observable (typed events) without coupling
consumers to internals. Behaviors to pin down: unbounded queues risk OOM;
slow subscribers must not corrupt runs; telemetry events are not durable
state.

## Decision

- Events flow over a fixed-capacity (256) `tokio::sync::mpsc` channel.
- `send().await` provides natural backpressure: a slow consumer slows the
  run (correct for interactive UIs that must not drop tool events).
- A **dropped** consumer never fails the run; send errors are ignored
  because observation is best-effort.
- `EventStream` owns the run: dropping it cancels via a
  `CancellationToken`. `EventStream::result()` closes the channel first so
  an unconsumed backlog cannot deadlock a `result()` call.

## Consequences

- Slow-UI runs proceed at UI speed; that is acceptable for Phase 1 and
  avoids a lossy ring buffer whose dropped events would mislead UIs about
  tool results.
- For unattended bulk workloads with no consumer (`run()`), there is no
  channel at all: zero event overhead.

## Revisit criteria

When the HTTP server lands (Phase 3), slow SSE clients may need a bounded
lossy transform (e.g. coalescing chunks) instead of full backpressure; the
executor's `EventSink` abstraction localizes that change.
