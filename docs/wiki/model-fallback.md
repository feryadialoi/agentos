---
title: Model fallback
last_synthesized: 2026-12-26
sources: [ADR 0046, ADR 0005, ADR 0044, ADR 0052]
---

# Model fallback

## Purpose

When the primary model's provider has no credit or an outage, another model
answers instead of every turn failing. Off unless `fallback_models` is set.

## How it works

- **Chain.** `fallback_models` is an ordered list of `<provider>/<model-id>`. Each
  entry is a full provider, normally wrapped in `RetryingProvider`, so a model is
  left only after its own retry budget is spent. An entry that does not resolve
  stops the start.
- **Which errors switch.** `ProviderError::is_fallback_eligible`: rate limit,
  overloaded, network (transport, timeout, 5xx), `Auth` (401, 403, and 402 for
  quota and credit) and `PlanLimit` (the usage limit of a plan, not retried).
  `InvalidRequest` and `Protocol` do not, because another model would fail the same
  way.
- **Whom a model serves.** A provider can refuse a requester (`Provider::serves`): the
  [Claude subscription](claude-subscription.md) answers only the owner. The chain
  leaves such a model out for that request. It did not fail, so there is no cool-down
  and no alert; the `model.fallback` event has the class `not_served`.
- **Streaming boundary.** A switch happens only before any event of the failed
  attempt reached the caller: failed establishment, or a stream whose first item is
  an error. After one event was forwarded the stream passes through and errors
  belong to the executor's same-turn retry. One pre-content failure per model is
  left to that retry (`PRE_CONTENT_STRIKES = 1`); the next moves on.
- **Cool-down.** A failed model is skipped for `fallback_cooldown_seconds` (300),
  then probed by one request at a time. State is in memory.
- **Shared.** One `ModelFallback` per process: the main agent, subagents
  (`agents.list`) and team workflow role agents share one health state per primary,
  so a cool-down learned by one applies to all. Evaluations and provider probes do
  not use it.
- **Visible.** A fallback-answered run emits `model.fallback` and its execution row
  names the answering model. The owner is alerted on switch and on recovery; the
  digest counts such runs.
- Tool-call ids from other providers are mapped to the form Anthropic accepts.

## Configuration

`fallback_models` (default `[]`), `fallback_cooldown_seconds` (default 300; `0` tries
the primary first every time). See `docs/guides/configuration.md` ("Fallback
models") and `docs/guides/providers.md` ("Fallback models").

## Failure modes

- **Mid-stream failure** after output was forwarded does not fall back; the same-turn
  retry handles it.
- **Every model failing** surfaces the last error as a provider failure; after 3 in
  10 minutes the owner is alerted ([Owner alerts](owner-alerts-and-digest.md)).
- **Answers differ** after a switch, since another model answers.
- **Not verified against real provider endpoints** (PR #29).
- **Restart:** cool-down state is in memory, so a restart forgets which models failed.

## Source pointers

- `crates/agentos-provider/src/fallback.rs`: `FallbackProvider`, `FallbackStatus`,
  `DEFAULT_FALLBACK_COOLDOWN`.
- `crates/agentos-core/src/provider.rs`: `is_fallback_eligible`, `class`.
- `crates/agentos-provider/src/retry.rs`: `RetryingProvider`.
- `crates/agentos/src/builder.rs`: `ModelFallback`, `AgentBuilder::model_fallback`.
- `crates/agentos-cli/src/main.rs`: `model_fallback_of`.

## Related

[Owner alerts and digest](owner-alerts-and-digest.md),
[Token budgets](token-budgets.md), ADR 0046.
