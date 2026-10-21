# AgentOS Roadmap

Phases are tracked as `NOT_STARTED` / `IN_PROGRESS` / `BLOCKED` /
`COMPLETED`. A phase is only marked completed when its acceptance criteria
have been validated by tests or a documented run.

---

## Phase 0 — Architecture and Planning — COMPLETED

Deliverables: workspace design (`Cargo.toml`), dependency graph with
boundaries, domain model and state machine (`agentos-core`), ADRs 0001–0006,
threat model, milestone plan (this file), progress tracking.

---

## Phase 1 — Minimal Working Agent — COMPLETED

Delivered:

- Rust workspace, `rust-toolchain.toml` stable
- Core contracts: `Message`/`ContentBlock`, `ModelRequest`/`ModelResponse`/`ProviderEvent`
- Explicit agent state machine with validated transitions
- Anthropic Messages API provider: SSE streaming, tool-use assembly, usage
  tracking, error classification, retry-at-establishment wrapper
- Deterministic `MockProvider`
- Execution loop: multi-turn, multiple/parallel tool calls per turn
  (bounded concurrency), turn limits, cancellation (run- and tool-level),
  typed events over a bounded channel
- Tool registry with JSON Schema validation (schemars + jsonschema)
- `read_file` (containment, binary detection, truncation), `list_files`
  (skip-list, depth, cap), `shell` (cwd binding, env filtering, timeout,
  process-group kill, output caps)
- Permission engine v0: `PermissionPolicy` + `ApprovalHandler`, default
  side-effect policy, per-tool overrides, deny-all default for approvals
- SDK facade (`Agent::builder`, run + stream APIs, EventStream with
  cancel-on-drop) and the `agentos` CLI (REPL, run, tools, models, doctor)

**Acceptance criterion (validated):** the agent inspect a local repository
via `read_file`/`list_files`, feed results to the model, and produce a
grounded response — covered by runtime integration tests with the mock
provider (full model→tool→model loop, approval flows, cancellation,
turn-limit, parallel tool calls) plus Anthropic SSE/frame-level tests.

---

## Phase 2 — Coding Agent Capabilities — COMPLETED

Delivered:

- `write_file` (atomic temp-file+fsync+rename replacement, overwrite
  guard, text-only enforcement) and `edit_file` (exact string surgery with
  ambiguity/refusal semantics, atomic write) — ADR 0006 extends to writes
- `grep` (regex over text files, binary/skip-dir aware, bounded matches)
  and `glob` (shell-like component matcher with `**`, traversal-proof)
- Git integration: `git_status`, `git_diff` (working-tree/staged),
  `git_commit` (staging via add_all or contained paths) — explicit
  argument lists, no shell interpretation, failure narratives passed back
- `agentos-session` crate: `SessionStore` trait, `MemoryStore`,
  `SqliteSessionStore` (WAL, migrations, restart-survival), records for
  sessions/messages/runs — ADR 0007
- Executor: session-aware runs (`run` creates, `run_in_session` resumes),
  best-effort persistence, run records, context budget guard
  `max_context_tokens` — ADR 0008
- Permission upgrades: TOML config with per-tool overrides + default class;
  session-scoped approvals via `CachingApproval` (per (tool,args) key)
- Configuration: TOML (`agentos.toml` / `.agentos/config.toml`) with
  documented precedence (flags > env > file > defaults)
- CLI: `session list`/`session show`, `run --session`, REPL session
  continuity, `--remember` approvals, `config show`, doctor extended
  (git + session store)

**Acceptance criterion (validated):** `phase2_acceptance.rs` drives the
mock-provider agent through edit → shell test run → diff inspection →
grounded explanation, asserting the file changed on disk, exact tool
sequence, persisted 8-message session, and resume capability; SQLite
reopen tests prove restart survival; tool-level suites cover containment
and atomicity.

## Phase 3 — SDK and Server — COMPLETED

Delivered:

- Stable SDK surface for embedding: `Agent` (run/run_resuming/stream/
  stream_resuming/stream_with_cancel), `tool_definitions()`, typed errors,
  event streams with caller-owned cancel tokens
- `examples/custom-tool` demonstrating the custom-tool + policy-override +
  streaming API (plus `basic-agent`)
- `agentos-server` crate: Axum HTTP server with the full `/v1` surface —
  sessions (create/list/detail), runs (start/status/cancel), SSE events
  (ordered replay + live tail, `Last-Event-ID` resume, `closed` marker),
  models, tools, health — ADR 0009
- Consistent error envelope with stable codes; optional Bearer auth;
  graceful shutdown (SIGINT/SIGTERM)
- `[server]` configuration section (host/port/api_key) and the
  `agentos serve` CLI command with mock-provider fallback that keeps
  introspection endpoints usable without credentials

**Acceptance criterion (validated):** `server_api.rs` drives a full
programmatic lifecycle over HTTP with the mock provider: create session →
start run → poll status to completion with text/usage → read persisted
messages via session detail → late-subscriber SSE replay with run_completed
and closed events → cancel a running (blocked-on-tool) run to terminal
`cancelled` status → Bearer auth enforcement (401 without token) → error
envelope codes asserted. The live CLI `serve` smoke test exercised
health/tools/session creation.

## Phase 4 — Extensibility — NOT_STARTED

Scope: MCP client (stdio + Streamable HTTP), skills discovery
(SKILL.md-compatible), context compaction strategies, OpenTelemetry
instrumentation, provider expansion (OpenAI-compatible, Ollama),
interactive CLI polish (Ratatui).

Acceptance: external MCP tools and skills usable while permissions hold;
telemetry export verified.

## Phase 5 — Multi-Agent Runtime — NOT_STARTED

Scope: agent registry with identities, spawn/delegate/await lifecycle,
inbox/outbox messaging with bounded queues, parent-child cancellation,
concurrency + depth + budget limits, git-worktree isolation.

Acceptance: a coordinator delegates independent repository tasks, collects
structured results, and produces a reviewable outcome.

## Phase 6 — Production Hardening — NOT_STARTED

Scope: recovery semantics for interrupted runs, sandbox backends
(SEATMEAL/bubblewrap or equivalents), security test suite expansion,
Criterion benchmarks, profiling, docs completion, release pipeline.

Acceptance: documented, tested, reproducible, contributor-ready.
