# AgentOS Server — Operational Runbook (v0.5)

Grounded in `crates/agentos-server/src/config.rs`, `routes.rs`, `supervisor.rs`,
`broker.rs`, `sse.rs` and `docs/guides/server.md`. Companion docs:
[failure-modes.md](failure-modes.md), [retry-matrix.md](retry-matrix.md),
[audit.md](audit.md), the [threat model](../security/threat-model.md).

## 1. Starting the server

```bash
agentos serve                                   # loopback:4096, JSONC [server] section
agentos serve --host 127.0.0.1 --port 4096
agentos serve --config ./agentos.jsonc          # pins the config source
agentos serve --api-key $SECRET                 # bearer token (env AGENTOS_API_KEY also read)
agentos serve --acknowledge-remote-bind         # required to bind non-loopback
```

Safe defaults: `127.0.0.1:4096`, no API key (fine for local dev; every
authenticated endpoint then runs as the `local` principal), metrics
protected, CORS empty (= same-origin only).

Remote-bind acknowledgment gate (`config.rs::validate`, startup-fatal,
never a runtime warning):

| Bind | api_key set | ack set | Result |
|---|---|---|---|
| loopback | any | any | ✅ starts |
| non-loopback | no | no | ❌ `RemoteWithoutAuth` |
| non-loopback | yes | no | ❌ `RemoteWithoutAcknowledgment` |
| non-loopback | yes | yes (`securityAcknowledgeRemoteBind: true` or `--acknowledge-remote-bind`) | ✅ starts |

Config discovery: CLI flags > `AGENTOS_*` env > project `agentos.jsonc`
> `~/.config/agentos/agentos.jsonc` > defaults; `--config` pins the source.
The server requires `[sessions]` enabled (durable SQLite); startup fails
otherwise.

## 2. Health and readiness

| Endpoint | Auth | Semantics |
|---|---|---|
| `GET /health/live` | public | liveness: the process can answer HTTP |
| `GET /health/ready` | public | readiness = accepting execution work. During shutdown returns **503** with `{"status":"shutting_down"}`; returns **503** with `{"status":"session_store_unavailable"}` when the session store does not answer within 2 s. An unreachable model provider does **not** flip readiness (ADR 0017 / brief §8.1) |
| `GET /health` (legacy `/v1`) | bearer | `{"status":"ok","version":…}` |

Shutdown ready-flip: `Supervisor::shutdown` first sets the `accepting` flag
false; `/health/ready` consults it, so load balancers drain before submissions
start failing with `503 shutting_down`.

## 3. Diagnosing STUCK executions

Metrics (`GET /api/v1/metrics`, Prometheus text; protected by default, all
label-free — ids never appear):

- `agentos_executions_active` — gauge, executions in flight.
- `agentos_executions_queued` — gauge, executions waiting for a concurrency slot.
- `agentos_execution_duration_millis_sum` / `_count` — average run wall time.
- `agentos_provider_requests_total` / `agentos_provider_errors_total` — provider pressure.
- `agentos_tool_duration_millis_sum` / `_count` — average tool wall time.
- `agentos_event_subscribers_active`, `agentos_ws_connections_active`.

Symptom walk-through:

1. `executions_active` high but no output → look at the execution's events:
   `GET /api/v1/executions/{id}/events` (replay from `Last-Event-ID: <seq>`,
   see §4). A last frame of `permission.requested` without `permission.decided`
   means a run is waiting on a human. By default it waits until someone answers
   (the run gives its slot back meanwhile); with `permissions.timeoutSeconds` set
   it is auto-**denied** after that long.
2. `tool.started` without `tool.completed` → hung tool. The executor races tool
   execution on its timeout (test: `tool_timeout_produces_error_result_and_completes_run`)
   and tool cancellation works mid-flight (`shell_respects_cancellation`,
   `cancellation_during_tool_execution`).
3. Provider latency: `provider_requests_total` growing with near-flat
   `executions_completed` points upstream; the runtime also guards a silent
   stream (`idle_deadline_fires_on_silent_stream` for the idle-deadline wrapper).
   See §5 for provider error classes.
