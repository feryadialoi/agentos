# ADR 0042: Gateway turn durability across restarts

Date: 2026-11-15
Status: Accepted

Owner decision of 2026-11-15. Builds on ADR 0035 (gateway) and ADR 0038
(outbound queue). Implemented in PRs #15, #16, #21 and #24.

## Context

A deploy restarts the server several times a day. Before this change a chat
message could be lost or answered twice around a restart:

- Discord does not redeliver a message after a new IDENTIFY, so a turn that
  was running when the process stopped ended with no reply at all.
- A claimed inbox message was queued again on every boot, so a half finished
  turn ran a second time on top of its own history. Its tools may already
  have had side effects (a file written, a command run).
- The inbox was keyed by message id alone, so two bots mentioned in one
  message shared one row, and one bot finishing it dropped the other's
  queued answer.
- A permission card that waited 24 hours held one of the global run slots.
- A permission card that could not be delivered left the run waiting for the
  whole timeout.

## Decision

**Per-bot inbox, keyed `(conversation_key, message_id)`.** Table
`gateway_inbox` has `UNIQUE (conversation_key, message_id)`. States: `queued`,
`claimed`, `steered`, `done`, `cancelled`. Existing databases are rebuilt in
place. A message that arrives while a turn runs, or during shutdown, is
stored as `queued` and answered after the restart. A new message joins the
queue behind messages already queued in its conversation.

**A turn cut off by a restart is never re-run.** A claimed message is queued
again only if no turn ever began for it. At boot, every turn left in state
`interrupted` (and a turn cancelled by shutdown, which stays `running`) gets
one notice in the channel where it was answering: `chat.restarted`, "I was
restarted while working on your last message ... Please send it again." The
interrupted turn is kept in its own table, `gateway_interrupted_turns`, until
the notice went out, so a newer message in the same conversation cannot erase
the record. If posting the notice fails, the row stays and the next boot
tries again.

**Steered messages are recorded.** A follow-up handed to a running turn is
stored as `steered` first. It becomes `done` when the turn completes and goes
back to `queued` when the turn fails, is cancelled, hits the turn limit or
the process restarts.

**Outbox give-up.** The outbox (ADR 0038) marks a row `dead` after
`max_attempts` (6) or on a permanent rejection. A due row already at the cap
is made `dead` instead of being claimed once more, so a row whose send stops
the process is not claimed after every restart. When a permission card's row
goes `dead`, the request is denied at once and the person is told the card
could not be posted (`chat.permission_undeliverable`).

**Permission wait.** An unanswered permission request is denied after 15
minutes (`server.permissions.timeoutSeconds` default 900, was 24 hours).
`ask_user` questions use `server.permissions.question_timeout_seconds`
(default 900). Both hold a run slot while they wait. "Always allow" grants are
stored in `permission_grants` and survive restarts; session delete and `/reset`
remove them.

Update 2026-12-07: a permission request no longer expires by default
(`timeoutSeconds` unset), the way a terminal agent waits for its user. A run
waiting on a card gives its run slot back and takes one again before it goes
on, so an ignored card stalls only its own conversation; a new message from the
turn's author skips the card. `ask_user` questions keep their 900 s limit.

**Shutdown timing.** The server drains for 30 s and cancels for 5 s. Compose
`stop_grace_period` is 45 s, because 30 s killed the server before the cancel
phase.

## Alternatives rejected

- **Re-run the interrupted turn after the restart.** Rejected: its tools may
  have already acted, and the run would repeat them on top of its own history.
  The person is asked to resend instead, and decides whether to.
- **Resume the turn from its stored history.** Not available: there are no
  durable tool checkpoints (see `docs/reliability/failure-modes.md`, section 7).
- **Keep the 24 hour permission wait.** Rejected: a pending card holds a
  global run slot.

## Consequences

- A turn lost to a restart costs the person one resend. No turn runs twice.
- Outbox delivery stays at least once (ADR 0038): a message accepted by
  Discord just before a crash can post twice.
- Questions from `ask_user` live in memory only. Buttons from before a restart
  answer "expired"; the turn itself is covered by the restart notice.
- Property tests (inbox against a reference model, outbox) and the TLA+
  permission model cover these rules. They found six defects, all fixed (ADR
  0050).
- Not verified against a live Discord: the restart notice post itself was
  tested at store level only (PR #16).
