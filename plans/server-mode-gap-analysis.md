# Server Mode — Phase 0 Gap Analysis (2026-10-23)

Scope: production-oriented headless **Server Mode** per the server-mode brief.
TUI remains out of scope (removed 2026-10-23).

## What exists and is reused (no rewrite)

- `agentos-runtime::Executor` — model-tool-model loop, cancellation gates,
  event emission, `WaitingForApproval` agent state, restart-safe history tail
  repair (ADR 0013).
- `Agent` SDK facade — `stream_with_cancel` supports detached runs whose
  lifetime the server owns; runs survive client disconnects today.
- `agentos-session::SessionStore` (Memory + SQLite) — sessions, messages,
  run summaries persist durably (ADR 0007). SQLite bootstrap uses idempotent
  DDL + WAL, the pattern the execution store follows.
- `agentos-server` (Phase 3): Axum router, run registry with cancel tokens and
  eviction, sequence-stamped replay buffer + broadcast fanout, SSE with
  `Last-Event-ID` replay, race-free terminal stamping, error envelope with
  stable codes, optional Bearer auth, Prometheus text metrics, graceful
  shutdown. `agentos serve` CLI with loopback default + bearer key.

## Gaps (brief §reference → gap)

| # | Requirement (brief) | Status | Plan |
|---|---|---|---|
| 1 | §8 `/api/v1` base, `/health/live` + `/health/ready` | missing | new router + readiness flag |
| 2 | §9 execution state machine incl. QUEUED / WAITING_PERMISSION / CANCELLING; terminal immutability | missing | execution service + record validation |
| 3 | §10 bounded queue, global concurrency, explicit backpressure | runs spawn unbounded | supervisor: bounded mpsc + semaphore; saturation → 503 + Retry-After |
| 4 | §10 one active execution per session | concurrent runs on one session possible | session serialization; policy **reject 409 session_busy** (documented) |
| 5 | §8.3 Idempotency-Key (principal+operation scoped, body-conflict, replay of original response) | missing | request-hash + unique index, in-DB |
| 6 | §14 durable execution metadata + replayable events + retention + restart recovery | run registry in-memory only | server-local SQLite tables in the session DB + startup recovery sweep |
| 7 | §13 headless permission broker (API decisions, timeout deny, ALLOW_SESSION, audit) | server uses DenyAll; no remote approvals | broker as `ApprovalHandler`; **runtime change**: per-run approval override to correlate approvals with executions |
| 8 | §12 WebSocket secondary transport | missing | `/api/v1/ws`, same event hub |
| 9 | §8.2 session DELETE; dedicated messages endpoint; providers endpoint | missing | trait addition (default-errored), new routes |
| 10 | §15/16 request-ID, HTTP metrics, body limits, timeouts, CORS, protected metrics | axum defaults only | middleware + metrics registry extension |
| 11 | §15/§6 non-loopback bind requires explicit auth + acknowledgment | warning only | refuse startup unless api key + `securityAcknowledgeRemoteBind` |
| 12 | §20 OpenAPI + operational docs | missing | hand-authored spec served at `/api/v1/openapi.json` |

## Decisions (recorded; becomes ADR 0017 context)

- Adapt, don't rewrite: the Phase-3 server is folded in as the transport layer;
  legacy `/v1` routes stay as a compatibility surface over the same services.
- IDs remain UUIDv7 (`ses_run` prefixes in the brief are illustrative); no dual
  id surfaces.
- Queue-saturation policy: HTTP 503 `execution_queue_full` + `Retry-After` —
  nothing is silently dropped or queued past the bound.
- Session-concurrency policy: reject with 409 `session_busy` (explicit, no
  starvation; alternative queued-per-session rejected as partial-write ambiguity
  for the first release).
- Events: a single durable pipeline (sequence → translate → persist → fan out).
  SSE and WS both consume the same hub; late subscribers bootstrap from the
  database. Terminal events are stamped exactly once by the execution service.
- `message.delta` events may be elided by the persistence writer only after the
  bounded queue saturates (lifecycle/terminal events never dropped); clients
  recover full text from the messages endpoint.
- New runtime/SDK surface (additive, transport-neutral): `Executor::run*` gain an
  optional per-run `ApprovalHandler` override; SDK adds `RunOptions` +
  `Agent::stream_with_options`.
- Per-session model selection / distinct per-session working directories are
  rejected (`unsupported_model`, `workspace_mismatch`) — honest limitation of
  the single-configured-agent deployment; revisited when agent factories land.

## Executed in phases 1–6 (see `plans/server-mode-roadmap.md`)
