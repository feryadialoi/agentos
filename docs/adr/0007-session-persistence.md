# ADR 0007 — Session persistence: SQLite-first, best-effort at runtime

## Context

Phase 2 requires sessions that survive process restarts, with a storage
abstraction that can later add PostgreSQL, and clear semantics for what a
storage failure means mid-run.

## Decision

- New `agentos-session` crate defines `SessionStore` (create/list/get
  sessions, append/load messages, record/list runs) with two backends:
  `MemoryStore` (tests) and `SqliteSessionStore` (durable default, WAL,
  embedded migrations, bootstraps its parent directory).
- IDs are durable: `SessionId`/`RunId` are UUIDv7; messages are addressed by
  `(session_id, seq)` so resume ordering is explicit.
- The executor treats persistence as **best-effort**: message persist and
  run-record failures are logged (`tracing::error`) and the run continues;
  backend failure can never corrupt the model-visible conversation.
  Resume (`run_in_session`) is different: *loading* a session is a hard
  failure, because continuing without history would silently change
  semantics (ADR-consistent with "avoid blindly replaying side effects").
- Amendment: an assistant message carrying tool uses and a tool-results
  message are not best-effort. Their append is retried (3 attempts, short
  backoff) and a final failure fails the run. A lost row breaks tool
  pairing in the stored history, and resume (`resume_safe_tail`) would
  then drop every message after the hole without notice. Other messages
  and run records stay best-effort.
- Storage is separated from transient execution state; only conversation
  messages and terminal run summaries persist, not mid-run state machine
  positions.

## Consequences

- Process restart + `run --session <id>` replays full history into the next
  model request (validated by tests including a open→close→reopen cycle).
- Backend swap (PostgreSQL later) is a new `SessionStore` implementation.
- API keys/credentials never enter session records (they live only in env).

## Revisit criteria

If write frequency (one insert per message) matters at scale, add batching
or defer tool-result persistence to turn end; also consider persisting an
`updated_at` watermark index for pagination in the server (Phase 3).
