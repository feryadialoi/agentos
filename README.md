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
| Phase 6 — production hardening | ✅ done (Ratatui TUI descoped; OTLP export on demand) |

## Quickstart

Requires the Rust stable toolchain.

```bash
cargo build --release
```

Run the CLI (needs `ANTHROPIC_API_KEY`):

```bash
export ANTHROPIC_API_KEY=sk-ant-...
agentos                          # interactive REPL (sessions persist in .agentos/)
agentos run "Explain this repository"
agentos run --auto-approve "Fix the failing test"
agentos run --session <id> "Now also update the docs"   # continue a session
agentos session list | agentos session show <id>
agentos tools                    # list registered tools
agentos config                   # resolved configuration
agentos doctor                   # environment checks
```

### Configuration

`agentos.toml` (or `.agentos/config.toml`) in the workspace root; precedence
is CLI flags > environment (`AGENTOS_*`) > file > defaults:

```toml
[agent]
name = "default"
max_turns = 50

[model]
name = "anthropic/claude-sonnet-4-5"

[permissions]
default = "ask"            # allow | ask | deny  (non-read-only side effects ask)
remember_approvals = true  # session-scoped approval memory

[permissions.tools]
shell = "allow"

[sessions]
enabled = true
db = ".agentos/sessions.sqlite3"
```

### SDK

```rust
use agentos::prelude::*;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let agent = Agent::builder()
        .name("coding-agent")
        .model("anthropic/claude-sonnet-4-5")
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
agentos serve --port 8089 --api-key $SECRET
curl -s localhost:8089/v1/health
curl -s -X POST localhost:8089/v1/sessions -H 'authorization: Bearer '$SECRET -H 'content-type: application/json' -d '{"title":"demo"}'
curl -s -X POST localhost:8089/v1/sessions/{id}/runs -H 'authorization: Bearer '$SECRET -H 'content-type: application/json' -d '{"prompt":"Explain this repo"}'
curl -s localhost:8089/v1/runs/{id}/events    # SSE stream
curl -s localhost:8089/v1/metrics             # Prometheus counters
```

Endpoints: `POST/GET /v1/sessions`, `GET /v1/sessions/{id}`,
`POST /v1/sessions/{id}/runs`, `GET /v1/runs/{id}`,
`POST /v1/runs/{id}/cancel`, `GET /v1/runs/{id}/events` (SSE),
`GET /v1/models`, `GET /v1/tools`, `GET /v1/health`,
`GET /v1/metrics` (Prometheus text, no auth).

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

## Architecture

```text
crates/
  agentos-core       domain contracts: messages, provider/tool/permission traits,
                     state machine, events (no I/O)
  agentos-provider   Anthropic + OpenAI-compatible streaming clients, retry,
                     mock provider
  agentos-session    durable session persistence (memory + SQLite backends)
  agentos-skills     SKILL.md discovery + progressive loading (untrusted)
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
