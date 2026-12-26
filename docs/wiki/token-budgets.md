---
title: Token budgets
last_synthesized: 2026-12-26
sources: [ADR 0047, ADR 0044, ADR 0051, ADR 0052]
---

# Token budgets

## Purpose

Several bots share one model account. Budgets cap what a bot, a user, the whole
process or a single turn may spend, and record who spent it, so a bot loop or a
heavy user cannot drain the account. Off by default. Counted in tokens, never
currency, because prices are not in the codebase.

## How it works

- **Ledger.** A durable row per UTC day, bot (application id) and subject (Discord
  user id; a peer bot's turns share one row per bot), written in the transaction that
  stamps the execution terminal. Failed and cancelled turns count; each turn counts
  once. Written whether or not a limit is set. Rows older than 90 days are pruned.
- **Cached input counts in full.** For Claude models the input includes what was read
  from and written to the prompt cache, so a turn with several tool calls counts the
  conversation once per model request. Turns on the
  [Claude subscription](claude-subscription.md) are counted the same way, although
  they cost no money.
- **Limits.** `daily_tokens_per_bot`, `daily_tokens_per_user` (per user per bot),
  `daily_tokens_global`, `max_tokens_per_turn`. `owner_exempt` (true) lets `operator`
  skip the per-user limit only. `0` means not set. Daily limits reset 00:00 UTC.
- **Admission.** A turn runs only while every applicable limit is above recorded tokens
  plus tokens reserved by running turns.
- **Reservations.** An admitted turn reserves an estimate in each applicable bucket: the
  per-turn cap if set, else the bot's 7-day average turn cost, never below 2000. Released
  at terminal state (after the real cost is in the ledger) or if the turn never starts.
  Concurrent turns can pass a daily limit by at most one reservation.
- **Per-turn cap.** Carried on `RunToolPolicy::token_budget` and checked by the
  executor before every model request. At or over the cap no further request is sent
  and the run ends `cancelled` with reason `token_cap` (`AgentError::TokenBudget`). It
  applies to every execution, including HTTP ones.
- **Refusal.** A refused person is told once a day per bot; later messages that day get
  a reaction. A refused peer bot gets nothing, so a bot loop stops at the per-user
  limit. `/stop` is never refused.
- **Reporting.** 80% and 100% owner alerts; gateway health `budgets` (limits, process
  total, each bot with its five largest users); `/status`; digest.

## Configuration

```jsonc
"server": { "budgets": {
  "daily_tokens_per_bot": 2000000, "daily_tokens_per_user": 200000,
  "daily_tokens_global": 5000000, "max_tokens_per_turn": 150000, "owner_exempt": true } }
```

Numbers are examples. Full table: `docs/guides/configuration.md` ("Token budgets").

## Failure modes

- **Overshoot by one response.** The cost of a response is known only when it arrives.
  The turn that crosses a daily limit finishes, and the cap can be exceeded by one
  response.
- **Restart drops reservations** (in memory), as it ends all running turns.
- **Estimate too low.** If a turn costs more than reserved, concurrent turns can pass
  a limit by more than one reservation (PR #29, PR #31).
- **Reminder turns** are charged to the person who set the reminder; a refusal is a
  failure ([Reminders](reminders-and-morning-brief.md)).
- **Property test** `gateway_budget_properties.rs` covers the ledger and the limit
  decision against a model.

## Source pointers

- `crates/agentos-server/src/budgets.rs`: `Budgets`, `BudgetSettings`, `Reservation`,
  `blocking_bucket`, `RESERVATION_FLOOR`, `ESTIMATE_DAYS`, `TOKEN_CAP_REASON`.
- `crates/agentos-server/src/persist.rs`: `finish_and_emit` (ledger write).
- `crates/agentos-runtime/src/executor.rs`: per-turn cap check.
- `crates/agentos-server/tests/gateway_budget_properties.rs`.

## Related

[Owner alerts and digest](owner-alerts-and-digest.md),
[Discord gateway](discord-gateway-and-personas.md), ADR 0047.