4. A viewer stuck at the busy overlay: an execution that finished locally but
   shows RUNNING from another connection — poll
   `GET /api/v1/executions/{id}`; it resolves live registry first (fresh state),
   then the durable row.

What a forever-RUNNING row means: server rows never stay RUNNING past process
death — every startup calls `persist::recover_interrupted`, which flips
non-terminal rows to `failed` with error class `interrupted_by_restart` (test:
`events_survive_restart_and_recover_in_flight`). If a row is stuck RUNNING
while the process is alive, the pump is wedged — see §5/§8; a restart recovers
it to `failed(interrupted_by_restart)`.

## 4. Event inspection

- **SSE**: `GET /api/v1/executions/{id}/events` with `Last-Event-ID: <seq>` —
  replays durable rows after that sequence, then tails live (subscribe-before-
  snapshot; tested by `sse_replays_with_last_event_id_cursor`). Terminal event
  is always durably present, so post-restart replay closes cleanly. Ends with
  the `closed` sentinel unless a DB-error `error` frame was delivered (§8).
- **REST**: `GET /api/v1/executions/{id}` for status/error/usage; event metadata
  lives in the SSE/WS stream only.
- **WebSocket**: `/api/v1/ws`, frame `execution.subscribe {executionId, lastSeq}`
  → `subscribed{fromSeq}` + replayed `execution.event` frames. Hub subscription
  happens before replay (no window gap;
  `websocket_subscribe_while_streaming_covers_durable_log_without_gaps`).
- Every HTTP response carries `x-request-id` (echoed or minted UUIDv7);
  tracing spans correlate request/session/execution ids.

## 5. Investigating provider failures

- Counter: `agentos_provider_errors_total`.
- Typed failure classes surface on the execution record and map to API codes
  (`routes.rs::execution_error_payload`): `provider.protocol_error` (unusable
  gateway/response; retryable), `execution.max_turns_exceeded` (only with a configured
  `agent.max_turns`), `execution.stuck` (the same call with the same result 26 times in a row),
  `execution.context_overflow` (not retryable — shorten input),
  `execution.max_output_tokens`, `service.internal_error`, and
  `service.interrupted_by_restart`. The raw diagnostic is preserved as `detail`;
  clients get outcome-shaped messages, not internal prefix chains.
- Test anchors: `provider_error_stream_item_maps_to_typed_error`,
  `provider_establishment_failure_maps_to_typed_error`,
  `stream_ending_without_terminal_event_is_internal_and_fails_run`,
  `malformed_tool_args_on_valid_stream_fail_as_protocol_error`,
  `mid_document_corruption_fails_instead_of_fabricating` (truncated tool args
  repair emits a warning and is never silently dispatched as fabricated JSON —
  mid-document corruption fails outright).
- **Retry semantics** (see [retry-matrix.md](retry-matrix.md) for the full
  policy): `RetryingProvider` retries *stream establishment only* (connection
  errors, `RateLimited` with `Retry-After`, overload) — bounded attempts,
  exponential backoff with jitter, capped by `max_delay` (60 s default);
  non-retryable errors (e.g. invalid request) fail through. Nothing is retried
  after side effects have happened; the executor never auto-resubmits a run.

## 6. Execution history + idempotency replay

- History: `GET /api/v1/sessions/{id}/messages`; execution summaries persist in
  the shared SQLite file (WAL) next to sessions/events/permissions/audit.
- `POST /api/v1/sessions/{id}/executions` with an `Idempotency-Key` header:
  the server stores principal + key + a full SHA-256 fingerprint of the
  canonical request body (pinned by `body_fingerprint_is_full_sha256_hex`).
  Same key + same body → original execution replayed (status as its current
  record, `idempotency_key_replays_original_execution`); same key + different
  body → `409 idempotency_conflict`.
- Idempotency with no client key: a legacy `POST /v1/.../runs` computes an
  internal body hash but the replay contract depends on the client key for the
  new API.
