# ADR 0038: Gateway outbound queue

Date: 2026-11-08
Status: Accepted

## Context

Gateway notifications (workflow attention cards, tool-permission cards, MCP
sign-in notices) were sent inline with `MessageAdapter::send`. A failure was
logged and the message was gone: a Discord 5xx burst, a rate limit or a server
restart between the event and the send lost the notice with no trace an
operator could see. Discord's 429 response was flattened into a
`Delivery(String)` error, so a caller could only honor its `retry_after` by
parsing text. Chat answers had a small inline retry (three attempts) and a
`gateway_deliveries` reservation for idempotency, but a chunk that exhausted
its retries also disappeared.

## Decision

**A durable outbound queue in the execution store.** Table `gateway_outbox`
(same SQLite file and `CREATE TABLE IF NOT EXISTS` pattern as the other gateway
tables) holds one row per message: id, created time, kind (`attention`,
`permission`, `mcp_auth`, `chat_chunk`), severity, channel and thread ids, the
provider-neutral `OutboundMessage` as JSON, state (`pending`, `sending`,
`delivered`, `dead`), attempts, next attempt time, last error, delivered time
and the provider message id.

**Enqueue instead of send** for attention cards (`run_notifier`), permission
cards (`send_permission_notices`) and MCP sign-in notices. Permission cards do
not need the provider message id back: a click updates the card through the
interaction response, never through a stored id, so no path had to stay
synchronous. Interaction responses and chat answer chunks stay direct sends
(the user is waiting and chunk order matters). A chat chunk that exhausts its
inline retries is recorded as a `dead` row, together with the chunks after it
that were never sent, so the loss shows up on the dashboard.

**One worker per gateway**, spawned with it, drains due `pending` rows in due
order: claim (`pending` to `sending`, attempts + 1), send through the
`MessageAdapter`, then `delivered`, or on failure back to `pending` with
exponential backoff (base 2 s, factor 2, cap 5 min, up to 10% jitter). A rate
limit reschedules on exactly the platform's `retry_after`. The sixth failed
attempt, or any permanent rejection, marks the row `dead`. Enqueue wakes the
worker through a `Notify`; it otherwise sleeps until the next row is due, at
most a 15 s poll interval.

**Structured errors.** `GatewayError::RateLimited { retry_after }` carries the
wait (Discord body `retry_after`, else the `Retry-After` header).
`GatewayError::Rejected { status, detail }` marks a 4xx other than 429 as
permanent. 5xx and transport errors stay `Delivery` (transient).

**Recovery and retention.** Both store open paths turn `sending` rows back into
`pending`. The hourly retention sweep prunes `delivered` rows older than the
event retention window; `dead` rows stay until an operator deletes them.

**Operator surface.** `GET /api/v1/gateway/deliveries?state=&limit=&before=`
(newest first, counts per state), `POST /api/v1/gateway/deliveries/{id}/retry`
(dead to pending, attempts reset, 409 otherwise) and
`DELETE /api/v1/gateway/deliveries/{id}` (dead rows only, 409 otherwise), all
behind bearer auth with the `ApiError` envelope. Agent Studio shows them at
`/gateway/deliveries`.

## Consequences

- Delivery is at least once. If the process stops after Discord accepted a
  message but before the row is marked `delivered`, the row is `pending` again
  after restart and the message posts twice. Discord has no idempotency key for
  message creation, so exactly once is not available at this layer.
- Notifications survive restarts and transient outages instead of being lost,
  and operators can see and act on what failed.
- Queued messages arrive slightly later than an inline send (one worker pass),
  and the worker sends one row at a time. A row in backoff does not block rows
  behind it.
- A 401 or 403 (for example a revoked bot token) sends every queued message
  straight to `dead`. That is intended: retrying cannot fix configuration, and
  the dead rows can be retried once it is fixed.
- A retried chat chunk goes through the message adapter, so it renders as a
  gateway card rather than plain chat text, and it no longer arrives in order
  with the rest of its answer.
- The Discord REST layer keeps its own short 5xx retry (three tries, 500 ms)
  inside each outbox attempt.

## Quiet hours (addendum, v0.13 Phase 4)

Quiet hours reuse this queue rather than adding a second store, so held
messages show on the same dashboard and the digest gets the same retries.

- **Config.** `server.gateway.discord.quiet_hours = { start, end, utc_offset }`
  (`HH:MM`, `HH:MM`, `+HH:MM`/`-HH:MM`, default `+00:00`). A fixed offset, no
  time zone crate: daylight saving is the operator's job. `start > end` wraps
  midnight; start is inclusive, end exclusive. Bad values fail the config load.
- **Classification** (`quiet_hours::routing`, one function with a test table).
  Immediate: `permission` and `mcp_auth` (they answer a user action), chat
  chunks, approval requests (`ApprovalNotice`) and workflow failures
  (severity `Failure`). Held: every other `attention` notice, which today is
  workflow completions and gate failures.
- **States.** Two new row states: `held` (stored instead of `pending` while
  the window is open; never claimed by the worker) and `digested` (folded into
  a digest). A new nullable column `digest_id` links a digested row to its
  digest row; existing tables gain it through a guarded `ALTER TABLE` on open.
  The deliveries API counts and filters both states. Digested rows age out with
  delivered rows; held rows are never pruned.
- **Release.** Every worker pass, when the window is closed, all held rows are
  grouped per channel and turned into "Overnight digest" messages (one line
  per notice: title with the workflow id, local time, first line of the body),
  split at 25 fields and a 5000-character budget per message. In one
  transaction the digests are inserted as `pending` rows (kind `digest`) and
  the held rows marked `digested`. Because the check runs on every pass and the
  worker's first pass runs at startup, a server that was down when the window
  closed sends the digest on its next start. While a window is open the worker
  sleeps no longer than until it closes. Rows held under a configuration that
  later drops `quiet_hours` are released the same way.
- **Clock.** The window is judged through an injectable `Clock`, so tests move
  time instead of sleeping.

Consequence: a restart inside the following night's window keeps the previous
backlog held until that window ends, and it then arrives in the same digest.
The digest names the workflow id (from the notice title), not the workflow
goal, because the queued notice does not carry the goal.
