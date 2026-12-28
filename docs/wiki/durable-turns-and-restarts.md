---
title: Durable turns and restarts
last_synthesized: 2026-12-28
sources: [ADR 0042, ADR 0038, ADR 0013, ADR 0055]
---

# Durable turns and restarts

## Purpose

The server restarts on every deploy. A person must never lose a message in
silence and never get a turn run twice. When a restart cuts a turn off, the bot
says so and asks for the message again, because the turn's tools may already
have acted (owner decision, 2026-11-15).

Not done yet: resuming a turn. `specs/durable-execution.md` is approved and being
built in steps. The first step saves what a run needs to go on (see "Saved runs"
below). Until the next one, a cut-off turn still ends as described here
(`docs/reliability/failure-modes.md`, section 7).

## How it works

- **Inbox.** Table `gateway_inbox`, `UNIQUE (conversation_key, message_id)`.
  States: `queued`, `claimed`, `steered`, `done`, `cancelled`. A message that
  arrives while a turn runs or during shutdown is stored `queued` and answered
  after the restart. A new message joins the queue behind queued ones.
- **Turn record.** `gateway_turns` holds one row per conversation. A turn left
  `interrupted` is copied to `gateway_interrupted_turns` until the person was told.
- **Boot.** Interrupted turns get one `chat.restarted` notice in their channel
  ("I was restarted while working on your last message ... Please send it again").
  If the post fails the row stays and the next boot retries. Then queued
  conversations start their oldest message.
- **Requeue rule.** A claimed message goes back to `queued` only when no turn
  began for it.
- **Steered messages.** Recorded `steered` before reaching the turn. `done` when
  the turn completes. When the turn ends without an answer (fail, cancel, turn
  limit, restart), messages the model never read go back to `queued`. Of the ones
  it already read, which sit in the session history, only the newest goes back to
  `queued`, and only when no unread message is waiting; the others are `done`.
  One follow-up turn then answers the backlog once, instead of one turn per
  message answering the same old question again (seen 2026-12-07).
  `/stop` cancels steered rows with the queue.
- **Outbox.** At least once. `sending` rows return to `pending` at open. Backoff
  2 s, factor 2, cap 5 min; `dead` after 6 attempts or a permanent 4xx; a due row
  already at the cap goes `dead` instead of being claimed again. A dead permission
  card denies its request at once (`chat.permission_undeliverable`).
- **Timing.** Permission cards wait for an answer (no limit unless
  `server.permissions.timeoutSeconds` is set); `ask_user` waits time out at 15
  minutes (`question_timeout_seconds`, 900).
- **Stop note.** A run that ends without an answer (cancelled, failed, token cap)
  appends `[Stopped before answering: ...]` to the session after the request, the
  way a terminal agent marks an interrupted request, so the next turn answers the
  newest message instead of taking the old request up again (`note_unanswered`).
  Shutdown drains 30 s and cancels 5 s; compose `stop_grace_period` is 45 s.
- **API runs.** An execution in flight at restart becomes `failed` with class
  `interrupted_by_restart`. No resume, no repeat.
- **Saved runs.** Only with `resume_after_restart` on. `run_records` holds how a run
  started: its rights, limits, context and images. `run_steps` holds one row per tool
  call, written before the tool runs and completed with its masked result when it ends.
  A row without a result means nobody knows what the call did. When the start cannot be
  saved, the tool does not run. The end of the run deletes both, and boot deletes rows
  whose run has ended. Nothing reads them yet.
- **Session lookup.** A surface's latest session is found by title through an index;
  the in-memory session cache is an LRU of 4096 surfaces.

## Configuration

`server.permissions.timeoutSeconds`, `server.permissions.question_timeout_seconds`,
`server.execution.shutdown_grace_seconds`, `server.execution.resume_after_restart`
(default false, also accepted as `resumeAfterRestart`), `busy_input_mode`. Compose
`stop_grace_period` in `deploy/docker-compose.yml`.

## Failure modes

- **Message accepted by Discord, crash before `delivered`:** the row is `pending`
  after restart and posts twice. Discord has no idempotency key for messages
  (ADR 0038). Chat chunks carry a nonce with `enforce_nonce`; not exercised
  against live Discord.
- **Finished turn ran again after restart** (completed turn, message not marked
  done): found by the inbox property test, fixed in `588f915`.
- **New message overwrote an interrupted turn,** so its notice was never sent:
  found by the property test, fixed by `gateway_interrupted_turns` (`d600318`).
- **Outbox row whose send crashes the process** was claimed after every restart:
  fixed (`d600318`).
- **Side effect already done** by an interrupted turn is not undone
  (`docs/reliability/retry-matrix.md`).
- **Questions** from `ask_user` are in memory; buttons from before a restart answer
  "expired".

## Source pointers

- `crates/agentos-server/src/persist.rs`: schema, `interrupted_gateway_turns`,
  `finish_gateway_turn`, `queued_gateway_conversations`, `recover_interrupted`.
- `crates/agentos-server/src/gateway.rs`: boot drain (search `chat.restarted`),
  `run_discord_chat`, `steer_running_turn`.
- `crates/agentos-server/src/outbox.rs`: `OutboxPolicy` (`max_attempts: 6`).
- `crates/agentos-core/src/run_journal.rs`, `crates/agentos-server/src/run_record.rs`:
  what is saved of a run; `execute_one` in `crates/agentos-runtime/src/executor.rs` calls it.
- `crates/agentos-server/tests/gateway_inbox_properties.rs`,
  `gateway_outbox_properties.rs`: the reference-model tests.
- `crates/agentos-gateway/src/i18n.rs`: `chat.restarted`.

## Related

[Discord gateway](discord-gateway-and-personas.md),
[Permissions and approval cards](permissions-and-approval-cards.md),
[Evals and verification](evals-and-verification.md), `docs/reliability/`.
