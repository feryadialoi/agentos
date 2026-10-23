# Progress Log

## 2026-10-23 — Server Mode: supervised executions, durable events, headless permission broker

**What was implemented** (gap analysis:
`plans/server-mode-gap-analysis.md`; phases: `plans/server-mode-roadmap.md`;
design: ADR 0017):

- `agentos-server` rebuilt as a supervised execution plane over the same
  runtime: bounded queue (`maxQueuedRuns`, saturation ⇛ `503
  execution_queue_full` + `Retry-After`), `maxConcurrentRuns` semaphore,
  **one active execution per session** (reject `409 session_busy`,
  documented), deterministic shutdown coordination, and
  `Idempotency-Key` submissions (principal+operation scoped, body-hash
  conflict, original-response replay).
- Execution state machine (`queued/running/waiting_permission/cancelling/
  completed/failed/cancelled`), terminal-immutability + validated
  transitions; explicit cancel propagation with cancel-reason stamps.
- Durable state in the session SQLite file (shared pool; idempotent DDL +
  WAL + busy timeouts): executions, replayable schema-versioned events,
  permission requests, security audit log; startup recovery sweep marks
  in-flight executions `failed(interrupted_by_restart)`; hourly retention
  pruning plus start-up sweep.
- Headless permission broker: runtime/SDK gain a per-run `ApprovalHandler`
  override (`RunOptions` / `Agent::stream_with_options`, additive); broker
  mints stable permission ids, emits `permission.requested/decided`,
  overlays `waiting_permission`, denies on timeout/cancellation (no implicit
  auto-approval), honors ALLOW_ONCE/ALLOW_SESSION (session-scoped cache) /
  DENY, answers atomic+idempotent decision API with 409 for
  expired/conflicting decisions; all decisions audited.
- Transport: `/api/v1` primary surface (sessions CRUD + dedicated
  `messages`, executions start/get/cancel + SSE with durable-log
  bootstrap, subscribe-before-snapshot dedupe, empty terminal replay closes
  cleanly, heartbeats) plus `providers` endpoint and the served OpenAPI
  contract; legacy `/v1` surface unchanged in shape over the same services.
  WebSocket `/api/v1/ws` (versioned hello, subscribe with cursor,
  multiplexed event frames, permission decisions, ping/pong, bounded
  outbound queue with defined saturation policy, browser-origin policy).
- Middleware: auth on all non-health endpoints (metrics protected unless
  `metricsPublic`), request-id echo/mint + HTTP metrics, JSON body limit +
  request timeouts (SSE/WS exempt), explicit CORS.
- Startup security: non-loopback binds refuse to start without an api key
  AND `securityAcknowledgeRemoteBind`; metrics posture is configuration.
- CLI `serve`: settings plumbing from JSONC + flags
  (`--acknowledge-remote-bind`), graceful shutdown chained to completion of
  the supervisor drain/cancel.
- Workspace-hardening fix (server prerequisite): SQLite session-store appends
  became single-statement writes under a process-global write lock —
  removing SQLITE_BUSY cross-pool writer deadlocks that appeared when the
  execution/event store joined the same file; pool-shared API accessor
  (`SessionStore::sqlite_pool_handle`, `SqliteSessionStore::from_pool`).
- Tests: 17 server-mode integration tests (contract, idempotency, lifecycle
  + max-turns failure, cancellation + terminal lock, session serialization,
  queue saturation, shutdown refusal, SSE ordering/terminal-uniqueness/
  cursor replay, restart survival + recovery, retention elision,
  slow-subscriber immunity, headless permission flow + timeout deny +
  atomic decisions), 3 WS/OpenAPI tests, plus the Phase-3 surface suite
  kept green over the new machinery.

**Validation**

- `cargo fmt --all --check` + `cargo clippy --workspace --all-targets -- -D
  warnings` + `cargo test --workspace`: 46 suites, all green, repeated runs
  stable (the permission race 409 bug surfaced exactly as load-related
  flakiness and was fixed by registering the decision grip before anything
  could be discovered by a client).
- Live smoke: `agentos serve` → `/health/ready` ok, `/api/v1/models`
  requires bearer, session create works.

**Known limitations / deferred**

