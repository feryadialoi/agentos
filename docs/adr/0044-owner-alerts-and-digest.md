# ADR 0044: Owner alerts watchdog and daily digest

Date: 2026-11-15
Status: Accepted

Implemented in PR #25 (watchdog), PR #29 (fallback, backup and budget alerts)
and PR #31 (digest).

## Context

A dead socket, a rejected token or a model provider with no credit showed only
on `GET /api/v1/gateway/health`. The first sign was a bot that stopped
answering. A healthy server also said nothing, so silence could not be told
from a dead process.

## Decision

**Watchdog** (`crates/agentos-server/src/alerts.rs`). One tick per minute posts
to the `notify_channel` when:

| Condition | Threshold |
|---|---|
| Discord closed a bot's socket for good (bad token, disallowed intents) | at once |
| A bot stayed disconnected | 3 ticks (3 minutes) |
| Runs failed at the model provider | 3 failures within 10 minutes, none succeeded; the post carries the last provider error |
| A fallback model answers for the primary (ADR 0046) | once on switch, once on recovery |
| No good SQLite snapshot set (ADR 0045) | two backup intervals |
| A bot or the process passes 80% and 100% of a daily token limit (ADR 0047) | once each |

Each condition is posted once when it starts and once when it clears. The alert
goes out through the first bot that can post, because the bot it is about may
be the usual poster. Gateway health gets a `bots` list with one entry per bot.

**Daily digest** (`crates/agentos-server/src/digest.rs`). Once a day, at
`server.digest.hour_utc` (default 0), the notify channel gets a summary of the
previous UTC day, built from stored data only (executions, usage ledger,
outbox, backup sets on disk, reminders). No model is called. Content: runs per
bot with top error classes and run times, tokens against budgets, runs a
fallback answered, backups, Discord reconnects, messages given up, runs a
restart cut off, reminders. Empty parts are left out; the message stays under
2000 characters. The posted day is stored in the usage ledger's marker table,
so a restart neither skips nor repeats a day. A server that was down at the
hour posts for the most recent completed day only. The same data is served by
`GET /api/v1/gateway/digest?day=YYYY-MM-DD`.

## Alternatives rejected

- **Page on every error.** Rejected: thresholds (3 minutes, 3 failures in 10
  minutes) exist because reconnects and single failures are normal.
- **Persist alert state.** Not done: state is in memory, so after a restart a
  condition that still holds is posted again. That is wanted for a problem
  nobody fixed.
- **A digest that asks the model to summarise.** Rejected: a digest that needs
  a working model fails when the model is the problem.

## Consequences

- Needs `notify_channel`. Without it nothing is posted.
- Alert and digest text is English and not in the message catalog (ADR 0039).
- Discord reconnect counts in the digest are counted since the server started,
  not for the day.
- The watchdog loop and the digest were unit tested and not run against live
  Discord (PRs #25 and #31).
