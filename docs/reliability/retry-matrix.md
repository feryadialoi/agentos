# Retry & Idempotency Matrix — AgentOS v0.5

The documented retry/idempotency policy, grounded in
`agentos-provider/src/retry.rs`, `agentos-runtime/src/executor.rs`,
`agentos-server/src/supervisor.rs`, `broker.rs` and `routes.rs`.

## Operating principle

Retries are applied **at establishment boundaries only** — points where a
failure is known to be pre-side-effect. There is no blanket "retry the run"
loop anywhere in the system, and the executor never auto-re-invokes after a
failed turn of the caller's behalf. What *is* automatic is bounded, and what
exceeds it is surfaced to the caller with a `retryable` hint so a human or
client decides.

## Per-operation matrix

| Operation | Retries by default | What is retried | Not retried (and why) | Client replay contract |
|---|---|---|---|---|
| **Provider stream establishment** (e.g. open the model stream) | Yes | Connection errors, `RateLimited` (with provider `Retry-After` honored), overload/`5xx` retryables. Bounded: `max_attempts` 5 total, backoff 500 ms × 2^n, jitter ±20%, delay cap 60 s (`RetryPolicy::default`) | Non-retryable request errors (invalid request/malformed body). Retrying them can never succeed and hides the defect | Clients see the classified terminal error; `retryable: true` in the execution payload means "safe to re-run the whole execution" |
| **Mid-stream provider failures** | Yes, in the executor | A stream that dies before its terminal event (transport drop, SSE truncation, early end, rate limit or overload sent as a stream item) re-requests the same turn. No assistant message exists yet for that turn, so the replay is faithful. Bounded: `midstream_retry_attempts` 4 re-requests (`ExecutionConfig::default`), backoff 500 ms × 2^n capped at 8 s. The executor never retries an establishment failure itself: `RetryingProvider` already did, so one 429 costs at most 5 requests | Request-shape and auth errors. With retries disabled or exhausted the failure is typed (`provider_error_stream_item_maps_to_typed_error`, `stream_ending_without_terminal_event_is_internal_and_fails_run`) | Execution `error.code = provider.protocol_error`, `retryable: true` → re-run under a NEW idempotency key |
| **Read-only tools** (read_file, grep, glob, git_status, list_files) | No | — | All read-only: failure return values go back to the model as `is_error` tool results and the model may naturally re-issue the call; the *system* never hides the failure | Per-run: safe to re-call |
| **Mutating tools** (write_file, edit_file, git_commit, shell, MCP tools) | No | — | **Never retried after execution**, even on ambiguous failure: the system cannot distinguish "applied" from "not applied" once a side effect may exist. File writes use temp + fsync + rename within the workspace; retries of a *failed-before-effect* tool call are the model's choice in a later turn | See the honesty statement below |
| **Session create** (`POST /api/v1/sessions`) | No | — | Idempotent-by-accident only: duplicate bodies create duplicate sessions. Nothing dangerous is double-executed (row insertion is idempotent-keyed by nothing; a repeated create yields two sessions) | Clients wanting dedupe use their own naming + `list` |
| **Execution submit** (`POST /api/v1/sessions/{id}/executions`) | No, but idempotent | Server-side replay: same `Idempotency-Key` + same body (SHA-256 fingerprint of the canonical typed request; test `body_fingerprint_is_full_sha256_hex`) replays the original execution instead of enqueuing a new one. Same key + different body → `409 idempotency_conflict` | Retried submission of an *active* session → `409 session_busy` (one active execution per session; not retried, the client polls) | Replay returns the current status; if the original execution was deleted/pruned → `404 idempotency_missing` (NOT a fresh run — send a new key to proceed) |
| **Cancellation** (`POST /api/v1/executions/{id}/cancel`) | No | — | Already-terminal executions refuse: `409 already_terminal`. Cancel itself is safe to repeat but the server surfaces the refusal rather than silently accepting | Idempotent observationally: repeat cancels against a terminal state return the conflict |
| **Permission decision** (`POST …/permissions/{id}/decision`) | No; **replay-safe** | Re-POSTing the *same* decision that was recorded returns the same outcome (atomic, single-use grip + durable row; test `permission_decision_is_atomic_and_expired_requests_fail`) | A *different* decision after a recorded one → `409 decision_conflict`. Deciding an expired/timed-out/canceled request → `409 permission_expired`. Unknown permission → `404 permission_not_found` | clients may safely repeat decide on network error; the server answers either the recorded outcome or a conflict |

## Retryability semantics (`retryable` classes)

From `routes.rs::execution_error_payload`:

| Error class | HTTP code | retryable |
|---|---|---|
| `provider` (protocol error) | `provider.protocol_error` | true |
| `max_turns` | `execution.max_turns_exceeded` | true |
| `stuck` (the same call again and again) | `execution.stuck` | false |
| `max_output_tokens` | `execution.max_output_tokens` | true |
| `internal` | `service.internal_error` | true |
| `interrupted_by_restart` | `service.interrupted_by_restart` | true |
| `context_overflow` | `execution.context_overflow` | false — shorten the input |
| `cancelled` | `execution.cancelled` | false |

Note: "retryable" means *the caller may safely re-run the whole execution*; it
never means AgentOS will do it for them.

## At-least-once vs side-effect honesty

AgentOS's durability guarantees are **at-least-once for internal records, and
honest about external effects**:

1. **Idempotency keys de-duplicate AgentOS's own records** — the execution row,
   its event log, its permission rows and its audit entries belong to one
   execution identity. Presenting the same key + body never creates a second
   such record set.
2. **Idempotency keys cannot undo external side effects.** If a prior attempt
   mutated a file, committed a git change, ran a shell command, or caused an
   MCP server to act, a *replayed* execution does not roll any of that back,
   and — if the persisted execution was pruned (`idempotency_missing`) — a new
   key means a genuinely new execution that may repeat the work. AgentOS makes
   no exactly-once claim across its boundary.
3. **Restart recovery is no-resume, no-repeat**: in-flight rows become
   `failed(interrupted_by_restart)`. The system does not guess whether the
   in-flight tool's side effect happened; it records the interruption and lets
   the operator re-drive deliberately.
4. **Mutating tool calls are never re-executed by the system** to chase
   a "success" — ambiguity is surfaced as an error result the model and the
   permission layer can reason about.
5. Retention pruning removes *event rows* only (default 24 h) today; execution
   and audit rows are unpruned (open item), so the `idempotency_missing` path
   is currently reachable primarily via session deletion, not retention.