- No in-flight resume across restarts (no durable checkpoints); queued work
  is cancelled with reason `shutdown`.
- Single shared-token principal; remote multi-user needs an ownership model.
- Sessions accept only the deployment's configured model (agent factories
  pending); `workingDirectory` must resolve to the single workspace root.
- Writer elides only delta-class events at saturation (metric counters it).

---

## 2026-10-22 — Provider neutrality & JSONC configuration (post-roadmap revamp)

**What was implemented**

- Capabilities in `agentos-core::provider`: `Capabilities` struct
  (streaming, tool calling, parallel calls, structured output,
  reasoning, vision, usage reporting, model discovery, context window,
  verified flag) as default-implemented trait methods — backward
  compatible; `list_models()` + `validate_model()`.
- `agentos-provider`: `OpenAiConfig`/`AnthropicConfig` gained
  `name` (instance identity) + `capabilities` overrides; capability
  derivation distinguishes first-party (verified) vs compatible
  gateways (assumed); OpenAI `list_models()` (`GET {base}/models`,
  404 → actionable message); `RetryingProvider` delegates all new
  methods.
- `agentos` SDK: new `providers.rs` `ProviderRegistry`
  (register/register_named, duplicate detection, routing,
  unknown-prefix errors listing registered instances); builder now
  takes the registry, `with_named_provider`, deferred registration
  errors; neutral resolution precedence (explicit spec → registered
  instance → explicit family prefix + that family's credential →
  single-provider bare id → single-credential family → documented
  ambiguity/missing errors). No implicit Anthropic default anymore.
- JSONC configuration (`agentos.jsonc`, project + user-global
  `~/.config/agentos/agentos.jsonc`): typed serde models
  (`ProviderEntry`, `ProviderKind`, `CapabilitiesOverride`,
  string-or-section `model`), deny_unknown_fields validation, env
  credential resolution (`apiKeyEnv`; inline `apiKey` discouraged,
  both-at-once rejected), deterministic merge with conflict-on-
  differing `permissions`/`server.api_key`, TOML fallback preserved,
  both-formats-in-one-dir = deterministic error.
- `construct_provider`: single construction site shared by CLI and
  config-file-driven embedders.
- CLI: `provider list|add|test`, `models list [--provider X]` with
  real discovery where supported, `doctor` provider-neutral
  (per-instance credential checks, model configured check),
  `config` output includes instances, serve no longer implies
  anthropic (mock demo fallback only when nothing is configured).
- Schema artifact: `docs/schema/agentos.schema.json` generated from the
  typed models via `scripts/generate-config-schema.sh` (schemars).
- Tests: 20 new tests in `crates/agentos/tests/provider_neutrality.rs`
  (registration/duplicate, instance routing, unknown prefix,
  credentials, JSONC comments/trailing-commas/invalid/errors, TOML
  fallback, both-format conflict, string/section model, capability
  overrides, assumed-vs-verified, layered precedence).

**Validation**

- 132 tests / 45+ suites; fmt + clippy clean; no provider-specific
  branches left in the generic runtime (runtime crate untouched apart
  from unchanged dispatch).

**Known limitations**

- `structured_output`/`reasoning`/`vision` declared false everywhere
  (transport support pending; revisit criteria in ADR 0016).
- `provider add` refuses to edit existing files (comment preservation).
- Model-id validation is discovery-based where available, else fails
  loud at request time.

---

## 2026-10-21 — Phase 6 delivered (all phases complete)

**What was implemented**

- Recovery semantics (ADR 0013): `resume_safe_tail` in
  `agentos-runtime::compaction`; `run_in_session` repairs a crashed
  run's dangling tool-use tail in memory before driving; mid-history
  invalidity still loads hard-fail. Executor test simulates a crash via
  a store wrapper and asserts at provider-request level that the
  dangling id never reaches the model and intact history survives.
- `[agents]` config + CLI wiring: `AgentsSection`/`AgentEntry` in the
  facade config (deny_unknown_fields); `AgentsRuntime` resolution
  (defaults 4 concurrent / depth 2; empty list or explicit disable → no
  runtime); CLI builds an `AgentRegistry` + `MultiAgentRuntime::with_default_factory`,
  registers `delegate` (Allow override) and folds the identity sheet
  into the system prompt; `agentos agents list`. New
  `DefaultAgentFactory`/`RuntimeCell` in agentos-multi (nested
  delegation via depth-carrying tools).
