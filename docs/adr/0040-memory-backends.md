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

**Scope.** `MemoryScope { installation_id, principal_id, guild_id, user_id,
conversation }` is the hard filter in both backends (see "Per-user memory"
below for `user_id` and `conversation`, added 2026-11-15). MemoryOS scope ids
allow only `[A-Za-z0-9_.-]`, so `MemoryOsMemory` maps a caller to
`<scope>.<installation>.<principal>.<guild or _>.<user>` with other
characters replaced by `_` (default `scope` is `agent:agentos`). The default
kind is `agent:` because MemoryOS quarantines agent-trust commits to
`user:*` and `shared:*` until an admin approves them. `forget` and
`supersedes` read the fact first and refuse one whose scope is not the
caller's, and `recall` drops any returned fact outside the requested scopes
or not `active`, since one API key may cover every caller.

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
warning and the turn runs without recalled context. A misconfigured backend
(missing URL or key, a local database that cannot open) leaves the server
running without memory and prints why; it never falls back to `LocalMemory`
silently, because that would split one person's memory across two stores. A
MemoryOS server that is down at startup is not a configuration error: see
"Off the critical path" below.

## Per-user memory (2026-11-15)

An audit found memory scoped by principal role (`owner`, `member`, `peer`)
instead of by person: every member of a bot shared one memory, and the
recall plus two record calls ran in line with every turn.

**Per bot and per Discord user.** `MemoryScope.user_id` is the message
author's Discord id; a peer bot gets the peer bot's id, so bot B and bot C
stay apart inside bot A. `installation_id` stays the bot's application id,
so bots never share memory. `principal_id` and `guild_id` stay in the
boundary. The memory tools take `user_id` from `ToolContext.caller.user_id`
only; a caller without one fails closed like a run with no caller.

- `LocalMemory`: an in-place migration adds a nullable `user_id` column to
  `memory_messages` and `memory_facts` (checked through `pragma_table_info`,
  then `ALTER TABLE ADD COLUMN`). Every query filters on it: fact recall,
  message recall, record, the duplicate check, supersede and forget. New rows
  always carry it. An edit of a recorded message only replaces a row of the
  same user.
- `MemoryOsMemory`: new writes go to
  `<kind>:<base>.<installation>.<principal>.<guild or _>.<user>`. Parts are
  sanitized to `[A-Za-z0-9_-]`, so the dots split them unambiguously; the
  per-user form always has four parts after the base and the legacy form two
  or three, so they never collide. `_` is never a Discord guild id. Recall
  sends both the per-user and the legacy scope.

**Legacy rows are kept, read-only.** Rows written before this change (local
rows with a NULL `user_id`, MemoryOS facts in
`<base>.<installation>.<principal>[.<guild>]`) are not reset. They are still
recalled for every user of the same bot, role and guild, exactly as before,
so they stay shared within a role until they expire or are forgotten. No new
write goes to them, a repeat of a legacy fact creates a new per-user fact
instead of corroborating the legacy one, and a legacy message is not edited.
A legacy row has no owning user, so only the `owner` principal may forget or
supersede a legacy fact; any other caller gets "not a current fact".

**Messages stay in their conversation.** `MemoryScope.conversation` is the
channel or thread the turn runs in. Local recall returns verbatim messages
only from that conversation (`COALESCE(thread_id, channel_id)`), and none
when it is unset. Facts stay guild wide per user. DMs have no guild, so they
remain their own scope. MemoryOS recall returns facts only, so this applies
to the local backend.

**Off the critical path.** `GuardedMemory` wraps every backend (`agentos
serve` builds it):

- `recall` has a deadline, `memory.recall_timeout_ms` (default 1500). On
  timeout the turn runs with no memory packet.
- `record`, `remember` and `forget` have a 5 s deadline. The gateway records
  the user message and the answer in spawned tasks, so they never delay or
  fail a turn; a failure logs a warning.
- A circuit breaker opens after 3 consecutive failures or timeouts and skips
  the backend for 60 s, then lets one probe call through: success closes it,
  failure reopens it. A probe whose caller vanished is replaced after another
  cool-down. Bad input and unknown facts are answers, not failures.
- MemoryOS errors are classified: 401/403 open the breaker at once and log
  at error level once per open; 429 opens it for `Retry-After` seconds
  (capped at one hour); 5xx, timeouts and refused connections are transient.
  `Memory::health()` reports `ok`, `paused` or `probing`, whether the last
  pause was an auth error, and the last error.
- At startup `MemoryOsMemory::new` builds the client unconditionally;
  `/readyz` failing is a warning, and the breaker handles the outage.

**Budgets.** Each recalled item in the turn's memory packet is cut to 300
characters and the packet to 6000 (`MAX_RECALL_ITEM_CHARS`,
`MAX_RECALL_PACKET_CHARS`); a recorded message is cut to 4000
(`MAX_RECORDED_CHARS`). Cuts fall on character boundaries.

**Concurrency.** Local `remember` runs in `BEGIN IMMEDIATE`, so the duplicate
check and the insert cannot race, and a reader never fails upgrading to a
writer.

