# Server Mode Roadmap

Status vocabulary: `NOT_STARTED` / `IN_PROGRESS` / `BLOCKED` / `COMPLETED`.
A milestone is `COMPLETED` only when its acceptance checks have been run
(fmt, clippy `-D warnings`, workspace tests, plus the milestone list below).

## Phase 0 — Repository audit — COMPLETED

- [x] Audit modules: runtime loop, SDK facade, session store, permission
      engine, provider registry, JSONC config, legacy server + CLI serve
- [x] Gap analysis against the server-mode brief
      (`plans/server-mode-gap-analysis.md`)
- [x] No rewrites planned for working systems

## Phase 1 — Server foundation — COMPLETED

- [x] `ServerSettings` (host/port/auth/cors/execution/events/permissions/
      metrics/security acknowledgment) validated at startup; JSONC schema
      regenerated
- [x] Router: `/api/v1` namespace + `/health/live` + `/health/ready`;
      legacy `/v1` compatibility surface over the same handlers
- [x] Auth middleware (all API paths), request-id middleware, body limit,
      timeouts (skipping SSE/WS), explicit CORS
- [x] Non-loopback bind refused without api key + `securityAcknowledgeRemoteBind`
- [x] Graceful shutdown: readiness false → refuse work → grace period → cancel
      remaining → flush → exit
- [x] CLI `agentos serve` gains settings plumbing + remote-bind ack flag

## Phase 2 — Sessions and executions — COMPLETED

- [x] Execution state machine (queued/running/waiting_permission/cancelling/
      completed/failed/cancelled; terminal immutable, validated transitions)
- [x] Supervisor: bounded queue, semaphore concurrency, one-active-per-session
      (reject policy), backpressure 503, shutdown coordination
- [x] Idempotency-Key handling (principal+operation scoped, body-hash conflict,
      original response replay)
- [x] Durable execution store (SQLite, same DB as sessions): executions,
      execution_events, permission_requests, audit log
- [x] Restart recovery sweep: in-flight executions → failed(interrupted);
      completed history served from the store
- [x] Session endpoints: create/list/detail/messages/delete; executions:
      start (202 + Location), get, cancel; providers endpoint
- [x] Cancel is explicit: cancel endpoint + CANCELLING semantics + reason

## Phase 3 — Event streaming — COMPLETED

- [x] Typed `ExecutionEvent` envelopes (schema version, stable names,
      monotonic per-execution seq)
- [x] Single durable event pipeline: translate → persist → hub fan out
- [x] SSE: DB bootstrap + live tail (subscribe-first, seq dedupe),
      `Last-Event-ID` reconnection, heartbeats, bounded subscriber buffers
- [x] Terminal event uniqueness; no gaps on reconnect
- [x] Retention sweep (retentionHours) + bounded persistence writer with
      explicit drop policy for delta-class events only

## Phase 4 — Permission broker — COMPLETED

- [x] Runtime + SDK: per-run `ApprovalHandler` override (`RunOptions`)
- [x] Broker: request lifecycle, stable ids, `ALLOW_ONCE/ALLOW_SESSION/DENY`,
      timeout → default deny, expired decisions rejected, atomic + idempotent
      decision handling
- [x] Execution status `waiting_permission` with restore to running
- [x] Permission decision API under `/api/v1/executions/{id}/permissions*`
- [x] Audit records for security-relevant decisions (incl. session-cache use)

## Phase 5 — WebSocket + client integration — COMPLETED

- [x] `/api/v1/ws`: auth before subscribe, typed protocol, subscribe to
      executions (seq cursor), permission decisions, ping/pong
- [x] Bounded outbound queue with defined saturation policy; same event hub

## Phase 6 — Production hardening — COMPLETED

- [x] Metrics: http counters + duration, executions by terminal state + active
      + queued gauges, tool/provider counters, subscriber + delivery-failure
      counters; low-cardinality labels only
- [x] OpenAPI spec served at `/api/v1/openapi.json` (+ SSE event catalog, WS
      message catalog in docs)
- [x] Docs: README server section, architecture overview, guide
      `docs/guides/server.md`, ADR 0017, progress log entry
- [x] Known limitations documented explicitly (no resume of in-flight runs,
      single-principal auth, single agent/deployment model, delta-elision)