- Shell sandbox backends (ADR 0014): `agentos-tools::sandbox`,
  `SandboxPreference` on `ShellConfig`; `sandbox-exec` deny-default
  profile (workspace/tmp-scoped writes, `deny network*`); bwrap
  skeleton; off default; explicit-missing backend errors; metadata
  `sandbox` label. Tests: network blocked + escape write blocked on
  this macOS host; missing-backend error path tested where binary
  absent.
- Runtime metrics (ADR 0015): `agentos-core::metrics` single static
  atomic registry; executor instruments runs/tool calls+errors/denials/
  approvals/compactions; server serves `/v1/metrics` (Prometheus text,
  no auth); server test drives a real run and asserts counters advance.
- Security suite: agentos-tools `security_hardening.rs` — symlink
  escape (read/write/edit), lexical traversal, grep never reads symlink
  targets' secrets, nested paths contained; agentos-multi — denied
  delegation never constructs a child agent.
- CI: `.github/workflows/ci.yml` (fmt, clippy -D warnings, tests,
  release build of cli/examples, bench compile) and
  `.github/workflows/release.yml` (darwin-arm64 + linux-x86_64 binary
  assets on `v*` tags); `scripts/release.sh` (gates → tag → push).
- Bench: `crates/agentos-runtime/benches/loop_overhead.rs` (per-turn
  loop overhead + pairing/repair costs), wired with `criterion`
  dev-dep, `cargo bench --no-run` checked in CI.

**Validation**

- 112 tests / 40 suites; fmt + clippy (-D warnings) clean; benches
  compile.
- Phase 6 acceptance validated end-to-end: crash → resume works;
  sandboxed shell denies network + outside writes; counters move during
  a real run through the server; delegation stays permission-bound.

**Known limitations / deferred**

- Ratatui TUI removed entirely (2026-10-23; the CLI is
  non-interactive — no TUI, no REPL. Both were deleted rather than
  descoped).
- OTLP export intentionally absent; Prometheus counters cover basics.
- Sandbox profiles are broad on reads/exec; production untrusted use
  should pin down the profile.
- Latency histograms not included (tracing spans cover timing).

**Next** — the roadmap is complete: Phases 0–6. Follow-ups live as
revisit criteria in each ADR (remote subagents, provider token
reporting, dedicated sandbox profiles, MCP HTTP transport, OTLP).

---

## 2026-10-21 — Phase 5 delivered

**What was implemented**

- `agentos-multi` crate (ADR 0012, Jev-assessed 0.84):
  - `AgentSpec`/`AgentRegistry`: identity = name + model/system/turn
    overrides + tool hints + `Isolation` (Shared | GitWorktree); names
    unique, empty rejected.
  - `AgentFactory` + `SpawnContext`: behavior-agnostic child
    construction (spec, resolved workspace, depth, parent-derived cancel
    token, `ChildMailbox`); runtime never hardcodes provider/tool setup.
  - `MultiAgentRuntime`: `delegate` (blocking), `spawn_detached`
    (tokio::spawn + tracked handle), `spawn_and_collect`, `send_to`/
    `collect_detached`; shared semaphore for `max_concurrent` (acquire
    races parent cancellation); `max_depth` enforced before any build
    (child depth = parent + 1; nested runs get `DelegateTool::at_depth`
    instances from their factories).
  - Mailboxes: bounded 64-entry inbox/outbox per child run
    (`inbox_pair`/`outbox_pair`); pre-build mail is seeded into the
    context (`ChildMailbox::take_inbound_receiver` for the factory);
    dead/saturated inboxes fail fast (`InboxFull`, never unbounded
    growth); child `send_message` reaches the delegator via
    `ChildOutcome.outbox`.
  - Cancellation: child token derives from the delegating run; a
    hanging child provider stream is interrupted by the executor's
    cancel gates → outcome `Cancelled`.
  - Isolation: `git worktree add --detach .agentos/worktrees/<name>-<uuid> HEAD`
    at spawn; deterministic coverage `<name>-<uuid>` at outcome; non-repo
    parent → `Failed` outcome with clear git error; parent checkout
    untouched (validated).
  - Model tools: `delegate` (wait true/false), `delegate_status`
    (collect-by-id), `send_message`, `read_inbox`; delegate is
    `ExternalProcess`, message tools read-only; all pass through the
    permission engine.
