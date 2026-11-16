# ADR 0047: Token budgets

Date: 2026-11-15
Status: Accepted

Implemented in PR #29 (`7efcaf6`, `e85c1d6`) and PR #31 (`dd89580`).

## Context

Several bots share one model account. A bot-to-bot loop, one heavy user or a
long tool run could spend the account's tokens with no limit and no record of
who spent them.

## Decision

**Ledger** (`crates/agentos-server/src/budgets.rs`). A durable row per UTC day,
bot (application id) and subject (the Discord user id; a peer bot's turns share
one row per bot). It is written in the transaction that stamps the execution
terminal, so failed and cancelled turns count and each turn counts once. It is
written whether or not a limit is set. Rows older than 90 days are pruned by
the retention sweep.

**Limits** (`server.budgets`, all optional, off by default): `daily_tokens_per_bot`,
`daily_tokens_per_user` (per user per bot), `daily_tokens_global`,
`max_tokens_per_turn`, and `owner_exempt` (default true: `operator` skips the
per-user limit; per-bot and global limits apply to everyone). `0` means not
set. Budgets are tokens, never currency, because prices are not in the
codebase.

**Admission with reservations.** A turn runs only while every applicable limit
is above the day's recorded tokens plus tokens reserved by running turns. An
admitted turn reserves an estimate in every applicable bucket: the per-turn
cap when set, else the bot's average turn cost over the last 7 days, never
below 2000 (`RESERVATION_FLOOR`). The reservation is released when the
execution reaches a terminal state, right after its real cost enters the
ledger, or when the turn never starts. Concurrent turns can therefore pass a
daily limit by at most one reservation. Reservations are in memory only.

**Per-turn cap in the runtime.** `max_tokens_per_turn` rides on
`RunToolPolicy::token_budget`. The executor checks it before every model
request and ends the run with `AgentError::TokenBudget` (cancelled, reason
`token_cap`). The earlier pump-side cancel was removed. It applies to every
execution, also those started over HTTP.

**User-facing behaviour.** A refused person is told once per day per bot; later
messages that day get a reaction only. A refused peer bot gets no reply, so a
bot loop stops at the per-user limit. `/stop` is never refused. Owner alerts
fire at 80% and 100% (ADR 0044). Usage is in gateway health under `budgets` and
in `/status`.

## Alternatives rejected

- **Currency budgets.** Rejected: no price table.
- **Count after the fact only.** The first version (PR #29) did, and
  concurrent turns overshot. Reservations replaced it (PR #31).
- **Cancel from the pump at the cap.** Replaced by the runtime check, which
  never sends a request once at the cap.

## Consequences

- The cost of a response is known only when it arrives, so a run can exceed the
  cap by one response. The turn that crosses a daily limit still finishes.
- A restart ends every running turn and drops every reservation.
- A `run_as_turn` reminder (ADR 0051) is charged to the person who set it, and
  a refused one counts as a failure.
