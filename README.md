# AgentOS

A **Rust-native coding agent SDK and runtime**: embed autonomous coding
agents in your applications, run them from the terminal, or operate them
as a server with a web UI and a Discord gateway.

AgentOS is an independent implementation, not a wrapper around an existing
coding agent. The runtime, orchestration, tool execution, providers, SDK,
server and CLI are all Rust. Agent Studio, the optional web UI, is a
Next.js app that talks to the server over HTTP.

## Contents

- [Features](#features)
- [Install](#install)
- [Usage](#usage)
  - [CLI](#cli)
  - [Configuration](#configuration)
  - [SDK](#sdk)
  - [HTTP server](#http-server)
  - [Agent Studio](#agent-studio)
  - [Discord gateway](#discord-gateway)
  - [Subagents](#subagents)
  - [Autonomous team workflows](#autonomous-team-workflows)
- [Architecture](#architecture)
- [Documentation](#documentation)
- [Development](#development)
- [License](#license)

## Features

| Area | What you get |
|---|---|
| Providers | Anthropic and any OpenAI-compatible endpoint (OpenAI, OpenRouter, Ollama, gateways), registered by name and routed by `provider/model` prefix |
| Tools | `read_file`, `list_files`, `write_file`, `edit_file`, `grep`, `glob`, `git_status`, `git_diff`, `git_commit`, `shell`, with workspace containment, and `web_fetch` for coding agents |
| Permissions | Per-tool `allow` / `ask` / `deny`, approval handlers that deny by default, layered MCP tool rules |
| Sessions | Durable conversations in SQLite (local) or PostgreSQL (server deployments) |
| MCP and Code Mode | stdio and HTTP MCP servers with OAuth, exposed to the model as a sandboxed JavaScript runner |
| Skills | `SKILL.md` packages discovered from disk and loaded on demand |
| Knowledge base | Scoped ingestion, indexing and retrieval with citations |
| Multi-agent | Named subagents, delegation, mailboxes, git worktree isolation |
| Team workflows | Planned DAGs of tasks run in parallel worktrees, merged, gated, reviewed and approved |
| Editors | The agent of Zed, the JetBrains IDEs and others, over the Agent Client Protocol |
| Server | HTTP API with SSE and WebSocket streams, bounded queues, idempotent submits, restart recovery |
| Operations | Agent Studio web UI, Discord gateway, Prometheus metrics, evaluation engine |

## Install

On a Mac with Apple silicon, or Linux on x86_64:

```bash
curl -fsSL https://raw.githubusercontent.com/feryadialoi/agentos/main/install.sh | sh
```

This puts the latest release into `~/.local/bin`, or where `agentos` already is.
Then `agentos code` opens the coding chat in a project, `agentos update` gets a
newer release and `agentos uninstall` removes it.

From a checkout, with the Rust stable toolchain:

```bash
make install      # release build into ~/.cargo/bin, then cargo clean
# or
cargo install --path crates/agentos-cli --locked
```

`make install` copies the binary out of `target/`, so later `cargo clean`
runs never remove it. Other Makefile targets: `make serve`, `make stop`,
`make restart`.

## Usage

### CLI

Pick a model with `model` in `agentos.jsonc` or `--model provider/model`.
The Anthropic example needs `ANTHROPIC_API_KEY`.

```bash
agentos                          # full-screen chat in this repository (also `agentos chat`)
agentos --continue               # go on with the last conversation of this folder (-c; also for code and run)
agentos usage                    # tokens, cache and the limits of the Claude plan (/usage in the chat)
agentos code                     # the chat for coding, with modes, panels and hooks
agentos code --session <id>      # go on with a session; printed when you leave one
agentos run --model anthropic/claude-sonnet-4-5 "Explain this repository"
agentos run --auto-approve "Fix the failing test"
agentos run --session <id> "Now also update the docs"   # continue a session
agentos undo                     # take back the file edits of the last run
agentos session list
agentos session show <id>
agentos tools                    # registered tools
agentos config                   # resolved configuration
agentos provider list|add|test   # provider instances
agentos models list --provider openrouter
agentos mcp list                 # MCP servers: list|status|tools|inspect|test
agentos skill list               # Agent Skills: list|inspect|validate|add|remove
agentos knowledge --help         # knowledge base
agentos team --help              # team workflows: run|status|events|approve
agentos run --output-format json "..."   # events as JSON lines, for programs
agentos eval --help              # evaluation and benchmarks
agentos serve                    # HTTP server
agentos acp                      # agent of a code editor, which starts this
agentos doctor                   # environment checks
```

Without a command, `agentos` opens the chat. Every other command is
non-interactive: it runs one prompt or one management command. Longer work
continues with `run --session <id>`, through the HTTP server, or through
the SDK.

### Configuration

AgentOS reads `agentos.jsonc` from the workspace root. Comments and
trailing commas are allowed, and `agentos.toml` is still supported.
Precedence: CLI flags, then environment (`AGENTOS_*`), then the project
file, then `~/.config/agentos/agentos.jsonc`, then defaults.

```jsonc
{
  "$schema": "./docs/schema/agentos.schema.json",
  "model": "anthropic/claude-sonnet-4-5",
  "providers": {
    "anthropic":  { "type": "anthropic", "apiKeyEnv": "ANTHROPIC_API_KEY" },
    "openai":     { "type": "openai", "apiKeyEnv": "OPENAI_API_KEY" },
    "openrouter": { "type": "openai-compatible", "baseURL": "https://openrouter.ai/api/v1", "apiKeyEnv": "OPENROUTER_API_KEY" },
    "ollama":     { "type": "openai-compatible", "baseURL": "http://localhost:11434/v1" },
  },
  "permissions": {
    "default": "ask",            // allow | ask | deny
    "remember_approvals": true,  // remember approvals for the session
    "tools": { "shell": "allow" },
  },
  "sessions": {
    "enabled": true,
    "db": ".agentos/sessions.sqlite3",
    // server deployments: PostgreSQL via AGENTOS_DATABASE_URL
  },
}
```

[`agentos.jsonc.example`](agentos.jsonc.example) shows every section, and
[`docs/guides/configuration.md`](docs/guides/configuration.md) is the full
reference.

### SDK

The SDK needs no configuration file. Providers are registered explicitly
and routed by prefix.

```rust
use agentos::prelude::*;
use agentos_provider::{OpenAiConfig, OpenAiProvider};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ollama = OpenAiProvider::new(OpenAiConfig {
        name: "ollama".into(),
        base_url: "http://localhost:11434/v1".into(),
        ..OpenAiConfig::default()
    })?;

    let agent = Agent::builder()
        .name("coding-agent")
        .with_named_provider("ollama", std::sync::Arc::new(ollama))
        .model("ollama/qwen3-coder")
        .workspace("./")
        .with_default_tools()
        .build()?;

    // One-shot
    let result = agent.run("Inspect this repository and explain its architecture").await?;
    println!("{}", result.text());

    // Streaming: events arrive live; dropping the stream cancels the run
    let mut events = agent.stream("Find and fix the failing tests").await?;
    while let Some(event) = futures::StreamExt::next(&mut events).await {
        // render AgentEvent
    }
    let summary = events.result().await?;
    Ok(())
}
```

Custom tools, providers and permission policies use the same traits as the
runtime (`Tool`, `Provider`, `PermissionPolicy`, `ApprovalHandler` in
[`crates/agentos-core`](crates/agentos-core)):

```rust
builder = builder.with_provider(Arc::new(my_provider));   // then .model("my_provider/my-model")
builder = builder.with_tool(Arc::new(DeployTool::new()));
builder = builder.permission("shell", Decision::Deny);
```

See [`examples/basic-agent`](examples/basic-agent) and
[`examples/custom-tool`](examples/custom-tool).

### HTTP server

```bash
agentos serve --port 4096 --api-key $SECRET   # or: make serve
curl -s localhost:4096/health/ready
curl -s -X POST localhost:4096/api/v1/sessions \
  -H "authorization: Bearer $SECRET" -H 'content-type: application/json' \
  -d '{"title":"demo"}'
curl -s -X POST localhost:4096/api/v1/sessions/{id}/executions \
  -H "authorization: Bearer $SECRET" -H 'content-type: application/json' \
  -d '{"input":{"type":"text","content":"Explain this repo"}}'
curl -N localhost:4096/api/v1/executions/{id}/events -H "authorization: Bearer $SECRET"   # SSE
curl -s localhost:4096/api/v1/metrics -H "authorization: Bearer $SECRET"                  # Prometheus
```

Executions belong to the server. They queue under bounded limits (`503`
with `Retry-After` when full), keep running after a client disconnects,
stream with per-execution sequence numbers (resume with `Last-Event-ID`),
and persist durably. After a restart, interrupted runs are marked
`interrupted_by_restart` rather than resumed. The contract is served at
`/api/v1/openapi.json`; see [`docs/guides/server.md`](docs/guides/server.md).

### Agent Studio

A web UI for supervising the server: mission control, workflows with a live
dependency graph, approval inbox, skills, MCP servers, and the Discord
gateway's settings and delivery queue.

```bash
agentos serve --port 4096
cd agent-studio && pnpm install && pnpm dev   # http://localhost:3000
```

See [`agent-studio/README.md`](agent-studio/README.md).

### Discord gateway

The server can connect to Discord as a bot. Authorized users get slash
commands (`/status`, `/workflows`, `/workflow`, `/workflow-cancel`,
`/approvals`, `/skills`, `/skill`, `/mcp`, `/help`), approval cards with Approve and Reject
buttons, chat with the agent in allowed channels, and notifications in a
notify channel. Notifications go through a durable outbound queue with
retries and dead letters, can be held during quiet hours and sent as one
digest, and use a message catalog that operators can reword.

```jsonc
"server": {
  "gateway": {
    "discord": {
      "application_id": "…",
      "public_key": "…",
      "bot_token": "…",
      "transport": "ws",                     // outbound socket, no public URL needed
      "guild_allowlist": ["…"],
      "channel_allowlist": ["…"],
      "user_bindings": [{ "user_id": "…", "principal": "operator" }],
      "notify_channel": "…",
      "quiet_hours": { "start": "22:00", "end": "07:00", "utc_offset": "+07:00" },
    },
  },
},
```

See [`docs/guides/configuration.md`](docs/guides/configuration.md) and
[ADR 0035](docs/adr/0035-message-gateway.md).

### Subagents

```jsonc
"agents": {
  "max_concurrent": 4,
  "max_depth": 2,
  "list": {
    "explorer": { "model": "anthropic/claude-haiku-4-5", "system": "Explore code; report facts tersely." },
    "reviewer": { "isolation": "git_worktree" },   // each run gets a throwaway worktree
  },
},
```

Delegation, messaging and MCP tools all go through the same permission
engine. An unattended agent never delegates or spawns unless the operator
allows it.

### Autonomous team workflows

`crates/agentos-team` runs a declarative team (per-agent model, isolation
and permission grants) against a validated plan (a task DAG with
acceptance criteria). Each task works in its own git worktree, results merge
into an integration branch (conflicts trigger bounded rework), gates check
the evidence (shell commands and a reviewer), a supervisor enforces stall,
deadline and rework budgets, and approvals are stored durably.

```bash
# over HTTP
curl -s localhost:4096/api/v1/workflows -d '{"team":{...},"plan":{...},"workspace":"/repo"}'
curl -s localhost:4096/api/v1/workflows/{id}/events
curl -s -X POST localhost:4096/api/v1/workflows/{id}/approvals/{fingerprint} -d '{"approved":true}'

# from the CLI, same durable store, no server required
agentos team run --team team.jsonc --plan plan.json --workspace <repo> --approvals deny
agentos team status --workspace <repo> [--workflow <id>]
agentos team approve --workspace <repo> --workflow <id> --fingerprint <fp> [--approved false]
```

See [`docs/architecture/autonomous-team-workflows.md`](docs/architecture/autonomous-team-workflows.md).

## Architecture

| Crate | Role |
|---|---|
| `agentos-core` | Domain contracts: messages, provider, tool and permission traits, state machine, events. No I/O. |
| `agentos-provider` | Anthropic and OpenAI-compatible streaming clients, retry, mock provider |
| `agentos-runtime` | The model-tool-model loop, permission enforcement, compaction, context budgeting, cancellation |
| `agentos-tools` | Built-in file, search, git and shell tools with workspace containment and an optional OS sandbox |
| `agentos-session` | Durable sessions: in-memory, SQLite and PostgreSQL backends |
| `agentos-memory` | Scoped conversational memory: standalone SQLite (FTS5) or a MemoryOS server, plus the agent's memory tools |
| `agentos-mcp` | Model Context Protocol client (stdio and HTTP, OAuth) with permission-bound tools |
| `agentos-codemode` | Code Mode: a sandboxed JavaScript runner over MCP tools |
| `agentos-skills` | `SKILL.md` discovery and progressive loading |
| `agentos-knowledge` | Hierarchical knowledge base: scopes, ingestion, search with citations |
| `agentos-multi` | Multi-agent runtime: registry, delegation, mailboxes, worktree isolation |
| `agentos-team` | Autonomous team workflows: plans, scheduling, gates, supervision, approvals |
| `agentos-eval` | Evaluation, benchmarking and quality gates |
| `agentos-identity` | Operator identity packages (`SOUL.md`) and presentation policy |
| `agentos-gateway` | Provider-neutral message gateway: commands, authorization, confirmations, message catalog |
| `agentos-gateway-discord` | Discord adapter: signature verification, gateway socket, slash commands, rendering |
| `agentos` | SDK facade: `Agent::builder`, policies, configuration |
| `agentos-server` | HTTP, SSE and WebSocket control surface (Axum) |
| `agentos-cli` | The `agentos` binary |

Dependencies point inward: `agentos` depends on the runtime, tools and
providers, which depend on `agentos-core`. The core defines contracts
without implementations, so every layer can be replaced in tests and by SDK
users.

Design properties:

- **Streaming first.** Model responses stream as typed events, and dropping
  the stream cancels the run and its request.
- **Permissions separate from execution.** Tools run only after a policy
  decision, and the default approval handler denies.
- **Durable state.** Sessions, executions, workflows, approvals and gateway
  deliveries survive restarts. Persistence failures never corrupt a
  model-visible conversation.
- **Workspace containment.** Path traversal and symlink escapes are
  rejected, writes are atomic, and shell and git run with filtered
  environments, bounded output, timeouts and process-group termination.
- **Sandboxing is opt-in.** The shell tool can run under macOS Seatbelt or
  Linux bubblewrap (`ShellConfig::sandbox`, off by default). Without it,
  external processes run with the host user's privileges; see the
  [threat model](docs/security/threat-model.md).

## Documentation

| Topic | Where |
|---|---|
| Configuration reference | [`docs/guides/configuration.md`](docs/guides/configuration.md) |
| Providers | [`docs/guides/providers.md`](docs/guides/providers.md) |
| Server and HTTP API | [`docs/guides/server.md`](docs/guides/server.md), [`docs/api/openapi.json`](docs/api/openapi.json) |
| In your editor (Zed, JetBrains) | [`docs/guides/editors.md`](docs/guides/editors.md) |
| Knowledge base | [`docs/guides/knowledge.md`](docs/guides/knowledge.md) |
| Evaluation | [`docs/guides/evaluation.md`](docs/guides/evaluation.md), [`docs/eval/`](docs/eval/) |
| Migrating from TOML | [`docs/guides/migration-jsonc.md`](docs/guides/migration-jsonc.md) |
| Architecture | [`docs/architecture/`](docs/architecture/) |
| Design decisions | [`docs/adr/`](docs/adr/) |
| Reliability and operations | [`docs/reliability/`](docs/reliability/) (runbook, failure modes, retry matrix) |
| Security | [`docs/security/threat-model.md`](docs/security/threat-model.md) |
| Discord gateway | [`docs/gateway/plan.md`](docs/gateway/plan.md), [ADR 0035](docs/adr/0035-message-gateway.md) |
| Config schema | [`docs/schema/agentos.schema.json`](docs/schema/agentos.schema.json) |
| Roadmap and milestone progress | [`plans/`](plans/) |

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

All three gates must pass before a change is merged. Agent Studio has its
own checks: `pnpm lint`, `pnpm exec vitest run` and `pnpm build` in
`agent-studio/`.

## License

MIT. See [LICENSE](LICENSE).