**Not changed here.** The recall packet was still written into the stored
user message; see "Per-turn context" below.

## Per-turn context (2026-11-15)

The gateway wrote the recall packet, the persona and the sibling-bot roster
into the user message it submitted, so all three were stored in the session
on every turn. Sessions are permanent per surface and compaction always keeps
the first message, so a fact the person asked to forget kept reaching the
model, and the repeated blocks filled history and brought compaction sooner.

**A context channel that is never stored.** `RunToolPolicy` (already the
per-run carrier for `caller` and `steer`) gains `ephemeral_context`, and the
gateway's `RuntimeTurnRequest` gains a field of the same name that the
supervisor copies into it. For every model request of the run, the executor
puts that text, then a blank line, in front of the text of this run's user
message, in the request copy only. The stored message, and the history that
compaction and the context estimate see, never contain it.

Placement: the system prompt would change on every turn and invalidate
provider prefix caching for the whole history; a separate message would add
a user turn and break the role alternation the Anthropic and OpenAI mappings
rely on. Leading the current user message keeps the system prompt and all
earlier history byte-identical across turns and adds no message. If
compaction removes this run's user message during a long tool run, the
context joins the system prompt for those requests instead.

The gateway sends the bot roster, the persona and the recall packet (in that
order) through the channel. The `<task-contract>` block is specific to one
message and stays in it.

**Old sessions.** Stored history is not rewritten. When a session is loaded
for a model request, a `<conversation-memory>` block is removed from the
first text of each historical user message, only where the gateway used to
put it: at the very start, or right after its own `<task-contract>`,
`<bots>` or `<persona>` blocks, up to the first closing tag. A block typed
later in a message stays, and the current input is never stripped. Old
`<persona>` and `<bots>` blocks are left in history; they repeat what the
current turn's context says.

## Local retention (2026-11-15)

`LocalMemory` never deleted anything: `memory_messages` grew forever and
superseded or forgotten facts stayed on disk.

`LocalMemory::prune(retention, now_ms)` deletes recorded messages whose
`occurred_at_ms` is older than `memory.message_retention_days` (default 180)
and facts with status `forgotten` or `superseded` whose `updated_at_ms` (the
time of that change) is older than `memory.forgotten_fact_retention_days`
(default 30). Active facts are never deleted, even past `expires_at_ms`. A
window of 0 turns that half off. Each `DELETE` takes at most 500 rows
(`PRUNE_BATCH`) and runs as its own transaction, so the write lock is held
briefly and turns' writes interleave. The existing FTS delete triggers remove
the index rows. An index on `memory_messages (occurred_at_ms)` keeps each
batch from scanning the table.

`agentos serve` spawns the job when the local backend opens: once at start,
then every 24 hours, off the turn path. Shutdown cancels it, abandoning a
prune between statements. MemoryOS manages its own retention; nothing runs
for that backend.

## Recall quality (2026-11-15 and 2026-11-16)

The memory quality eval (ADR 0050) measured the local backend on 56 queries
and led to these changes, all in `LocalMemory` and the packet renderer. The
per-user scope, legacy rows and per-turn context above are unchanged.

- **CJK and long queries.** `unicode61` keeps a run of CJK characters as one
  token, so a Chinese question matched nothing. Recall also reads the same
  scope with `LIKE` on the character pairs of each CJK run. A query keeps up to
  40 terms after dropping repeats and common English and Indonesian words
  (before: the first 32 words).
- **Ranking.** Score is `bm25 * (1 + 1 / (1 + age in days))`, so a fresh match
  counts up to twice and a week-old one barely changes. A message repeated with
  other case, spacing or punctuation is shown once. Facts are not collapsed by
  text, so a legacy row and a person's own row with the same words stay two rows.
- **Reworded facts.** `remember` compares with the person's active facts of the
  same subject and kind: the same letters and digits is corroboration (nothing
  new stored); word overlap of at least 60% (Jaccard, `SAME_FACT`) but not the
  same supersedes the old fact. Unrelated facts are left alone.
- **Forget everywhere.** `memory_forget` follows the `supersedes` chain from a
  replaced id to the current fact, then in one transaction also forgets the same
  person's other active facts with the same subject at 60% overlap, and deletes
  that person's recorded messages that contain at least 75% of the forgotten
  fact's words other than its subject (at least two such words). Other people's
  rows are never touched. The cascade is skipped for facts under three words,
  where overlap cannot tell the same from similar.
- **Packet structure.** Recalled text is joined onto one line and `<` is shown as
  a single left angle quote, so a stored message cannot add a heading or close
  the `<conversation-memory>` block (also audit finding 6, ADR 0049).

Measured on the local backend, first run to now: recall@5 0.686 to 0.922,
stale-fact rate 0.250 to 0, forgotten facts recalled 2 to 0, packet structure
breaks 18 to 0, leaks 0 throughout. Not changed: paraphrase with no shared
words needs embeddings (MemoryOS), and credentials said in chat are still
recorded and recalled (4 of 4 queries). The MemoryOS path of the eval has not
been run.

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
