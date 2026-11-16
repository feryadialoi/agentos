---
title: Memory
last_synthesized: 2026-11-16
sources: [ADR 0040, ADR 0049, ADR 0050]
---

# Memory

## Purpose

Bots remember facts and earlier messages per person, with no setup on the
default SQLite install, and use MemoryOS when a server is configured. Memory
must never delay or fail a chat turn, and a fact the person asks to forget must
stop reaching the model.

Not done: moving local memory into MemoryOS; semantic recall on the local
backend (keyword search only).

## How it works

- **Scope.** Per bot (`installation_id`, the application id) and per Discord user
  (`MemoryScope.user_id`). A peer bot is its own user. `principal_id` and
  `guild_id` stay in the boundary. Messages recall only from their own channel
  or thread; facts are guild wide per user; DMs are their own scope. The memory
  tools take the user from `ToolContext.caller.user_id` and fail closed without one.
- **Legacy rows.** Rows written when memory was role-scoped stay readable by the
  same bot, role and guild, are never written to, and only `owner` can forget or
  supersede them.
- **Off the turn path.** `GuardedMemory` wraps every backend. Recall waits at most
  `memory.recall_timeout_ms` (1500), then the turn runs without memory. Record,
  remember and forget have a 5 s deadline and run in spawned tasks. A circuit
  breaker opens after 3 consecutive failures for 60 s, then lets one probe
  through. MemoryOS 401/403 open it at once, 429 for `Retry-After` (cap 1 hour).
- **Budgets.** 300 characters per recalled item, 6000 per packet, 4000 per
  recorded message.
- **Per-turn context.** The packet goes through `ephemeral_context`, prepended to
  this run's user message in the request copy only, so it is never stored and
  forget takes effect at once. Old `<conversation-memory>` blocks are stripped
  from stored user messages on load.
- **Recall quality (local).** FTS5 plus `LIKE` on CJK character pairs; up to 40
  query terms; score `bm25 * (1 + 1 / (1 + age in days))`; a repeated message shows
  once.
- **Remember.** Same letters and digits as an active fact of the same subject and
  kind: corroborated. At least 60% word overlap: the old fact is superseded.
- **Forget.** Follows the `supersedes` chain, then also forgets the same person's
  overlapping facts and deletes their messages that restate it. Never touches
  another person's rows.
- **Retention (local).** At start and daily: messages older than 180 days, and
  forgotten or superseded facts older than 30 days, deleted 500 rows per
  statement. Active facts are never deleted.
- **Packet structure.** Recalled text is one line and its wrapper tags are
  defused, so a stored message cannot close `<conversation-memory>`.

## Configuration

`memory.backend` (`local` default, `memoryos`, `off`), `memory.db`,
`memory.recall_timeout_ms`, `memory.message_retention_days`,
`memory.forgotten_fact_retention_days`; MemoryOS: `url`, `api_key_env`, `scope`,
`timeout_ms`. See `docs/guides/configuration.md` ("Conversational memory").

## Failure modes

- **MemoryOS down or hung.** Turns run without a packet; health reports `ok`,
  `paused` or `probing`. Before the guard, a hung MemoryOS added about 10 s to
  every turn (PR #18).
- **Forgotten fact kept reaching the model.** The packet used to be stored in
  the user message. Fixed by the per-turn context (PR #22).
- **Credentials said in chat** are recorded and can be recalled (4 of 4 eval
  queries). Open.
- **Paraphrase with no shared words** (recall 4 of 7) needs embeddings: MemoryOS only.
- A user whose role changes starts with empty memory (the role is part of the key).
- The MemoryOS path of the quality eval has not been run (unconfirmed behaviour).

## Source pointers

- `crates/agentos-memory/src/local.rs`: `LocalMemory`, `prune`, `SAME_FACT`.
- `crates/agentos-memory/src/memoryos.rs`: scope string, error classes.
- `crates/agentos-memory/src/guard.rs`: `GuardedMemory`, breaker.
- `crates/agentos-memory/src/tool.rs`: `memory_tools`, `render`, `recall_packet`.
- `crates/agentos-server/src/gateway.rs`: `recall_chat_context`.
- `crates/agentos-memory/tests/memory_quality.rs`, `benchmarks/memory-quality/dataset.json5`.

## Related

[Discord gateway](discord-gateway-and-personas.md),
[Tool safety](tool-safety.md), [Evals and verification](evals-and-verification.md),
ADR 0040 (addenda: per-user memory, per-turn context, local retention, recall quality).