- `ChildOutcome` (serde): status Completed/Failed/Cancelled, text,
  turns, tool_calls, usage, `session_id` (for parent-side inspection of
  child conversations), outbox messages.

**Validation**

- Coordinator acceptance: two independent delegations in ONE model turn
  under `Decision::Allow`; structured outcomes persisted as ToolResult
  blocks in the coordinator session (explorer + reviewer texts found,
  status "completed"); reviewable summary delivered. Depth limit, peak
  concurrency (peak == 2 over five delegates), parent cancellation →
  child Cancelled, worktree isolation + cleanup, non-repo rejection,
  mailbox bounded/dead paths, registry uniqueness — all green.
- 9 new tests in agentos-multi; full workspace gates to follow.

**Known limitations / deferred**

- `[agents]` config section + CLI wiring of registry/factory → Phase 6.
- Detached children the parent forgets to collect: outcome only memoized
  inside the runtime handle map.
- No process/network sandboxing of children (Phase 6 sandbox backends);
  worktree isolation is filesystem-only.
- Factory deshadowing: mail seeded after the child built AND not read by
  the child before finishing is lost unless a `ReadInboxTool` was
  installed (documented in the crate docs).

**Risks**

- Recursive delegation latency stacks provider calls; depth + turn
  budgets bound it, but coordinator prompts should make children small.

**Next** — Phase 6: recovery semantics for interrupted runs, sandbox
backends, OTLP/metrics export, security suite expansion, `[agents]`
config + CLI wiring, release pipeline.

---

## 2026-10-21 — Phase 4 delivered

**What was implemented**

- Compaction (`agentos-runtime`): `ContextCompactor` trait, `NoCompaction`,
  `SlidingWindowCompactor`, `SummarizingCompactor`; pairing-safe
  `droppable_prefix` + `pairing_is_intact`; executor trigger on soft
  threshold, `ContextCompacted` event, post-compaction hard-guard
  re-measure (ADR 0010). Jev-assessed (0.82).
- Skills (`agentos-skills`): SKILL.md parse/discover/load (workspace >
  global precedence), `LoadSkillTool` (read-only, progressive loading),
  orchestrator-injected catalog (ADR 0011).
- MCP (`agentos-mcp`): stdio JSON-RPC client (initialize, tools/list,
  tools/call, per-call timeout), `McpToolAdapter` with qualified names and
  ExternalProcess classification, in-tree `fake-mcp-server` test binary
  (ADR 0011).
- OpenAI-compatible provider: streaming Chat Completions dialect with
  tool_calls delta assembly, usage mapping, shared error taxonomy —
  usable for Ollama via `base_url`; frame-level tests.
- Config `[context]`/`[skills]`/`[mcp.servers]` sections; CLI assembly
  wires skills + MCP into every agent; `agentos mcp list` command.

**Validation**

- Phase 4 acceptance tests: MCP tool executes in the full loop under an
  explicit operator allow (result persisted to the session); DenyAll
  default never executes an MCP tool and the model continues after the
  denial; skills load progressively through the loop and injected
  malicious skill text could not bypass the permission engine (probe tool
  denied and never executed). Compaction tests prove pairing survives
  window/summary strategies; OpenAI frames validated (text, tool_calls,
  usage, error mapping).
- 90 tests / 35 suites; `cargo fmt --all --check` and
  `cargo clippy --workspace --all-targets -- -D warnings` clean.

**Known limitations / deferred**

- OTLP/metrics export deferred to Phase 6 (tracing spans are in place).
- MCP calls serialize per server connection; Streamable HTTP transport and
  MCP server capability deferred (revisit criteria in ADR 0011).
- CLI polish/Ratatui — resolved 2026-10-23: TUI removed; CLI is non-interactive.
- SummarizingCompactor uses the agent's own provider for summaries; a
  dedicated cheap summarizer model is a config follow-up.

**Risks**

- Untrusted content scenarios beyond skill text/tool responses (repo
  instructions, future RAG) remain an evaluation problem, not a solved
  one — containment + permissions bound blast radius only.

