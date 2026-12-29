---
title: Multi-bot Discord gateway and personas
last_synthesized: 2026-11-16
sources: [ADR 0035, ADR 0038, ADR 0039, ADR 0043]
---

# Multi-bot Discord gateway and personas

## Purpose

One `agentos serve` process runs several Discord persona bots (a main bot plus
`extra_bots`), each speaking as its own identity package. Operators and users
chat with them, steer workflows and approve tools from Discord. The gateway is
provider-neutral (ADR 0035) with Discord as the adapter.

Not done: bots are not separate processes, and they do not share memory (each
bot, and inside it each user, has its own scope, see [Memory](memory.md)).

## How it works

- **Addressing.** A server channel message answers only when it mentions the bot
  user (not the role). A joined thread needs no further mention. A DM needs none.
  A reply without a ping is ignored on purpose. Guild and channel allowlists and
  the user-to-principal binding (`user_bindings`) apply first.
- **Personas are for bots only.** Only `agentos serve` adds the identity package
  (Orbi by default) to the main agent's prompt, through `with_identity`. The
  interactive modes (the full-screen chat, `agentos run`, the REPL) answer as
  plain agentos with no persona.
- **Principals.** `operator`, `member`, `peer`, or another bound role. The
  principal decides which tools a turn offers (see [Tool safety](tool-safety.md)).
- **Inbox and turns.** A message is stored in `gateway_inbox` keyed
  `(conversation_key, message_id)`, then claimed and run as a turn. Busy modes:
  `queue` (default, durable FIFO), `interrupt`, `steer`. See
  [Durable turns and restarts](durable-turns-and-restarts.md).
- **Shared threads.** With `shared_thread_sessions`, a thread is one session for
  everyone; each message carries its author's name. A message that arrives during
  a turn is steered into it only when its author started the turn.
- **Bot to bot.** A listed sibling bot is the `peer` principal and has no tools
  unless `principal_tools.peer` grants some. Its message is labelled
  `[Name, a bot]`, the turn gets a note that this is conversation and not a task,
  and a turn with no tools says so. A tool call written as text is cut from the
  answer; an empty answer is never sent. Bots answer each other at most 4 times
  in a row (`MAX_BOT_HOPS`); a hop expires after 10 minutes (`BOT_HOP_WINDOW`).
  A peer's ping in the `notify_channel` is answered even if that channel is not
  on `channel_allowlist`.
- **Per-turn context.** The bot roster, persona and recalled memory are sent with
  the turn only, in the request copy, and are never stored in the session. A
  Discord turn is told it is a chat so answers stay short.
- **Outbound.** Attention, permission and MCP sign-in notices go through the
  durable outbox (ADR 0038). Chat answers are sent in chunks of at most 1900
  characters, honouring Discord's `retry_after`, with a nonce per chunk.
- **Wording.** Copy lives in a message catalog with a `locale` and `templates`
  override (ADR 0039).
- **Socket.** A missed heartbeat ACK drops the connection and resumes. Close codes
  4004 and 4010 to 4014 stop the loop and show as `fatalCloseCode`. Startup
  refuses two bots with the same application id or token.

## Configuration

`server.gateway.discord`: `extra_bots`, `user_bindings`, `principal_tools`,
`peer_bots`, `shared_thread_sessions`, `busy_input_mode`, `notify_channel`,
`channel_allowlist`, `guild_allowlist`, `quiet_hours`. Full table and examples:
`docs/guides/configuration.md` (sections "Discord chat addressing" and "Discord
safety").

## Failure modes

- **Greeting answered as an old task.** A bot greeted three bots in a thread; all
  answered an old `pwd` request and one posted `<invoke name="shell">` as text.
  Fixed by the label, the turn note and the markup strip (PR #26). The prompt text
  is unit tested; model behaviour is checked only by the live persona suite
  ([Evals and verification](evals-and-verification.md)).
- **Bot loop.** Stops after 4 bot-to-bot replies until a person speaks. The hop
  count is in memory, so a restart resets it.
- **Deaf bot.** A half-open TCP connection used to leave a bot deaf while health
  said connected. The heartbeat rule fixes it. The owner is alerted when a bot
  stays disconnected 3 minutes ([Owner alerts and digest](owner-alerts-and-digest.md)).
- **Two bots mentioned in one message** used to share one inbox row. The key now
  includes the conversation.
- **Not verified against live Discord:** the restart notice post, `enforce_nonce`
  dedup, deferred interaction types (PRs #16, #17, #23).

## Source pointers

- `crates/agentos-server/src/gateway.rs`: `handle_socket_message`,
  `run_discord_chat`, `peer_ping_in_notify_channel`, `bot_hops_within`,
  `MAX_BOT_HOPS`, `BOT_HOP_WINDOW`, `steer_running_turn`, `without_tool_markup`,
  `recall_chat_context`, `run_notifier`, `restrict_to_principal`.
- `crates/agentos-server/src/outbox.rs`: outbox worker and retry policy.
- `crates/agentos-gateway/src/`: `pipeline.rs`, `authorize.rs`, `i18n.rs` (catalog).
- `crates/agentos-gateway-discord/src/`: `gateway_ws.rs` (socket), `rest.rs`,
  `interaction.rs`.
- `crates/agentos-server/src/identity.rs`, `crates/agentos-identity/`: persona packages.
- `crates/agentos-cli/src/main.rs`: `with_identity` (bot mode only, called in
  `serve`); `build_agent_builder` adds no persona.
- `crates/agentos-server/tests/persona_behaviour.rs`: offline persona suite.

## Related

[Durable turns and restarts](durable-turns-and-restarts.md),
[Permissions and approval cards](permissions-and-approval-cards.md),
[Memory](memory.md), ADR 0035, 0038, 0039, 0043.
