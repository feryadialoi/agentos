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

## Phase 4 — Extensibility — COMPLETED

Delivered:

- Context compaction: `ContextCompactor` trait with `NoCompaction`,
  `SlidingWindow` (pairing-safe cut + breadcrumb) and `SummarizingCompactor`
  (model-call summary, provider-failure fallback); soft-threshold trigger,
  `ContextCompacted` event, post-compaction re-measurement, pairing
  invariant enforced at runtime — ADR 0010
- Skills: `agentos-skills` with SKILL.md discovery (workspace over global),
  frontmatter parsing, `load_skill` progressive-loading tool, catalog
  injected into the system prompt by the orchestrator — ADR 0011
- MCP client: `agentos-mcp` stdio transport (initialize/tools-list/
  tools-call, per-call timeout), qualified tool names
  (`mcp_<server>_<tool>`), adapters classified as external processes so
  permissions/audit apply identically to built-ins — ADR 0011
- Provider expansion: OpenAI-compatible Chat Completions streaming provider
  (tool_calls delta assembly, usage mapping, error taxonomy) covering
  Ollama-style gateways via `base_url`
- Config: `[context]` (compaction), `[skills]`, `[mcp.servers.*]` sections;
  CLI integration (skills catalog + MCP connections in agent assembly,
  `agentos mcp list`)

**Acceptance criterion (validated):** the agent drives an external MCP
server's tool through the full loop under permissions — explicit-allow run
executes the tool with its result persisted to the session, and the
DenyAll default never executes an MCP tool (unattended safety); skills
load progressively via `load_skill`, and injected "malicious" skill text
instructing a denied tool execution failed to bypass the permission engine.
OpenAI dialect validated at frame level (text + tool_calls assembly,
usage, error mapping).

Scope note: OpenTelemetry *export* (OTLP/metrics) moves to Phase 6
production hardening; `tracing` instrumentation points already exist at
tool execution, compaction, retries, and MCP connections. The Phase 4
CLI-polish/Ratatui item resolved on 2026-10-23 with the TUI's removal;
the CLI ships non-interactive.

## Phase 5 — Multi-Agent Runtime — COMPLETED

Delivered:

- `agentos-multi`: agent registry with identities (`AgentSpec`/`AgentRegistry`),
  factory-based construction (`AgentFactory` + `SpawnContext`), and the
  `MultiAgentRuntime` spawn/delegate/collect lifecycle (ADR 0012).
- Model-loop tools: `delegate` (depth-carrying, `wait: true|false`),
  `delegate_status` for detached children, `send_message`/`read_inbox`
  bounded inbox/outbox messaging, all classified through the standard
  permission engine.
- Limits: concurrency semaphore (peak-shown capped in test), delegation
  depth, per-child turn budgets; parent→child cancellation propagation.
- Git-worktree isolation per child run (created at spawn, removed at
  outcome; worktree use in a non-repo fails with a clear error).
- Session ids surfaced in `ChildOutcome` so parents can inspect child
  conversations.

**Acceptance criterion (validated):** a coordinator delegates two
independent tasks in a single model turn under `Decision::Allow`, both
child outcomes (structured: status/text/turns/usage/outbox) persist as
`ToolResult` blocks in the coordinator's durable session, and the
coordinator produces a reviewable summary; a second-level delegation
attempt beyond `max_depth` is refused as a tool error; five concurrent
delegations with `max_concurrent: 2` never exceed two simultaneous model
requests; cancelling a parent cancels a blocked child; worktree-isolated
children work in their own checkout that is fully removed afterwards.

Deferred to Phase 6: `[agents]` config section + CLI wiring of the
registry/factory, remote daemonized subagents.

## Phase 6 — Production Hardening — COMPLETED

Delivered:

- **`[agents]` config + CLI/SDK wiring** (deferred from Phase 5):
  `[agents]` (enabled / max_concurrent / max_depth / list.<name>{model,
  system, tools, max_turns, isolation}) resolved into the CLI's agent
  assembly; `agentos agents list`; `MultiAgentRuntime::with_default_factory`
  + `DefaultAgentFactory` (default toolset, spec overrides, nested
  delegation at controlled depth).
- **Recovery semantics** (ADR 0013): `resume_safe_tail` trims a crashed
  run's dangling tool-use pair so resumes always deliver a provider-valid
  conversation; mid-history corruption still fails hard; tested with a
  crash-simulating store + capture provider.
- **Shell sandbox backends** (ADR 0014, experimental): `SandboxPreference`
  (off/auto/seatbelt/bubblewrap) on `ShellConfig`; seatbelt profile
  validated (network denied, escape writes fail); explicit-missing
  backend errors instead of silent fallback; `sandbox` label in tool
  metadata.
- **Runtime metrics** (ADR 0015): lock-free counters in `agentos-core`
  instrumented from the executor; `/v1/metrics` Prometheus exposition on
  the server (`/v1/health`-style, no auth); counter advance covered by a
  live-run server test.
- **Security suite expansion**: symlink/traversal escape attempts for
  read/write/edit/grep/list tested against the containment layer
  (`security_hardening.rs`); delegation proven never to build children
  when the default permission engine denies it.
- **Benchmark**: criterion bench `executor/64_text_turns`,
  `pairing/*` (compiled in CI via `cargo bench --no-run`).
