# AgentOS Server Mode guide

Run AgentOS as a headless, long-lived service. The server reuses the same
runtime (executor, tools, providers, permissions) as the CLI and the SDK —
there is no second agent loop.

## Running

```bash
agentos serve                                  # loopback:4096, JSONC [server] section
agentos serve --host 127.0.0.1 --port 4096
agentos serve --config ./agentos.jsonc         # config discovery starts here
agentos serve --api-key $SECRET                # bearer token (AGENTOS_API_KEY env works)
```

Remote (non-loopback) binding **refuses to start** unless a bearer key is
configured AND the acknowledgment is explicit:

```jsonc
{ "server": {
    "securityAcknowledgeRemoteBind": true,
    "api_key": "…"   // or AGENTOS_API_KEY
} }
```

(or `--acknowledge-remote-bind` flag).

## Configuration (JSONC, `[server]`)

```jsonc
{
  "server": {
    "host": "127.0.0.1",
    "port": 4096,
    "api_key": null,                    // or env AGENTOS_API_KEY (preferred for secrets)
    "securityAcknowledgeRemoteBind": false,
    "metricsPublic": false,             // protected by default
    "corsOrigins": [],                  // same-origin only when empty
    "bodyLimitBytes": 1048576,
    "requestTimeoutSeconds": 30,        // JSON APIs; SSE/WS exempt
    "execution": {
      "maxConcurrentRuns": 4,
      "maxQueuedRuns": 32,              // saturation → 503 + Retry-After
      "shutdown_grace_seconds": 30
    },
    "events": {
      "retentionHours": 24,
      "subscriberBufferSize": 512,
      "heartbeatSeconds": 15
    },
    "permissions": {
      "timeoutSeconds": 900             // optional: deny unanswered approvals after this; unset waits for an answer
    }
  }
}
```

Validation is startup-fatal for insecure combinations.

## Health

```bash
curl http://127.0.0.1:4096/health/live   # liveness
curl http://127.0.0.1:4096/health/ready  # readiness (false ⇒ shutting down)
```

An unreachable model provider does NOT flip readiness.

## Walkthrough

```bash
export AGENTOS_TOKEN=$SECRET

# 1. session
SESSION=$(curl -s -X POST \
  -H "authorization: Bearer $AGENTOS_TOKEN" -H "content-type: application/json" \
  -d '{"title":"JWT investigation"}' \
  http://127.0.0.1:4096/api/v1/sessions | jq -r .id)

# 2. execution (asynchronous; survives disconnects; idempotent via the key)
EXE=$(curl -s -i -X POST \
  -H "authorization: Bearer $AGENTOS_TOKEN" -H "content-type: application/json" \
  -H "idempotency-key: first-try" \
  -d '{"input":{"type":"text","content":"Inspect auth middleware"}}' \
  http://127.0.0.1:4096/api/v1/sessions/$SESSION/executions \
  | grep -i '^location:' | tr -d '\r' | cut -d' ' -f2)
ID=${EXE#/api/v1/executions/}

# 3. status
curl -s -H "authorization: Bearer $AGENTOS_TOKEN" \
  http://127.0.0.1:4096/api/v1/executions/$ID

# 4. events (SSE; replay cursor via Last-Event-ID)
curl -N -H "authorization: Bearer $AGENTOS_TOKEN" \
  http://127.0.0.1:4096/api/v1/executions/$ID/events

# 5. headless permissions (when a tool asks)
PERM=$(curl -s -H "authorization: Bearer $AGENTOS_TOKEN" \
  http://127.0.0.1:4096/api/v1/executions/$ID/permissions | jq -r '.permissions[0].id')
curl -s -X POST -H "authorization: Bearer $AGENTOS_TOKEN" -H "content-type: application/json" \
  -d '{"decision":"allow_once"}' \
  http://127.0.0.1:4096/api/v1/executions/$ID/permissions/$PERM/decision

# 6. history + delete
curl -s -H "authorization: Bearer $AGENTOS_TOKEN" \
  http://127.0.0.1:4096/api/v1/sessions/$SESSION/messages
curl -s -X DELETE -H "authorization: Bearer $AGENTOS_TOKEN" \
  http://127.0.0.1:4096/api/v1/sessions/$SESSION
```

## Events (SSE)

Frame shape:

```text
id: 12
event: message.delta
data: {"seq":12,"ts_ms":1792…,"executionId":"…","v":1,"type":"message.delta","delta":"…"}
```

Event catalog (type tags in `data`, SSE event names identical):
`execution.queued`, `execution.started`, `execution.resumed`, `turn.started`, `model.request_started`,
`message.delta`, `tool.call_requested`, `tool.started`, `tool.completed`,
`tool.failed`, `tool.approval_requested`, `tool.resolved`,
`permission.requested`, `permission.deciding`, `permission.decided`,
`context.compacted`, `model.fallback`, and exactly one terminal of `execution.completed` |
`execution.failed` | `execution.cancelled` — followed by the `closed` sentinel.

Reconnection: reconnect to the same URL with `Last-Event-ID: <last seq>` (or
the browser default) — the server replays durable rows after that sequence and
then tails live delivery without gaps. A stream that ends without `closed` is
one to reconnect to: with `resume_after_restart` on, the server ends it when it
stops, and the run goes on after the restart with `execution.resumed`. Its
event numbers then jump, but only go up.

