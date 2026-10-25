# AgentOS

A **Rust-native coding agent SDK and runtime**: embed autonomous coding
agents in your applications, or run them from the terminal.

AgentOS is an independent implementation (not a wrapper around any existing
coding agent). The runtime, orchestration, tool execution, providers, SDK,
and CLI are all Rust; there is no Node.js or Python in the core.

## Status

Phase 1 complete — see [`plans/progress.md`](plans/progress.md) and the
[roadmap](plans/roadmap.md).

| Milestone | State |
|---|---|
| Phase 0 — architecture & planning | ✅ done |
| Phase 1 — minimal working agent | ✅ done |
| Phase 2 — coding agent capabilities | ✅ done |
| Phase 3 — SDK and server | ✅ done |
| Phase 4 — extensibility | ✅ done (OTLP export + CLI polish → Phase 6) |
| Phase 5 — multi-agent runtime | ✅ done ([agents] config + CLI wiring → Phase 6) |
| Phase 6 — production hardening | ✅ done (interactive TUI removed; non-interactive CLI + HTTP API) |
| v0.6 — evaluation & benchmarking | ✅ done (eval engine, graders, quality vector, regression gates, CI tier-1; ADR 0018–0025) |
| v0.6.2 — repository intelligence campaign | ✅ done (2 repo-level live scenarios, offline twin in tier-1, 20-trial live campaign, failure taxonomy; see `docs/eval/repo-intel-results.md`) |
| v0.7 — efficient execution | ✅ done (trace attribution, token counters, registry memoization, opt-in read elision) |
| v0.8 — Agent Skills & Code Mode MCP | ✅ done (SKILL.md spec compat, dual-transport MCP, capability discovery, restricted JS runner; ADRs 0027–0028) |
| v0.9 — hierarchical Knowledge Base | ✅ done (scope-aware ingestion/indexing/retrieval with citations, wiki operations with an approval gate, MCP resources; ADRs 0029–0030) |
| v0.10 — autonomous team workflows | ✅ core complete (durable planner/scheduler, isolated parallel worktrees with merge/rework, quality gates, deterministic supervision, durable approvals, server surface, live E2E delivery + failure-recovery evidence, 2-arm eval; ADRs 0031–0034 — remaining deferrals itemized in `plans/v0.10-autonomous-team.md`) |
| v0.11 — Agent Studio | ✅ core complete (Next.js operating UI over the headless server: Mission Control, team library with JSONC config, workflow start/list/detail with a live React Flow dependency graph over SSE, agent workspace, approval inbox, delivery reports with gates + changed files, Skills browser, capability-state pages, typed API client + tests; two small server extensions: workflow SSE stream + read-only skills endpoints — see `agent-studio/README.md` and `plans/v0.11-agent-studio.md`) |

## Quickstart

Requires the Rust stable toolchain.

```bash
cargo build --release
cargo install --path crates/agentos-cli   # optional: puts `agentos` on PATH
```

Run the CLI (any provider: set `model` in `agentos.jsonc` or use
`--model provider/model`; the `anthropic` example below needs
`ANTHROPIC_API_KEY`):

```bash
export ANTHROPIC_API_KEY=sk-ant-...
agentos run --model anthropic/claude-sonnet-4-5 "Explain this repository"
agentos run --auto-approve "Fix the failing test"
agentos run --session <id> "Now also update the docs"   # continue a session
agentos session list | agentos session show <id>
agentos tools                    # list registered tools
agentos config                   # resolved configuration
agentos provider list/add/test   # manage and probe provider instances
agentos models list --provider openrouter
agentos doctor                   # provider-neutral environment checks
```

Running `agentos` with no subcommand prints the usage. The CLI is
non-interactive: each invocation runs one prompt (or one management
command). Long-form work goes through `run --session <id>`, the HTTP
control API (`agentos serve`), or the SDK embedding.

### Configuration

`agentos.jsonc` in the workspace root (JSONC primary: comments and
trailing commas work; `agentos.toml` remains supported — see
`docs/guides/configuration.md` and `docs/guides/migration-jsonc.md`).
Precedence: CLI flags > environment (`AGENTOS_*`) > project file >
`~/.config/agentos/agentos.jsonc` > defaults.

```jsonc
// agentos.jsonc
{
  "model": "anthropic/claude-sonnet-4-5",

  "providers": {
    "openai":     { "type": "openai", "apiKeyEnv": "OPENAI_API_KEY" },
    "anthropic":  { "type": "anthropic", "apiKeyEnv": "ANTHROPIC_API_KEY" },
    "openrouter": { "type": "openai-compatible", "baseURL": "https://openrouter.ai/api/v1", "apiKeyEnv": "OPENROUTER_API_KEY" },
    "ollama":     { "type": "openai-compatible", "baseURL": "http://localhost:11434/v1" },
    "opencode-go": { "type": "openai-compatible", "baseURL": "https://your-endpoint.example/v1", "apiKeyEnv": "OPENCODE_GO_API_KEY" },
  },

  "permissions": {
    "default": "ask",            // allow | ask | deny  (non-read-only side effects ask)
    "remember_approvals": true,  // session-scoped approval memory
    "tools": { "shell": "allow" }
  },

  "sessions": {
    "enabled": true,
    "db": ".agentos/sessions.sqlite3"
  },
}
```

