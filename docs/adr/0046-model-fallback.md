# ADR 0046: Ordered model fallback with a cool-down

Date: 2026-11-15
Status: Accepted

Builds on ADR 0005 (provider normalization). Implemented in PR #29
(`e196a81`, `02353fb`, `0c501b0`) and PR #31 (`e5412a0`).

## Context

When the model provider had no credit or an outage, every turn failed (HTTP
402 was the case the owner hit). A single configured model had no second
choice.

## Decision

**Config.** `fallback_models` (ordered `<provider>/<model-id>` entries, empty by
default) and `fallback_cooldown_seconds` (default 300). An entry that does not
resolve through the provider registry fails the build. A single-model setup is
unchanged.

**FallbackProvider** (`crates/agentos-provider/src/fallback.rs`) serves a
request from the first model of the chain that can answer. Each entry is a
complete provider, normally wrapped in `RetryingProvider`, so a model is left
only after its own retry budget is spent.

**Which errors fall back.** `ProviderError::is_fallback_eligible`: retryable
errors (network, timeout, 5xx, rate limit, overload) and `Auth`. `Auth` now
includes HTTP 402 as well as 401 and 403 (quota and credit). `InvalidRequest`
and `Protocol` do not fall back, because another model would fail the same
way.

**Streaming boundary.** A switch happens only before any event of the failed
attempt was handed to the caller: a failed establishment, or a stream whose
first item is an error. Once one event was forwarded, the stream passes
through and its errors belong to the executor's same-turn retry. A model that
fails before its first event once is tolerated (`PRE_CONTENT_STRIKES = 1`);
the next such failure moves on.

**Cool-down.** A model that failed is skipped for the cool-down, then probed by
one request at a time. Health lives in memory behind a mutex that is never
held across an await.

**Shared chains.** `ModelFallback` holds the chain and one `FallbackProvider`
per primary model for the process. The main agent, subagents (`agents.list`,
which now also resolves configured providers and defaults to the main model)
and team workflow role agents all take it, so a cool-down learned by one is
honoured by the others. Evaluations and provider probes do not use it.

**Visibility.** A run answered by a fallback emits a `model.fallback` event
and its execution row names the answering model. The owner watchdog posts once
when a fallback starts answering and once when the primary answers again (ADR
0044). The digest counts runs a fallback answered.

## Alternatives rejected

- **Fall back mid-stream.** Rejected: the caller already received text and
  tool-call events, so a second model would duplicate or contradict them.
- **Fall back on every error.** Rejected: a bad request fails on every model.
- **One chain per agent.** Rejected: each agent would rediscover the same
  outage and spend its own retries.

## Consequences

- Fallback adds a second model's behaviour to a turn, so answers can differ
  after a switch. The owner is told.
- Tool-call ids from other providers are mapped to the form the Anthropic
  request accepts (`e196a81`).
- Not verified: fallback against real provider endpoints (PR #29).