- **Release pipeline**: GitHub Actions CI (fmt/clippy/test + bench
  compile) and release workflow (two-target binary builds on tags);
  `scripts/release.sh` gates + tags.

Acceptance criterion (validated): full workspace gates stay green with
all of the above; a crashed run resumes (repair path asserted at the
provider-request level); shell commands run sandboxed with network and
out-of-workspace writes denied; counters move during real runs.

Scope discipline: the Ratatui TUI and the line-based REPL were both
removed (2026-10-23) — the CLI is non-interactive (`agentos run …`,
`agentos serve`, management commands); a TUI is reconsidered post-1.0.
OTLP export stays out until an operator asks; sandbox profiles are
experimental defaults — tighten on demand.

## Phase 7 — Efficient Agent Execution — COMPLETED

Evidence-led efficiency work over the existing runtime (plan:
`plans/v0.7-efficient-execution.md`, doc:
`docs/architecture/efficient-agent-execution.md`, ADR 0026):

- Trace-based root-cause attribution: coding-run token spend is
  dominated by per-turn full-history resend (quadratic in turns), not
  tool output size; system prompt negligible; the worst historical
  trial (761k in / 121k out) was per-turn verbosity compounding.
- Runtime token counters (`model_input_tokens_total` /
  `model_output_tokens_total`) exposed via `/v1/metrics`.
- Eval traces carry ≤256-byte tool-input echoes for every tool call,
  enabling concrete duplicate-verification attribution.
- Registry memoization: no per-turn tool-definition re-clone, no
  per-execution JSON-Schema recompile.
- Opt-in `read_file` unchanged-read elision (byte-exact read-back
  comparison, fail-open, default off), shared env switch for A/B runs.

Scope discipline: no prompt-cache subsystem (Jev P=0.49 → deferred),
no compaction-default change (not enough paired evidence), no prompt
rewording (unmeasurable offline).

---

## Phase 8 — Hierarchical Knowledge Base (v0.9) — COMPLETED

Evidence and decisions in `plans/v0.9-knowledge-base.md`, ADRs 0029–0030,
guide `docs/guides/knowledge.md`:

- `crates/agentos-knowledge`: four scopes bound structurally from the
  execution context (config-declared project membership; structural
  cross-project isolation), OKF-compatible Markdown with optional
  frontmatter (plain Markdown stays valid; structured references ingest
  byte-identically with provenance sidecars), incremental full-text
  indexing with deterministic rebuild, scope-aware ranked retrieval with
  citations and bounded snippets.
- Wiki operations: ingest / generate (proposals under the existing agent
  runtime, `generated: true, verified: false, status: draft`) / maintain
  (staleness detection). Nothing publishes without explicit approval.
- Agent runtime: three read-only knowledge tools + availability note;
  document bodies always enter framed as untrusted data (ADR 0011
  boundary carried forward).
- MCP: `agentos-knowledge-mcp` stdio resource server; authorization
  resolved once at startup, no client parameter widens it.
- CLI: `agentos knowledge init|list|inspect|ingest|search|generate|status|
  reindex|approve`.
- Acceptance validated: offline e2e test suite (ingest → index → search →
  read → cite → stale → approve), real-client MCP interop test, and a
  live recorded run where the agent answered an architecture question
  using knowledge tools with document id + section anchor citations.

---

## Phase 9 — Autonomous Team Workflows (v0.10) — IN PROGRESS

Design and decisions in `plans/v0.10-autonomous-team.md`, ADRs 0031–0034,
architecture doc `docs/architecture/autonomous-team-workflows.md`:

- `crates/agentos-team`: declarative team config (JSONC, no hardcoded
  roles), workflow plans with deterministic validation before execution,
  task state machine + workflow phases, durable WorkflowStore (memory +
  SQLite, persist-before-ack, ADR 0033), structured communication
  envelopes over bounded mailbox transport, per-round task worktrees
  branching off the integration tip (ADR 0032), deterministic integrator
  (no-ff merges, conflict→paths evidence, single-owner bounded rework,
  ancestor-checked delivery), evidence-backed quality gates, bounded
  rework, deterministic supervision (ADR 0034), durable fingerprinted
  approvals with deny-all default.
- Server: `/api/v1/workflows` (start/list/snapshot/events replay/approve/
  cancel), approvals over HTTP.
- Offline acceptance suite: parallel worktree integrate+deliver, approved
  and denied deliveries, conflict→bounded rework, injected provider
  failure recovery, mid-run interruption resume, reviewer-fail escalation,
  SQLite reopen durability, workflow-over-HTTP with approval and audit
  replay (tests in `agentos-team` + `agentos-server`).
- In flight: live end-to-end run on a real Rust repository with real
  provider execution, failure injection, and recorded evidence;
  team-vs-single-agent eval campaign; per-role Skills/KB/MCP wiring
  through the factory hook; CLI surface. — **CLOSED same day**: live
  campaign recorded (`docs/eval/autonomous-team-results.md` — solo arm
  cheaper on one task, team arm verification trail earned), per-role
  subsystem wiring implemented as `agentos-team/src/enhancers.rs`
  (knowledge scope-filtered, skills allowlisted, MCP grant-filtered
  with fail-closed role gate), CLI `agentos team run|status|events|
  approve` shipped.
