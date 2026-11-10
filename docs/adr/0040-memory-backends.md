# ADR 0040: Memory backends

Date: 2026-11-10
Status: Accepted

## Context

`agentos-memory` was a Postgres-only `MemoryStore`. `ServerState::start`
enabled it only when the session store was Postgres, so the default SQLite
install had no memory. Of its five methods, only `append_event` and keyword
`search_episodes` ran (from the Discord gateway). Nothing called
`upsert_fact` or `forget_fact`, and nothing produced embeddings, so the fact
layer and the pgvector path never ran. Tools also had no way to know whose
memory a call belonged to: `ToolContext` carried no caller identity.

MemoryOS (a separate project) already does fact reconciliation, local
embeddings, reranking, quarantine and history. The owner wants memory to work
with no setup and to get MemoryOS memory when a server is configured.

## Decision

**One trait, two backends.** `agentos_memory::Memory` has `record` (keep a
message), `recall` (facts first, then messages), `remember` and `forget`.
The gateway and the agent tools see only `Arc<dyn Memory>`.

- `LocalMemory`: its own SQLite file (default `.agentos/memory.sqlite3`)
  with FTS5 over messages and facts, so it works whichever session store the
  deployment uses. `recall` takes up to a third of `limit` as matching
  messages; the rest are facts, query matches by BM25 first, then by
  importance. User text becomes an FTS5 query of quoted words joined by `OR`,
  so punctuation is never read as FTS5 syntax. An exact repeat of a current
  fact (same subject, kind and value, ignoring case and outer spaces) returns
  the existing id as `corroborated`. Replacing a value takes an explicit
  `supersedes` id; there is no implicit "same subject replaces" rule, because
  one subject often holds several true facts.
- `MemoryOsMemory`: calls the MemoryOS REST API with `reqwest` (`/readyz`,
  `/v1/commits`, `/v1/recall`, `/v1/facts/{id}`, `/v1/facts/{id}/invalidate`).
  It does not depend on `memoryos-sdk`, so building AgentOS never needs the
  MemoryOS repository. `record` commits an episode with no facts.

**Scope.** `MemoryScope { installation_id, principal_id, guild_id }` is the
hard filter in both backends. MemoryOS scope ids allow only
`[A-Za-z0-9_.-]`, so `MemoryOsMemory` maps a caller to
`<scope>.<installation>.<principal>[.<guild>]` with other characters replaced
by `_` (default `scope` is `agent:agentos`). The default kind is `agent:`
because MemoryOS quarantines agent-trust commits to `user:*` and `shared:*`
until an admin approves them. `forget` reads the fact first and refuses one
whose scope is not the caller's, since one API key may cover every caller.

**Caller identity.** `ToolContext` gains `caller: Option<ToolCaller>`.
`RunToolPolicy` (already per run, already reaching tool dispatch for its
`workspace`) gains `caller`; the executor copies it into each `ToolContext`.
The Discord gateway sets it from the resolved principal. A run with no caller
(CLI, TUI, HTTP API) gets a tool error from the memory tools, never a guessed
scope.

**Tools.** `memory_remember`, `memory_recall`, `memory_forget`, registered by
`agentos serve` when memory is on. All classify as `ReadOnly`: like
`send_message`, they change only the agent's own caller-scoped state, so they
run without an approval card. `permissions.tools` can still gate them by name.

**Configuration.** `memory.backend` is `local` (default when the block is
absent), `memoryos` or `off`. `memoryos` needs `url` and an API key from the
variable named by `api_key_env` (default `MEMORYOS_API_KEY`); `scope` and
`timeout_ms` (default 5000) are optional.

**Failure.** Memory never blocks a turn. Recall and record errors log a
warning and the turn runs without recalled context. A backend that cannot
start (MemoryOS unreachable or not ready, missing key) leaves the server
running without memory and prints why; it never falls back to `LocalMemory`
silently, because that would split one person's memory across two stores.

## Consequences

- Memory now works on the default SQLite install.
- `PostgresMemoryStore`, its `conversation_events` and `memory_facts`
  migration, and the `pgvector` dependency are gone. Existing rows in those
  Postgres tables are left untouched and are not imported.
- Postgres deployments no longer need the `vector` extension for AgentOS.
  `compose.postgres.yml` still uses the pgvector image; that is harmless.
- `LocalMemory` has no semantic recall. Semantic recall is what the MemoryOS
  backend is for.
- Every `ToolContext` literal now names `caller`.
- Moving local memory into MemoryOS is not provided yet.
