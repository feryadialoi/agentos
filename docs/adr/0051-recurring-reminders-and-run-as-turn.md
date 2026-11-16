# ADR 0051: Recurring reminders and `run_as_turn`

Date: 2026-11-16
Status: Accepted

Implemented in PR #31 (`92e2e46`). Code: `crates/agentos-server/src/reminders.rs`.

## Context

Reminders were one-shot: a stored message posted back into the conversation at
a time. The owner wanted a proactive morning brief ("every weekday at 08:00,
give me my brief"), which needs a schedule that repeats and a reminder whose
text is run by the model, not posted as it is.

## Decision

**Recurrence.** `reminder_set` takes `repeat`: a local `time` (`HH:MM`), the
person's `utc_offset` (for example `+07:00`, within 14 hours) and optional
`weekdays` (`mon` to `sun`, every day when left out). The offset is fixed. The
workspace has no time zone database, so daylight saving time is not followed;
the person sets the reminder again after the clocks change.

**`run_as_turn`.** The reminder text runs as a normal chat turn of the bot that
owns the reminder, on behalf of the person who set it, with that bot's tools and memory, and the
answer is posted in the same conversation. It is charged to that person against `server.budgets` (ADR 0047); a turn the
budget refuses counts as a failure.

**Claim before delivery.** Each occurrence is claimed in the store first: the
due time moves to the next occurrence, then the post or turn runs. A restart
therefore never fires one occurrence twice. An occurrence the process died on is
not delivered again, and occurrences missed while the server was down are not
replayed: one fires when it is back, then the schedule continues.

**Failures.** Delivery retries back off from 20 s doubling to 1 h, up to
`MAX_ATTEMPTS` (10). A recurring reminder that fails 10 times in a row is
`paused` and its owner is told once in the conversation; it stays in
`reminder_list` and can be cancelled. A one-shot `run_as_turn` reminder runs once
and is not retried. Limits: 50 open reminders per user, at most 366 days ahead.

## Alternatives rejected

- **A time zone database.** Not added for one feature; the fixed offset is
  documented.
- **At-least-once for recurring occurrences.** Rejected for the claim-first
  rule: a duplicate morning brief costs a model turn and a post, and a missed
  one is replaced by the next day's.

## Consequences

- Reminder writes need a card for non-operators (ADR 0049). The audit says
  turns not started from a Discord message have no caller, so memory and
  reminder tools fail closed there. Whether that still holds for a
  `run_as_turn` turn was not checked (unconfirmed): the audit's commit is older than `run_as_turn`.
- The digest reports reminders fired, failed and pending (ADR 0044); fired rows
  are kept 90 days.
- Not verified: recurring reminders and the digest in real Discord (PR #31).
