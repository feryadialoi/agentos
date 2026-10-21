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
| Phase 2 — coding agent capabilities | not started |

## Quickstart

Requires the Rust stable toolchain.

```bash
cargo build --release
```

Run the CLI (needs `ANTHROPIC_API_KEY`):

```bash
export ANTHROPIC_API_KEY=sk-ant-...
agentos                          # interactive REPL
agentos run "Explain this repository"
agentos run "Approve-me mode" --auto-approve --max-turns 16
agentos tools                    # list registered tools
agentos doctor                   # environment checks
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
`ApprovalHandler` — see [`crates/agentos-core`](crates/agentos-core)).

```rust
// Register a custom provider and use it by prefix
builder = builder.with_provider(Arc::new(my_provider));
builder = builder.model("my_provider/my-model");

// Custom tool
builder = builder.with_tool(Arc::new(DeployTool::new()));

// Permission override: never ask, never run
builder = builder.permission("shell", Decision::Deny);
```

## Architecture

```text
crates/
  agentos-core       domain contracts: messages, provider/tool/permission traits,
                     state machine, events (no I/O)
  agentos-provider   Anthropic streaming client, retry wrapper, mock provider
  agentos-tools      read_file, list_files, shell with workspace containment
  agentos-runtime    the model-tool-model execution loop
  agentos            SDK facade (Agent::builder)
  agentos-cli        the `agentos` binary
examples/basic-agent smallest end-to-end example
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
- **Workspace containment** — path traversal and symlink escapes are rejected
  (lexically and via canonicalization); shell runs with a filtered
  environment, bounded output, timeouts, and process-group termination.
- **Not a sandbox** — the shell runs with host privileges; OS-sandbox
  backends are planned and the shell tool documents this limitation.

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
