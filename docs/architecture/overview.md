# Architecture Overview

> Phase 1 snapshot. The structure below describes what exists today plus
> the committed direction for the next phases.

## System context

AgentOS is consumed three ways, all through the same application-level API:

1. **Rust SDK** — `agentos::Agent::builder()` produces an embeddable agent.
2. **CLI** — `agentos` binary drives the same SDK.
3. **Server** (Phase 3) — an Axum surface over the same engine.

```text
┌─────────────┐   ┌──────────────┐   ┌───────────────┐
│  CLI (clap) │   │ SDK embedder │   │ HTTP server   │
└──────┬──────┘   └──────┬───────┘   └───────┬───────┘
       └──────────── all target Agent (SDK facade) ─────────────┐
                                                                │
        ┌───────────────────────────────────────────────────────▼────┐
        │ Executor (agentos-runtime): model-tool-model loop,         │
        │ permission enforcement, bounded tool concurrency,          │
        │ cancellation, turn limits                                  │
        └───────┬───────────────────────┬────────────────────────────┘
                │                       │
      ┌─────────▼────────┐    ┌─────────▼─────────────┐
      │ dyn Provider      │    │ ToolRegistry (dyn Tool)│
      │ anthropic / mock  │    │ read_file, list_files, │
      │ + Retrying wrapper│    │ shell                  │
      └─────────┬────────┘    └─────────┬─────────────┘
                │                       │
          provider APIs            tool execution context
                                (ToolContext: workspace, CancellationToken)
```

## Layering rules

| Crate | May depend on | Never depends on |
|---|---|---|
| agentos-core | (leaf: serde, tokio-util, futures) | anything AgentOS |
| agentos-provider | core | runtime, tools, CLI |
| agentos-tools | core | providers, runtime |
| agentos-runtime | core, tools (registry impl) | providers, CLI |
| agentos | all above | CLI |
| agentos-cli | agentos | (leaf) |

`agentos-core` carries the *contracts* (traits, normalized model types,
events, state machine). Implementations register at the edges. This is why
tests run entirely on the deterministic mock provider.

## The execution loop

```text
user input → [messages] → provider.complete_stream(request)
    stream deltas → AgentEvent::ModelResponseChunk
    terminal Completed(ModelResponse)
        ├─ no tool_uses → final text, RunCompleted
        └─ tool_uses → per call:
              permission policy → Allow / Deny / Ask
              Ask → ApprovalHandler (interactive or unattended policy)
              allowed calls executed concurrently (buffer_unordered,
              schema-validated, timeout, child cancellation token)
              → ToolResult blocks (errors stay is_error=true)
              → next model request
```

Key semantics:

- **Cancellation**: a `CancellationToken` threads through the loop; tools get
  a child token; the run-level loop re-checks the token between turns.
- **Backpressure**: events flow over a bounded mpsc channel; a slow consumer
  slows the run, a dropped consumer never stops it (silently unobserved).
- **Turn limits** enforce progress guarantees; a run that keeps calling
  tools fails with `MaxTurns` rather than running forever.
- **Failures of tools** reach the model as `is_error` results — never
  silently converted into successes.

## State machine

Transient execution state (`Created → Ready → Running ⇄ WaitingForTool /
WaitingForApproval → Completed/Failed/Cancelled`) is validated through
`AgentState::transition`; invalid transitions are internal errors. Persisted
session state is a separate concern (Phase 2 storage layer).

## Policy vs mechanism

| Mechanism | Policy |
|---|---|
| Tool execution | `PermissionPolicy` + `ApprovalHandler` |
| Model invocation | provider selection / model routing (Phase 2+) |
| Context storage | compaction strategy (Phase 4) |
| Agent spawning | delegation rules and global limits (Phase 5) |

## Event model

Typed `AgentEvent` values cover run/turn lifecycle, model streaming, tool
requests/approvals/executions. Durable lifecycle persistence is deliberately
**not** an event-bus concern (Phase 2 writes explicit storage records).
Telemetry (OpenTelemetry) is planned Phase 4 on top of the same events.