### SDK

The SDK needs no configuration file. Providers register explicitly and
route by prefix:

```rust
use agentos::prelude::*;
use agentos_provider::{OpenAiConfig, OpenAiProvider};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Register any number of provider instances under explicit names;
    // routes like "openai/gpt-5", "anthropic/…", "ollama/…" follow.
    let ollama = OpenAiProvider::new(OpenAiConfig {
        name: "ollama".into(),
        base_url: "http://localhost:11434/v1".into(),
        ..OpenAiConfig::default()
    })?;

    let agent = Agent::builder()
        .name("coding-agent")
        .with_named_provider("ollama", std::sync::Arc::new(ollama))
        .model("ollama/qwen3-coder")          // or any other registered prefix
        .workspace("./")
        .with_default_tools()
        .build()?;

    // One-shot
    let result = agent.run("Inspect this repository and explain its architecture").await?;
    println!("{}", result.text());

    // Streaming: each event arrives live; dropping the stream cancels the run
    let mut events = agent.stream("Find and fix the failing tests").await?;
    while let Some(event) = futures::StreamExt::next(&mut events).await {
        // render AgentEvent
    }
    let summary = events.result().await?;
    Ok(())
}
```

Custom tools, providers and permission policies compose with the same
traits the runtime uses (`Tool`, `Provider`, `PermissionPolicy`,
`ApprovalHandler` — see [`crates/agentos-core`](crates/agentos-core)); see
[`examples/custom-tool`](examples/custom-tool) for a full walkthrough.

### HTTP server

```bash
agentos serve --port 4096 --api-key $SECRET
curl -s localhost:4096/health/ready
curl -s -X POST localhost:4096/api/v1/sessions -H 'authorization: Bearer '$SECRET -H 'content-type: application/json' -d '{"title":"demo"}'
curl -s -X POST localhost:4096/api/v1/sessions/{id}/executions -H 'authorization: Bearer '$SECRET -H 'content-type: application/json' -d '{"input":{"type":"text","content":"Explain this repo"}}'
curl -N localhost:4096/api/v1/executions/{id}/events -H 'authorization: Bearer '$SECRET   # SSE stream
curl -s localhost:4096/api/v1/metrics -H 'authorization: Bearer '$SECRET                # Prometheus counters
```

Primary API: `/api/v1` (sessions CRUD + executions + SSE/WebSocket + headless
permission decisions; see `docs/guides/server.md` and the served contract at
`/api/v1/openapi.json`). Executions are server-owned: they queue under bounded
limits (`maxConcurrentRuns`/`maxQueuedRuns` → `503` + `Retry-After` on
saturation), continue after client disconnects, stream with per-execution
sequence numbers (update from `Last-Event-ID`), and persist durably — restart
recovery marks interrupted runs rather than silently resuming them. The old
Phase-3 `/v1` paths remain as a compatibility surface over the same services.

```rust
// Register a custom provider and use it by prefix
builder = builder.with_provider(Arc::new(my_provider));
builder = builder.model("my_provider/my-model");

// Custom tool
builder = builder.with_tool(Arc::new(DeployTool::new()));

// Permission override: never ask, never run
builder = builder.permission("shell", Decision::Deny);
```

### Subagents and sandboxing

```toml
# agentos.toml
[agents]
max_concurrent = 4
max_depth = 2

[agents.list.explorer]
model = "anthropic/claude-haiku-4-5"
system = "Explore code; report facts tersely."

[agents.list.reviewer]
isolation = "git_worktree"   # each run gets a throwaway worktree
```

```shell
# shell tool under the OS sandbox (network denied, writes bounded to the
# workspace + temp dirs; macOS seatbelt, Linux bubblewrap)
curl -s localhost:8089/v1/metrics | grep agentos_runs_completed_total
```

Delegation, message tools and MCP tools all flow through the same
permission engine; an unattended agent never delegates or spawns unless
the operator allows it.

### Autonomous team workflows (v0.10)

`crates/agentos-team` layers full workflows on those primitives:
a declarative team (JSONC; per-agent model/isolation/permission
grants), a validated plan (DAG, acceptance criteria), per-task git
worktrees merged into an integration branch (conflict → bounded
rework), evidence-backed gates (shell + reviewer), a deterministic
supervisor (stall/deadline/rework budgets), durable approvals, and a
recoverable SQLite state store. See
[`docs/architecture/autonomous-team-workflows.md`](docs/architecture/autonomous-team-workflows.md)
and ADRs 0031–0034.

