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

## Phase 2 — Coding Agent Capabilities — NOT_STARTED

Scope: write/edit tools (atomic writes, conflict detection), grep/glob,
git status/diff/commit, multi-turn session persistence (SQLite via a
storage abstraction), tool runtime cancellation UX, permission rules
(session-scoped approvals, persistent rules, command allowlists as policy),

context token budgeting, TOML config layer.

Acceptance: agent can make a code change, run its tests, and explain the
resulting diff; sessions survive process restarts.

## Phase 3 — SDK and Server — NOT_STARTED

Scope: stable SDK guarantees (semver for facade), custom-tool/provider
docs, Axum server over the same engine, SSE run-events endpoint, run
cancellation over HTTP, consistent error envelope, local auth.

Acceptance: an external Rust application embeds AgentOS; an HTTP client
drives runs and observes them via SSE.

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