`permission.requested` has a `reason` when the call needs a person although
another like it would not, for example because a restart cut it off before.

## WebSocket (`/api/v1/ws`, secondary transport)

Authenticate at upgrade (bearer). Frames: `hello{protocolVersion}`,
`execution.subscribe{executionId,lastSeq}` → `subscribed` + replayed
`execution.event` frames + `execution.ended`; decisions via
`permission.decide{executionId, permissionId, decision}`; `ping`/`pong`.
A saturated outbound queue closes the connection with `outbound_saturated`;
clients reconnect and replay from their cursor. `server_restarting` ends a
subscription whose run goes on after the restart; subscribe again then.

## Execution lifecycle

`queued → running → completed|failed|cancelled`, with the transient
`waiting_permission` and `cancelling` overlays. Terminal states are immutable
and serve their stored result. With shutdown, accepted-but-queued work is
cancelled with reason `shutdown`, or stays `queued` when it goes on after the
restart.

## Operations notes

- Durable state: sessions/messages, execution metadata + terminal results,
  replayable events (retention), permission decisions, audit rows — one SQLite
  file (shared pool, WAL).
- Metrics: `GET /api/v1/metrics` (Prometheus; protected by default). Label-free
  counters/gauges only.
- Request correlation: `x-request-id` (echoed or minted), tracing spans with
  request/session/execution ids.
- Restart semantics: in-flight executions become `failed` with error class
  `interrupted_by_restart`; completed history, events and messages survive.
  With `server.execution.resume_after_restart` (default false), executions
  started through the API or in Discord go on from their last saved step instead
  (ADR 0055). A tool call that was cut off is not repeated unless it only
  reads, and the same call again asks for permission.
- Gateway outbound queue (ADR 0038): Discord attention, permission and MCP
  sign-in notices are queued in the `gateway_outbox` table and sent by a
  worker that retries with backoff (2 s doubling, 5 min cap, 6 attempts;
  Discord's `retry_after` on 429; any other 4xx is dead at once). A row
  interrupted mid-send is sent again after restart, so a message can post
  twice. `GET /api/v1/gateway/deliveries?state=&limit=&before=` lists rows
  newest first with counts per state; `POST /api/v1/gateway/deliveries/{id}/retry`
  revives a dead row; `DELETE /api/v1/gateway/deliveries/{id}` removes one
  (both answer 409 for rows that are not dead). Delivered rows age out on
  the event retention window; dead rows stay until deleted. Agent Studio
  shows the queue at `/gateway/deliveries`.
- Gateway administration (read-only; settings are edited in `agentos.jsonc`):
  `GET /api/v1/gateway/settings` returns the effective Discord settings
  (application id, transport, allowlists, chat channels, notify channel,
  busy input mode, Studio base URL, user bindings, quiet hours with
  `openNow`, and the notify-channel subscriptions with what quiet hours do
  to each). The bot token and public key appear only as
  `{ "configured": true | false }`, never as values. `GET
  /api/v1/gateway/health` reports the WebSocket transport (connected, last
  heartbeat ack age, last READY and RESUME, reconnects; `null` for the
  interactions transport), slash-command sync per guild, outbox counts per
  state, whether the notifier runs, under `budgets` today's token usage
  (UTC day, the configured limits, the process total, and each bot with its
  five largest users; see `server.budgets` in the configuration guide), and
  under `backup` the SQLite snapshots (`sets`, `goodSets`, `lastAttemptMs`,
  `lastSuccessMs`, `lastError`, `overdue` after two intervals without a good
  set; `{ "enabled": false }` when backups are off). Both answer
  `{ "configured": false }`
  without a gateway. `GET /api/v1/gateway/digest?day=YYYY-MM-DD` returns
  the owner digest of one UTC day (runs, tokens, backups, Discord health,
  reminders; see `server.digest` in the configuration guide), 400 for a
  malformed day. `GET /api/v1/audit?category=gateway&limit=&before=`
  pages audit rows newest first (`before` = the previous page's
  `nextBefore`); only the `gateway` category is served. `POST
  /api/v1/gateway/test-message` with optional `{ "text": "..." }` (500
  characters max) queues an information message for the notify channel
  through the outbox, audits it as `test_message`, and answers 202 with
  the delivery id; 409 `notify_channel_missing` without a notify channel,
  404 `gateway_not_configured` without a gateway. Agent Studio shows all of
  this at `/gateway`.
- `GET /api/v1/mascot` answers `{ "color": "obsidian" }`, the `mascotColor` of the configuration, or null when none is set.
  Agent Studio shows the logo in it. It is read from the file each time.
- Legacy `/v1` endpoints live for compatibility (old JSON field names); prefer
  `/api/v1`.

## Security

Loopback default; bearer-token authentication on all non-health endpoints;
workspace-validating `workingDirectory`; no provider keys or secrets ever
leave the process; Request body limit + JSON timeouts; CORS opt-in;
WebSocket origins validated when a browser origin list is configured.
CORS is not authentication. The first release runs a single shared-token
principal — remote multi-user deployments need a real ownership model.