- **Irreversibility / NoSuchKey semantics**: if the referenced session was
  deleted or pruned, replay returns `404 idempotency_missing` ("the idempotency
  key is known but the original execution is gone"). It is *not* a new
  execution: a caller who still needs to run the work must send a NEW key. Do
  not treat `idempotency_missing` as "nothing ever happened".

## 7. Permission decisions

- List: `GET /api/v1/executions/{id}/permissions` (rows incl. state:
  pending / allowed_once / allowed_session / denied / timeout / canceled).
- Decide: `POST /api/v1/executions/{id}/permissions/{permission_id}/decision`
  with `{"decision":"allow_once"|"allow_session"|"deny"}`. Semantics
  (broker.rs):
  - **Atomic single-use**: the decision grip is registered before the request
    becomes visible, so a fast client never races registration.
  - **Idempotent replay**: same recorded decision → same outcome; different
    decision on a decided request → `409 decision_conflict`; deciding an
    expired/timeout/canceled/already-resolved request → `409 permission_expired`.
  - **Expiry**: unanswered requests wait for an answer by default; with
    `permissions.timeoutSeconds` set they auto-deny after it
    (`permission_timeout_denies_and_releases_the_run`; no implicit auto-approval).
  - **allow_session** seeds an in-memory per-session cache keyed on
    (session, tool, canonical args) consulted before a new pending request is
    even created; session deletion clears it (`delete_session` clears the
    broker cache). The cache is NOT durable — restart re-asks.
  - All outcomes are written to the audit log (`store.audit("permission", …)`).
  - Structured logs: `agentos serve --log-format json` (or `AGENTOS_LOG_FORMAT=json`)
    emits machine-parseable JSON events; default and other subcommands stay pretty.
    Level via `RUST_LOG` (falls back to `warn`).
- Cancellation beats any pending approval: a cancel during the approval wait
  resolves it and finishes the run
  (`cancel_during_approval_wait_resolves_denial_and_finishes_run`).

## 8. Persistence failures

- Single SQLite file, WAL, busy-timeout 5 s, one shared pool + process-global
  write lock (no cross-pool writer races; ADR 0017).
- Terminal row update + terminal event are written in ONE transaction
  (`finish_and_emit`; test `finish_and_emit_stamps_row_and_terminal_event_together`)
  — a crash between row and event cannot leave a durable record without its
  terminal event.
- **Corrupt/unavailable store during streaming**: SSE and WS replay bootstrap
  errors are surfaced, never swallowed as "empty history":
  SSE delivers an `error` frame with `"code":"event_store_error"` and the stream
  ends WITHOUT the `closed` sentinel (so clients distinguish clean end from
  broken replay); WS sends an error frame and closes the scope. Proven by
  DROP TABLE corruption injection: `sse_replay_db_error_surfaces_error_event`,
  `websocket_replay_db_error_surfaces_error_frame`. Client action: reconnect and
  retry the replay.
- Corrupt catalog on startup: the server requires sessions and fails during
  initialization rather than serving half a store. WAL lets ordinary crashes
  recover on reopen; raw disk corruption of the SQLite file is not repaired —
  restore from the file-level backup and accept the downtime.
- Retention: durable *events* older than `events.retentionHours` (default 24)
  are pruned (test `retention_prunes_replayable_events`). Execution rows,
  permission requests and audit rows are not yet pruned by a sweep (open item
  in `plans/v0.5-reliability-progress.md`).

## 9. Interrupted executions (`interrupted_by_restart`)

- Startup recovery flips non-terminal execution rows to
  `failed` / error class `interrupted_by_restart` / API code
  `service.interrupted_by_restart` (retryable hint **true**).
- With `server.execution.resume_after_restart` on, API runs and Discord turns go on instead
  (ADR 0055). A run that ends here all the same has the reason in the log:
  `this run does not go on`, with `why`.
- Otherwise: **no resume, no repeat**. A succeeded-but-unrecorded tool side effect is not undone, and
  nothing restarts the run automatically. Re-driving the work is a caller
  decision — new execution, ideally under an idempotency key if the
  AgentOS-internal record should stay unique.
- Messages, completed history, and events from before the crash survive.

## 10. Queue saturation and shutdown

- Queue: bounded mpsc (`execution.maxQueuedRuns`, default 32, clamped ≥ 1).
  A saturated queue answers `503 execution_queue_full` + `Retry-After: 1`
  (`queue_saturation_answers_503_with_retry_after`); nothing is queued silently.
  If a durable `execution.queued` row was stamped before enqueue and the push
  fails, `rollback_queue_full` stamps that row terminal
  `failed(queue_full)` so replay never sees a ghost row
  (`queue_full_rollback_stamps_terminal_failed_log`).
- One active execution per session → `409 session_busy` on a second concurrent
  submit (`one_active_execution_per_session_is_enforced`).

Safe shutdown (SIGTERM/SIGINT → `shutdown_signal` → `Supervisor::shutdown`):

1. Readiness flips to false (`/health/ready` → 503); new submissions refused
   with `503 shutting_down` (`shutdown_refuses_new_work`).
2. Queued jobs drain the dispatcher and become `cancelled` with reason
   `shutdown`.
3. Active runs get `execution.shutdown_grace_seconds` (default 30 s) to finish.
4. Whatever is still active after the grace is cancel-token aborted, then
   terminal-stamped (`cancelled`) with a further ~5 s settle window.

Runs that go on after the restart (ADR 0055) are not stamped. Queued ones stay
`queued`, active ones finish the step they are in, and event streams end without
`closed`.
- A pump panic is witnessed: the run converges to terminal `failed(internally)`
  with the panic message recorded and the session freed
  (`pump_panic_witness_converges_to_terminal_failed`,
  `provider_panic_still_terminates_the_execution`).

## 11. Configuration cheat-sheet

Defaults live in `config.rs`; JSONC `[server]` overlay validated by
`ServerSettings::from_config_section`; CLI flags always win.

| Key (JSONC) | Default | Clamp/min | Notes |
|---|---|---|---|
| `server.host` | `127.0.0.1` | — | non-loopback needs key + ack (§1) |
| `server.port` | `4096` | — | |
| `server.api_key` | none | — | env `AGENTOS_API_KEY`; none = local unauthenticated dev |
| `server.securityAcknowledgeRemoteBind` | `false` | — | required for non-loopback |
| `server.metricsPublic` | `false` | — | protected metrics otherwise |
| `server.corsOrigins` | `[]` | — | empty = same-origin only |
| `server.bodyLimitBytes` | 1 MiB | **1 KiB .. 64 MiB** | (`zero_limits_clamp_to_usable_minimums`, `oversized_body_limit_clamps_to_sane_maximum`) |
| `server.requestTimeoutSeconds` | 30 | ≥ 1 | JSON APIs only; SSE/WS exempt; miss → `408 request_timeout` |
| `server.execution.maxConcurrentRuns` | 4 | ≥ 1 | global semaphore |
| `server.execution.maxQueuedRuns` | 32 | ≥ 1 | full → `503 execution_queue_full` |
| `server.execution.shutdown_grace_seconds` | 30 | ≥ 1 | active runs on shutdown |
| `server.events.retentionHours` | 24 | — | event rows only; `0` prunes up to the sweep |
| `server.events.subscriberBufferSize` | 512 | ≥ 16 | live channel per execution |
| `server.events.heartbeatSeconds` | 15 | ≥ 1 | SSE keep-alive + WS ping interval (dead peer at 2×) |
| `server.permissions.timeoutSeconds` | unset (waits) | ≥ 1 | unanswered approval ⇒ deny |

## 12. Metrics reference

Counters: `agentos_runs_started/completed/failed/cancelled_total`,
`agentos_tool_calls_total`, `agentos_tool_errors_total`,
`agentos_permission_denials_total`, `agentos_approvals_requested_total`,
`agentos_context_compactions_total`, `agentos_provider_requests_total`,
`agentos_provider_errors_total`, `agentos_tool_duration_millis_sum/_count`,
`agentos_execution_duration_millis_sum/_count`, `agentos_http_requests_total`,
`agentos_http_request_duration_seconds_sum/_count`,
`agentos_http_client_errors_total`, `agentos_http_server_errors_total`,
`agentos_executions_queued_total`, `agentos_executions_completed_total`,
`agentos_executions_failed_total`, `agentos_executions_cancelled_total`,
`agentos_event_persist_dropped_total` (delta elision under persistence
saturation), `agentos_event_delivery_failures_total`.
Gauges: `agentos_executions_active`, `agentos_executions_queued`,
`agentos_event_subscribers_active`, `agentos_ws_connections_active`.