```bash
cargo run -p agentos-team --example team_e2e -- <clean-git-repo>   # live run
agentos serve &
curl -s localhost:4096/api/v1/workflows -d '{"team":{...},"plan":{...},"workspace":"/repo"}'
curl -s localhost:4096/api/v1/workflows/{id}/events                # durable replay
curl -s -X POST localhost:4096/api/v1/workflows/{id}/approvals/{fingerprint} -d '{"approved":true}'
```

CLI surface (same durable store, no server required):

```bash
agentos team run --team team.jsonc --plan plan.json --workspace <repo> --approvals deny
agentos team status --workspace <repo> [--workflow <id>]
agentos team events --workspace <repo> [--workflow <id>]
agentos team approve --workspace <repo> --workflow <id> --fingerprint <fp> [--approved false]  # decided while the engine runs
```

## Architecture

```text
crates/
  agentos-core       domain contracts: messages, provider/tool/permission traits,
                     state machine, events (no I/O)
  agentos-provider   Anthropic + OpenAI-compatible streaming clients, retry,
                     mock provider
  agentos-session    durable session persistence (memory + SQLite backends)
  agentos-skills     SKILL.md discovery + progressive loading (untrusted)
  agentos-knowledge  hierarchical knowledge base: scopes, ingest, index,
                     search with citations, wiki flows, MCP resources
  agentos-mcp        Model Context Protocol client (stdio) under permissions
  agentos-multi      multi-agent runtime: registry, delegate, mailboxes,
                     worktree isolation
  agentos-tools      read/write/edit/list/grep/glob/git/shell with containment
  agentos-runtime    the model-tool-model loop, compaction, context budgeting
  agentos            SDK facade (Agent::builder, policies, config)
  agentos-server     HTTP + SSE control surface (Axum)
  agentos-cli        the `agentos` binary
examples/basic-agent    minimal end-to-end example
examples/custom-tool    custom tool + policy override + streaming
```

Dependency direction: `agentos` → `agentos-runtime`/`agentos-tools`/`agentos-provider`
→ `agentos-core`. The core crate defines contracts without implementations,
so every layer can be swapped in tests and by SDK users.

Key design properties:

- **Streaming first** — model responses stream as typed events; dropping the
  event stream cancels the underlying run and request.
- **Permission-separated by design** — tool execution (mechanism) is distinct
  from permission policy and human approval (policy). The default approval
  handler *denies*; nobody will be surprised by an unattended shell command.
- **Durable sessions** — conversations persist in a SQLite-backed store
  behind a swap-able `SessionStore` trait; persistence failures never
  corrupt a model-visible conversation (ADR 0007).
- **Context budgeting** — approximate token accounting fails a run fast
  before it silently overflows the provider's context window (ADR 0008).
- **Workspace containment** — path traversal and symlink escapes are rejected
  (lexically and via canonicalization); mutating tools write atomically
  (temp file + fsync + rename); shell and git run with filtered
  environments, bounded output, timeouts, and process-group termination.
- **Tool suite** — read_file, list_files, write_file, edit_file, grep, glob,
  git_status, git_diff, git_commit, shell.
- **Not a sandbox** — external processes run with host privileges; OS-sandbox
  backends are planned and documented as a gap (threat model).

See [`docs/architecture/overview.md`](docs/architecture/overview.md), the
[ADRs](docs/adr/), and the [threat model](docs/security/threat-model.md).

## Reliability (v0.5)

The v0.5 reliability release hardens server-mode execution under failure:

- **Supervised executions**: bounded queue + concurrency semaphore, one
  active execution per session, pump-panic witness, transactional terminal
  writes — a panic or queue rollback always converges to exactly one terminal
  event.
- **Honest restart recovery**: in-flight executions become
  `failed(interrupted_by_restart)`; no resume, no repeat side effects.
- **Defined retry & idempotency**: provider retries are establishment-only
  (bounded, `Retry-After` honored), submissions replay via idempotency keys
  (SHA-256 fingerprinted), permission decisions are atomic single-use.
- **subscribe-first event streams**: SSE/WS replay + live tail without window
  gaps; corrupted event stores surface `event_store_error` instead of
  masquerading as empty history.
- Drilled in the operational [runbook](docs/reliability/runbook.md), the
  [failure-mode map](docs/reliability/failure-modes.md) (each scenario mapped
  to its proving test), and the [retry matrix](docs/reliability/retry-matrix.md).
- Security posture (local vs remote deployments, single-token authority)
  documented in the [threat model](docs/security/threat-model.md).

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

All three gates must pass before any milestone is declared complete (checked
in CI).

## License

MIT — see [LICENSE](LICENSE).
