# ADR 0017 — Server Mode: supervised executions, durable events, headless permission broker

Date: 2026-10-23 — Status: Accepted

## Context

AgentOS graduates from the Phase-3 control surface (thin Axum layer, in-memory
run registry) to a production-oriented headless server mode: multiple clients
(CLI, web, IDE, external orchestrators) using one long-running runtime, with
executions owned by the server rather than by client connections. The brief
demands a `/api/v1` contract, an explicit execution state machine, bounded
backpressure, durable replayable events, headless permission handling,
WebSocket as a secondary transport, and determinism at startup/shutdown.

## Decision

### One execution plane, bindable to many transports

The server crate keeps the SDK as its only engine access; no second agent-loop
implementation exists. transports (SSE, WebSocket) and the legacy surface are
views over the durable event pipeline.

### The supervisor owns runs

`Supervisor.submit` is the single submission point: idempotency lookup →
one-active-execution-per-session check → durable insert (`queued`) → bounded
queue push (`try_send`; saturated → `503 execution_queue_full` + `Retry-After`,
which is the explicit backpressure contract). A dispatcher dequeues jobs, waits
on a `max_concurrent_runs` semaphore and spawns a pump. Pumps drive the existing
`Executor` through `Agent::stream_with_options`, translate events, persist them
(inline-writer with a documented elision class: `message.delta` only), fan them
out live, and stamp exactly one terminal event derived from the run outcome.
Explicit cancellation is token-propagated (`CANCELLING` overlay, terminal on
unwind).

### Durability in the session SQLite file

Execution rows, replayable (schema-versioned) events, permission requests and
audit records live in the SAME SQLite file as the sessions — reusing the
existing store's file conventions (idempotent DDL, WAL, busy-timeout) and one
SHARED connection pool (the session store exposes its pool via a trait
accessor). This avoids cross-pool writer races entirely; a process-global
write lock keeps multi-statement work short. Restart recovery marks in-flight
executions `failed/interrupted_by_restart`; nothing silently resumes or
re-runs side-effecting tools (no durable checkpoints in this release).

### Headless permission broker

The runtime gains a per-run `ApprovalHandler` override (`RunOptions.approval`,
additive). The server installs a scoped broker wrapper carrying
execution/session identity: `ask` becomes a durable pending permission with a
stable id, `permission.requested` events, `waiting_permission` status, and a
decision API (`allow_once | allow_session | deny`); timeout and cancellation
default to DENY; decisions are atomic + idempotent; session-scoped allows are
cached per (session, tool, args) and audited.

### Contracts

- ids stay UUIDv7; the brief's `ses_`/`exe_` prefixes are illustrative.
- timestamps stay epoch milliseconds (consistent with the existing surface).
- legacy `/v1` routes remain with their old names/shapes (documented as
  deprecated); new `/api/v1` uses camelCase JSON contracts per the brief's
  examples. OpenAPI 3.1 is hand-authored, served at `/api/v1/openapi.json`,
  and guard-tested against protocol-critical paths.
- WS protocol is versioned (`hello` frames); a saturated outbound queue
  closes the connection and clients replay from their own cursor.

### Security posture at startup

Non-loopback binds require BOTH a configured api key AND an explicit
`security_acknowledge_remote_bind` acknowledgment — a startup error otherwise,
never a warning. Metrics are protected by default (public is opt-in).
CORS is a same-origin default; browser-origin WebSocket connects require an
allow-list entry.

## Alternatives rejected

- Per-session agent/model rebuilding (needs factory plumbing; model mismatch
  is honestly rejected today; revisit with agent factories).
- A separate executions DB file (multiplies writer races on a single node).
- Durable in-flight checkpoints + resumable runs (big runtime surface; the
  executor's repair semantics cover the crash-tail case only, ADR 0013).
- utoipa-generated docs (the hand-authored contract is complete, served, and
  guarded; utoipa derive churn on every DTO change without saving the
  documented semantics).

## Consequences / known limitations

- One active execution per session is a REJECT policy (409 `session_busy`), not
  a queue; documented in the API contract.
- No execution-resume across restarts; recovery is explicit-failure.
- Single shared-token principal model; remote multi-user needs a real
  ownership model (not claimed here).
- Delta events may be elided by the writer only at saturation; live SSE/WS
  windows and the message history recovery make that observable-safe.

## Revisit criteria

Agent factories land → per-session model/workspace selection. Multi-node or
PostgreSQL deployments → separate durable store adapter, no process-global
locks. In-flight resumability requires durable, replay-safe tool semantics —
revisit after the multi-agent isolation work proves out worktree checkpointing.
