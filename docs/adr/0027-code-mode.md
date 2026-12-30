# ADR 0027: Code Mode — programmable MCP interface with a sandboxed QuickJS runtime

Date: 2026-10-25
Status: Accepted; in-flight asks are superseded by ADR 0037. Since 2026-12-30
the tools stand in the system prompt, one line each with their arguments, when
they fit in 12 KiB: looking them up first cost a model step per question. The
schemas still do not. See rules 7 to 9 in `docs/architecture/code-mode.md`.

## Context

Agents consuming MCP servers today get every tool schema expanded into the prompt
and one model round trip per tool call. With multiple servers this costs prompt
tokens and round trips linearly with tool count. AgentOS v0.8 makes a
programmable interface the default: the model writes short JavaScript that
discovers capabilities, inspects schemas, and orchestrates calls, receiving one
structured result.

Jev decisions (2026-10-25, model jev-1.14.0):

1. Execution engine: `jev_rank` over rquickjs/boa/wasmtime/deno_core/no-JS DSL
   ranked **rquickjs first (0.92)** — QuickJS-ng gives an ES2023 interpreter with
   built-in interrupt handler, memory limit, and stack limit; a tiny vendored C
   dependency; async runtime support with Promise integration for host bridges;
   and negligible build cost. Interpreter slowness is irrelevant for 10–80 line
   JSON-glue scripts. Rejected: deno_core (V8 build weight), wasmtime (runtime
   wasm-compile complexity), no-JS DSL (insufficient expressiveness per spec §6).
2. Interface shape: `jev_ask` noul=0.67 for **one runner tool** (`mcp_execute`)
   whose sandbox injects host bridges, plus a cheap read-only `mcp_discover`
   registry tool for lazy catalog discovery without executing code.

## Decision

- New crate `agentos-codemode`. Runs untrusted JS in an `rquickjs::AsyncRuntime`
  with: memory limit, stack limit, wall-clock deadline via interrupt handler,
  output size cap, and **no** standard-library I/O, process, network, or
  environment access. Host bridges `mcp.list/search/inspect/call` are injected
  functions; each one synchronizes back to the host and is permission-checked
  per underlying MCP invocation through the existing `PermissionPolicy` /
  `ApprovalHandler` stack. Credentials never enter the isolate.
- Default agent-facing tool surface: `mcp_execute` + `mcp_discover`.
  The existing direct `McpToolAdapter` path remains available behind
  `mcp.executionMode = "direct"` for compatibility.
- A single `agentos-mcp` client remains the only MCP client; Code Mode is a
  host-side bridge over it, never a second client.
- MCP instruction content and tool results are untrusted data; they are never
  injected anywhere, let alone into skills.

## Consequences

- Multi-step MCP workflows complete in one execution, one round trip.
- All security boundaries are host-enforced; generated code cannot elevate
  privileges beyond the session policy.
- Ask-pending approvals inside code execution surface as a permission denial to
  the generated code (fail-closed) unless the session policy auto-approves.
