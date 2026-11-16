---
title: Owner alerts and digest
last_synthesized: 2026-11-16
sources: [ADR 0044, ADR 0045, ADR 0046, ADR 0047]
---

# Owner alerts and digest

## Purpose

The owner should hear about a bot that stopped answering or a model provider
that keeps failing before a user reports it, and should hear from a healthy
server too. Alerts report problems; the daily digest reports a normal day.

## How it works

- **Watchdog.** One tick per minute. Posts to `notify_channel` when:
  - Discord closed a bot's socket for good (bad token, disallowed intents);
  - a bot stayed disconnected 3 ticks;
  - 3 runs failed at the provider within 10 minutes with none succeeding (the post
    carries the last provider error, for example HTTP 402);
  - a fallback model answers for the primary, and when the primary answers again;
  - no good backup set for two intervals;
  - a bot or the process reaches 80% and 100% of a daily token limit.
- **Once and once.** Each condition posts when it starts and once when it clears.
  State is in memory, so after a restart a condition that still holds posts again.
- **Poster.** The first bot that can post, since the affected bot may be the usual poster.
- **Digest.** At `server.digest.hour_utc` (default 0) the channel gets the previous UTC
  day, built from stored data, no model call: runs per bot with top error classes and
  median and p95 run time, tokens against budgets and top 3 users, runs a fallback
  answered, backup sets and newest good age, Discord reconnects, a stopped bot,
  messages given up, runs a restart cut off, reminders. Empty parts omitted; under
  2000 characters; a quiet day is one line.
- **Once a day.** The posted day is stored in the usage ledger's marker table. A server
  down at the hour posts the most recent completed day only. A refused post is retried
  every minute.
- **API.** `GET /api/v1/gateway/digest?day=YYYY-MM-DD`; gateway health lists every
  bot under `bots`.

## Configuration

`server.digest = { enabled (true), hour_utc (0) }`. Both alerts and digest need
`server.gateway.discord.notify_channel`; without it nothing is posted. See
`docs/guides/configuration.md` ("Daily owner digest").

## Failure modes

- **No `notify_channel`:** silent. Health JSON still shows the state.
- **Alert text** is English and not in the message catalog.
- **Reconnects in the digest** count since the server started, not the day.
- **Not run against a live bot:** the watchdog loop and the digest (PRs #25, #31).
  The tracker and the SQL are unit tested.
- If no bot can post (all down), no alert is sent (inference from "the first bot
  that can post"; unconfirmed).

## Source pointers

- `crates/agentos-server/src/alerts.rs`: `Tracker`, `run_watchdog`, `bot_statuses`,
  `TICK`, `DOWN_TICKS`, `PROVIDER_WINDOW_MS`, `PROVIDER_FAILURES`.
- `crates/agentos-server/src/digest.rs`: `build`, `render`, `post_if_due`, `run_scheduler`,
  `DigestSettings`, `MAX_CHARS`.
- `crates/agentos-server/src/gateway_admin.rs`: health and digest endpoints.

## Related

[Backups](backups-and-restore.md), [Model fallback](model-fallback.md),
[Token budgets](token-budgets.md), [Reminders](reminders-and-morning-brief.md), ADR 0044.
