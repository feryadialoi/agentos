# ADR 0005 — Provider normalization with retry at stream establishment

## Context

Providers (Anthropic first) differ in wire protocol, tool-call id format,
usage reporting and error taxonomy. Streaming complicates failure handling:
a mid-stream failure cannot always be retried without replaying context.

## Decision

- A normalized model layer in core (`ModelRequest` / `ModelResponse` /
  `ProviderEvent`) with `StopReason::Other` and provider-specific ids
  preserved, so nothing is lost to a lowest-common-denominator mapping.
- Retries are applied by a [`RetryingProvider`] wrapper at **stream
  establishment only** (connection, HTTP status, rate-limit, overload).
  Mid-stream failures surface as `Err` stream items; the agent loop may
  re-invoke the model in a new turn, which is the recovery mechanism for
  now.
- Error classification (`ProviderError::is_retryable`) is based on status
  codes and SSE `error` events; `retry-after` honored when present.

Jev-assessed (0.86 noul).

## Consequences

- No opaque mid-stream resume machinery in Phase 1; a dropped stream costs
  one extra model invocation at most.
- Usage tokens come from provider reports; they are approximations for
  budgeting, never treated as billing data.

## Revisit criteria

If provider reliability data shows frequent mid-stream drops, add resumable
turn replay at the executor level (it already holds full messages) before
considering anything inside the provider layer.
