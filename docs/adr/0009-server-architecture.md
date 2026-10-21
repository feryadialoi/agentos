# ADR 0009 — HTTP server: registry with ordered fan-out, SSE-first

## Context

Phase 3 requires programmatic control of runs: create sessions, start runs,
stream events, cancel mid-flight, all over HTTP with a consistent error
envelope. Runs are long-lived; events must be observable by clients that
connect late (pause, reconnect).

## Decision

- `agentos-server` is a thin layer over the SDK facade. It builds one
  `Agent` at startup (same builder as the CLI) and holds a `SessionStore`
  for session endpoints. No business logic lives in the server.
- A **run registry** (`ServerState`) tracks `RunRecord`s keyed by run id:
  cancel token, terminal status, final outcome, replay buffer, and a
  broadcast channel. The registry caps tracked runs and evicts the oldest
  terminal entries.
- **Streaming pump**: the executor is spawned indirectly through
  `Agent::stream_with_cancel`, with the record's cancel token handed to the
  run. A per-run pump drains event states: it stamps each event with a
  sequence number, appends it to the replay buffer (bounded), and broadcasts
  it. Terminal status/outcome are stamped *before* the `Closed` marker is
  broadcast, so status reads after SSE close are race-free.
- **SSE delivery**: subscribe first, then snapshot the buffer, de-duplicate
  by sequence number, and tail live events; `Lagged` receivers re-snapshot.
  `Last-Event-ID` resumes. Terminal `closed` event ends each stream.
  Wall-clock keep-alives keep intermediaries happy.
- **Error envelope**: every failure surfaces as
  `{"error": {"code": "...", "message": "..."}}` with stable machine codes
  (`not_found`, `invalid_id`, `unauthorized`, `bad_request`, `conflict`,
  `internal`). Internal details are logged, never leaked.
- **Auth**: optional Bearer token (`--api-key` / `AGENTOS_API_KEY` /
  `[server].api_key`); unset means local development only — the CLI prints
  a warning in that mode. Default bind is 127.0.0.1.

## Consequences

- Runs survive client disconnects (registry holds the run), and clients
  reconnect via the events endpoint.
- Run history inside a server process is in-memory; durable run records
  already go through `SessionStore` (ADR 0007) so cross-restart listing can
  be added without protocol changes.

## Revisit criteria

If multi-run fan-out loads grow (many concurrent SSE clients), swap the
per-run broadcast for a shared hub; if run listing across restarts is
required, add `GET /v1/runs` backed by the store.
