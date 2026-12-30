---
title: Permissions and approval cards
last_synthesized: 2026-12-30
sources: [ADR 0003, ADR 0042, ADR 0049, ADR 0050]
---

# Permissions and approval cards

## Purpose

A tool that is not read-only asks a person before it runs. In Discord that is a
card with Allow and Deny buttons. The rules must hold under timeouts, cancels,
crashes and repeated clicks, so they are checked with a TLA+ model (ADR 0050).

## How it works

- **Default gate.** `ReadOnly` tools run; `MutatesWorkspace` and `ExternalProcess`
  tools ask (`crates/agentos/src/policies.rs`). A `shell` command that only reads
  runs without a card for an operator, like a terminal agent runs `ls` or `df`
  (`command_risk::is_read_only`, since 2026-12-07): every part is a known reader
  (`df`, `du`, `ls`, `cat`, `ps`, `systemctl status`, `docker ps`, `git log`...)
  with no sudo, no write redirect, no `$` and no backtick. A `|` or `;` inside
  quotes is an argument (`grep -Ev 'tmpfs|proc'`), and `mount` counts only when
  it lists (no arguments, `-l`, `-t TYPE`). Any other principal
  still gets a card (`CARD_FOR_NON_OPERATOR`).
- **Auto mode.** With `permissions.mode` set to `auto`, clear calls of the operator run
  without a card, and some calls ignore an "Always allow" ([Auto mode](auto-mode.md)).
- **Request.** The executor asks the broker. A durable row in
  `permission_requests` is `pending`, and a single-use sender sits in an
  in-memory map. The gateway posts the card through the outbox.
- **Who may decide.** The requester or a user bound to `operator`. Others get a
  private refusal and the card stays live. The HTTP API decides as the operator.
  Cards with no recorded requester (API-started turns, old cards) are decidable
  by any bound user. Bots cannot click.
- **First decision wins.** A decision is atomic; a repeat replays the stored
  outcome, a different one gets `409 decision_conflict`; after expiry
  `409 permission_expired`.
- **Allow once or always.** "Always allow" is a session grant: MCP tools key on
  the tool id for any arguments; `shell` stores one grant per command name the
  card lists, with any arguments, and a later command runs when every name in it
  is granted (`du -xhd1 / | sort | head` grants `du`, `head`, `sort`;
  `systemctl restart` and `systemctl stop` are different names), like a terminal
  agent's `du:*` rule (`command_risk::command_names`). What only starts a command
  is skipped with its options and their values: `env -u KEY cargo test` and
  `timeout 30s cargo test` are `cargo test`. A command with `$` or a
  backtick, and every other built-in, keys on the exact input. A root or
  dangerous command never uses a grant and always asks. Grants
  are stored in `permission_grants`, survive restarts, and are removed on session
  delete or `/reset`. A grant is visible only once its decision landed.
- **No timeout by default.** A card waits until someone answers, like a terminal
  agent waits for its user (since 2026-12-07; it was 15 minutes, and the turn was
  cancelled). The waiting run gives its run slot back (`supervisor::RunSlot`) and
  takes one again before it goes on, so an ignored card stalls only its own
  conversation, not the other bots. `server.permissions.timeoutSeconds` still sets
  a limit; past it the model is told "nobody answered the approval request in
  time", not "denied by user" (`ApprovalHandler::request_approval_outcome`).
- **A new message ends the wait.** When the turn's author sends a message while
  a card waits, the call is not run and the model reads the message with a note
  that the person spoke again (`SteerQueue::message_waiting`). Before this, a turn
  sat on a card for 15 minutes while the person kept asking what it was doing
  (2026-12-07).
- **Cards forced for some tools.** `memory_remember`, `memory_forget`,
  `reminder_set`, `reminder_cancel` are `ReadOnly` but `RunToolPolicy::card_tools`
  turns an Allow into Ask for every principal except `operator`. A policy Deny
  still denies.
- **Undeliverable card.** If the card's outbox row goes `dead`, the request is
  denied at once.
- **`ask_user`.** The model can ask a clarifying question: a card with 2 to 5
  options and an "Answer" button that opens a modal. Only the turn's author or an
  operator may answer; the first answer wins. Timeout 900 s. It fails closed
  outside a chat turn and for `peer`, and never raises a permission card.
- **Crash.** A restart cancels every `pending` permission row. With
  `resume_after_restart` on, the cards of runs that go on stay open instead
  ([Durable turns](durable-turns-and-restarts.md)).
- **Deferred interactions.** On the socket transport clicks and modal submits are
  acknowledged first (type 6; `/skill` type 5) and the content is sent as an edit.

## Configuration

`server.permissions.timeoutSeconds`, `server.permissions.question_timeout_seconds`,
`user_bindings`, `principal_tools`. The side-effect policy is in
`crates/agentos/src/policies.rs`.

## Failure modes

- **Grant race.** TLC found a request that could run on an "Always allow" grant
  whose decision never landed. Two fix rounds (`d600318`, `cc88596`); the model
  now holds over 689,948 distinct states.
- **Pending rows forever after a crash.** Found by the model, fixed in `d600318`.
- **Card never delivered.** Used to hold a run slot for the whole timeout; now
  denied at once (`7c5e87d`).
- **Grants lost on deploy.** Used to be memory only; now durable (`5350c7b`).
- **Left out of the model:** confirmation-token expiry, the surface check, the
  binding table, events and audit rows (`docs/verification/README.md`, "Abstracted away").
- **Unverified against live Discord:** type 6 for modal submits, `@original` edits,
  webhook calls without an Authorization header (PR #23).

## Source pointers

- `crates/agentos-server/src/broker.rs`: `request`, `decide`, `deny_undeliverable`,
  `grant_covers_whole_tool`.
- `crates/agentos-server/src/gateway.rs`: `send_permission_notices`,
  `require_cards_for_principal`, the click path and `may_decide_permission`.
- `crates/agentos-server/src/questions.rs`, `gateway/question_cards.rs`: `ask_user`.
- `crates/agentos-runtime/src/executor.rs`: approval raced against cancel, `card_tools`.
- `docs/verification/permission_flow.tla`, `scripts/check-permission-model.sh`.

## Related

[Tool safety](tool-safety.md), [Durable turns](durable-turns-and-restarts.md),
[Evals and verification](evals-and-verification.md), ADR 0003.
