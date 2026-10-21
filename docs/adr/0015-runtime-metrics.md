# ADR 0015 — Runtime metrics: lock-free counters, Prometheus text

(Jev-assessed, 0.86)

## Context

Observability needs numbers before it needs exporters. OTLP adds heavy
dependencies and runtime collectors — wrong scale for the phases this
SDK is in, and in an SDK the *embedder's* telemetry stack should win.
So Phase 6 lands capable primitives without an exporter.

## Decision

- `agentos-core::metrics`: one process-wide registry (`AtomicU64`
  counters; `metrics::global()`), instrumented from the executor:
  runs started/completed/failed/cancelled, tool calls + errors,
  permission denials, approval requests, context compactions.
- `render_prometheus()` emits standard text exposition; the server
  serves it at `/v1/metrics` without authentication (health-like).
- The registry is dependency-free and cheap; no pull of an OTLP stack
  yet.

## Consequences

- Every deployment gets counters for free; `doctor` can print them;
  embedders can scrape or adapt them into their own registries.
- Counters are monotone with no cardinality; latency histograms are not
  included (revisit when real workloads need them — `tracing` spans
  remain the source for timing).

## Revisit criteria

Facet labels (tool name, model), latency histograms, or real OTLP/
opentelemetry-rust integration when an operator asks for them.