**Next** — Phase 5: agent registry with identities, spawn/delegate/await
lifecycle, inbox/outbox messaging, concurrency and depth limits, worktree
isolation.

---

## 2026-10-21 — Phase 3 delivered

**What was implemented**

- `agentos-server`: Axum server over the SDK — sessions (create/list/
  detail), runs (start/status/cancel), SSE events, models/tools/health;
  run registry with cancel tokens, sequence-stamped replay buffer +
  broadcast fan-out, race-free terminal stamping (ADR 0009).
- SDK: `stream_with_cancel` (caller-owned tokens for external controllers),
  `Agent::tool_definitions()`, `AgentError`/`ProviderError` made `Clone`
  for outcome snapshots.
- CLI: `agentos serve` with `[server]` config (host/port/api_key), optional
  Bearer auth, graceful shutdown on SIGINT/SIGTERM, mock fallback so
  health/tools work without credentials (runs fail loudly instead).
- Example: `examples/custom-tool` (custom `Tool` impl + permission override
  + streaming + offline/real-provider switching).

**Validation**

- 7 server integration tests over real HTTP: health, session→run lifecycle
  (poll-to-complete, text/usage assertions), late-subscriber SSE replay
  (run_started…run_completed…closed), cancel-to-terminal of a run blocked
  in a tool, Bearer auth 401/200, error envelope codes (invalid_id /
  not_found / bad_request), tools listing.
- Live smoke: `agentos serve` → curl health/tools/session-create.
- Phase 2 suite still green (edit→test→diff→explanation with persistent
  session); whole workspace 74 tests / 26 suites; fmt + clippy -D warnings
  clean.

**Known limitations / deferred**

- Run listing across server restarts (needs `GET /v1/runs` backed by the
  store); registry eviction is newest-keeps only.
- No WebSocket tunnel; interactive approvals happen in-process (the server
  uses DenyAll by default — unattended runs cannot approve asks, as
  designed).
- No OpenTelemetry instrumentation yet (Phase 4).
- Rate limiting / request body size caps are Axum defaults only.

**Risks**

- SSE through proxies with short idle timeouts relies on the default
  keep-alive interval; tune per deployment.

**Next** — Phase 4: MCP client, skills discovery (SKILL.md), context
compaction strategies, OpenTelemetry, provider expansion
(OpenAI-compatible/Ollama).

---

## 2026-10-21 — Phase 2 delivered

**What was implemented**

- `agentos-session`: `SessionStore` trait, `MemoryStore`, `SqliteSessionStore`
  (WAL, embedded migration, parent-dir bootstrap), `RunSummary`/`SessionSummary`
  records; uuid-typed ids throughout.
- Executor: optional store, `run_in_session` resume, best-effort persistence
  of messages/terminal runs (ADR 0007), `max_context_tokens` fail-fast guard
  with chars/4 estimation (ADR 0008).
- New tools: `write_file` (atomic), `edit_file` (exact replace),
  `grep` (regex, binary-aware), `glob` (`**` component matcher),
  `git_status`/`git_diff`/`git_commit` (arg-list git invocation, no shell).
- Facade: 10 default tools, `with_session_store`, `run_resuming`/
  `stream_resuming`, `CachingApproval` (session-scoped approvals keyed by
  tool+canonical args), TOML `Config` (`agent.toml` sections: agent, model,
  workspace, permissions {default, remember_approvals, tools}, sessions).
- CLI: `session list/show`, `run --session`, REPL with session continuity
  (`/session`), `--remember`, `config show`, doctor checks git + store.
- Docs: ADR 0007, 0008; roadmap updated; README quickstart/config.

**Validation**

- Phase 2 acceptance test passes: mock-provider agent fixes `adder.py`
  (edit_file), runs `sh test.sh` (shell), inspects `git_diff`, produces a
  grounded explanation; asserts exact tool sequence, on-disk change,
  8-message persisted session, and a resumed run hitting the same session
  with an independently reopened SQLite store.
- Sessions survive process restarts (open → close → reopen test).
- Containment tests extended: write/edit path traversal + symlink rules,
  glob `..` rejection, git staging paths resolution.
