# Progress Log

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
