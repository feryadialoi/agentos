---
title: Reminders and morning brief
last_synthesized: 2026-11-16
sources: [ADR 0051, ADR 0047, ADR 0049]
---

# Reminders and morning brief

## Purpose

The assistant can post a message back into a conversation later, repeat it on a
schedule, and run it as a model turn. The proactive morning brief is a recurring
`run_as_turn` reminder ("every weekday at 08:00, give me my brief").

## How it works

- **Tools.** `reminder_set`, `reminder_list`, `reminder_cancel`, always registered by
  `agentos serve`. Rows live in `.agentos/reminders.sqlite3`.
- **One-shot.** Delivered at least once: marked sent only after Discord accepted
  it. Failed posts retry with backoff 20 s doubling to 1 h.
- **Recurring.** `repeat` takes a local `time` (`HH:MM`), a fixed `utc_offset`
  (`+07:00`, within 14 hours) and optional `weekdays`. No time zone database, so
  daylight saving is not followed; set it again after the clocks change.
- **Claim first.** Each occurrence is claimed (due time moved to the next one)
  before it is delivered. A restart never fires one twice; an occurrence the
  process died on is not delivered again; missed occurrences are not replayed.
- **`run_as_turn`.** The text runs as a chat turn of the bot that owns the
  reminder, on behalf of the person who set it, with that bot's tools and memory.
  The answer is posted in the same conversation. Charged to that person against
  `server.budgets`; a refused turn counts as a failure.
- **Limits.** 50 open reminders per user; at most 366 days ahead; dispatcher tick
  20 s; fired rows kept 90 days.
- **Failures.** After 10 failed attempts a one-shot reminder is `dead`; a recurring
  reminder that fails 10 times in a row is `paused` and its owner is told once. A
  paused reminder stays in `reminder_list` and can be cancelled. A one-shot
  `run_as_turn` runs once, no retry.
- **Cards.** Non-operators need a card for `reminder_set` and `reminder_cancel`
  ([Permissions](permissions-and-approval-cards.md)).

## Configuration

No `reminders` config block. Behaviour is in the tool inputs. Budgets:
`server.budgets`. See `docs/guides/configuration.md` ("Assistant profile and
reminders").

## Failure modes

- **Dead rows blocked every later reminder.** An undeliverable reminder used to
  retry every 20 s forever; 50 such rows blocked the rest. Fixed by the backoff and
  the `dead` state (PR #16).
- **Daylight saving drift.** Expected: the offset is fixed.
- **Delivery depends on Discord.** The digest reports reminders fired, failed and
  pending ([Owner alerts and digest](owner-alerts-and-digest.md)).
- **Caller on reminder-fired turns:** the audit says turns not started from a
  Discord message have no caller and memory and reminder tools fail closed there.
  Whether that holds for `run_as_turn` was not checked (unconfirmed).
- **Not verified in real Discord:** recurring reminders and `run_as_turn` (PR #31).

## Source pointers

- `crates/agentos-server/src/reminders.rs`: `Recurrence`, `ReminderStore`,
  `reminder_tools`, `tick`, `run_dispatcher`, `MAX_ATTEMPTS`, `retry_delay_ms`.
- `crates/agentos-server/tests/reminder_backoff_properties.rs`.

## Related

[Token budgets](token-budgets.md), [Owner alerts and digest](owner-alerts-and-digest.md),
[Backups](backups-and-restore.md) (`reminders.sqlite3` is always in the set), ADR 0051.