- 65 tests / 22 suites, `cargo fmt --all --check` and
  `cargo clippy --workspace --all-targets -- -D warnings` clean.
- CLI exercised: `tools`, `config`, `session list`, `doctor`.

**Known limitations / deferred**

- Same-file concurrent edit races degrade to last-writer-wins under atomic
  rename (mtime-based conflict detection deferred to Phase 6 hardening).
- Compaction strategies not started (fail-fast ContextOverflow until then).
- Command allowlists (deterministic shell policy) not yet implemented —
  approvals remain interactive/cached per (tool, args).
- Run recovery after interruption (resume-into-crash semantics) deferred.

**Risks**

- Prompt injection through file contents still applies when models read
  files (unchanged from Phase 1; containment + permissions bound it).

**Next** — Phase 3: stable SDK surface, HTTP server (Axum) with SSE run
events, cancel endpoint, error envelope, local auth.

---

## 2026-10-21 — Phase 0 + Phase 1 delivered

**What was implemented**

- Workspace scaffold: 6 crates + 1 example, MIT license, CI workflow,
  stable toolchain rust-toolchain.toml.
- `agentos-core`: ids (UUIDv7), messages/content blocks, normalized model
  types, `Provider`/`Tool`/`PermissionPolicy`/`ApprovalHandler` traits,
  `AgentState` machine with validated transitions, typed `AgentEvent`s.
- `agentos-provider`: hand-rolled SSE decoder (chunk-boundary safe),
  Anthropic Messages API streaming provider (role merging, tool_use
  assembly from input_json_delta, usage tracking, stop-reason mapping,
  status/SSE error classification, retry-after), `RetryingProvider`
  (bounded attempts, exponential backoff, jitter, retry-after), mock
  provider with looping mode.
- `agentos-tools`: registry + JSON Schema validation, `read_file`,
  `list_files`, `shell` (process groups, env filtering, output caps,
  timeouts, kill-on-timeout/cancel), containment via lexical+canonical
  path resolution.
- `agentos-runtime`: `Executor` driving the model-tool-model loop —
  sequential approval pass, bounded-concurrency execution pass, ordered
  tool-result assembly, cancellation checks between turns and inside
  tools, run/turn state transitions emitted as events.
- `agentos` facade: builder with provider resolution ("provider/model" +
  custom providers), default tools + policies, `Agent::run`/`Agent::stream`
  with `EventStream` (cancel-on-drop, daemon-free shutdown semantics).
- `agentos-cli`: `run` (streaming output, approval prompts), REPL, `tools`,
  `models`, `doctor`; `--auto-approve` for trusted development.
- Jev-validated decisions recorded as ADR 0002 (async-trait) and
  ADR 0005 (establishment-time retry); ADRs 0001/0003/0004/0006 written.

**Validation**

- `cargo test --workspace`: 46 tests / 9 suites, all passing (state
  machine, SSE decode + Anthropic frame assembly, retry policies, full
  agent loop with tools, permission/approval flows, cancellation
  (run-level + tool-level), max-turns guard, parallel tool calls, path
  traversal + symlink escape + binary detection, shell env filtering /
  timeout / cancellation / truncation).
- `cargo fmt --all --check` and `cargo clippy --workspace --all-targets --
  -D warnings`: clean.
- Binaries exercised: `basic-agent` example (mock path), `agentos doctor`,
  `agentos models`, `agentos tools`.
- Anthropic provider is wired end-to-end but not exercised against the
  live API in this environment (no credentials); protocol layer covered by
  frame-level tests.

**Known limitations / deferred**

- No session persistence (Phase 2); runs are in-memory.
- `write_file`/`edit_file`/grep/glob/git tools not yet implemented.
- Shell = trusted development mode; no OS sandbox backend yet.
- No config file layer (env + flags only, TOML planned Phase 2).
- Anthropic-only real provider; provider-specific error taxonomy partially
  normalized.

**Risks**

- Anthropic protocol drift (e.g. new content block types like `thinking`)
  — handled leniently where known (thinking deltas ignored), unknown types
  raise Protocol errors which will need quick registry-based leniency.
- Prompt injection via file contents remains an open security challenge
  (see threat model).

**Next** — Phase 2 vertical slice: `write_file`/`edit_file` with atomic
replacement + session persistence groundwork.
