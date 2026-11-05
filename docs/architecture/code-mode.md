# Architecture: Code Mode MCP (AgentOS v0.8)

Status: implemented in `crates/agentos-codemode` (ADR 0027).

## Why

Direct MCP consumption expands every tool schema into the prompt and pays one
model round trip per call, scaling linearly with connected tool count. Code
Mode replaces the agent-facing interface with a small programmable surface so
the model orchestrates multi-step workflows in one execution.

## Shape

```text
Agent Runtime (executor)
   └─ ToolRegistry
        ├─ mcp_discover  (ReadOnly)      ← lazy catalog entry point
        └─ mcp_execute   (ExternalProcess)
              │  trusted code below — generated code never reaches here
              ▼
        Sandbox (rquickjs / QuickJS-ng, dedicated worker thread)
              │  script sees only: mcp.{list,search,inspect,call}, JSON, ES2023
              ▼
        Bridge router (tokio task)
              ├─ McpCallGate  ← MCP tool policy; Ask ⇒ park, ask a human
              ├─ catalog memo (first discovery cached per execution)
              ▼
        agentos-mcp::Client (stdio | streamable HTTP)   ← the only MCP client
```

## Rules encoded in the implementation

1. **Single client.** `agentos-mcp` remains the only MCP client. The bridge is
   a host-side router, not a client.
2. **No prompt expansion.** Nothing registers per-tool adapters with the
   model unless `mcp.executionMode = "direct"` is set (compatibility path).
3. **In-flight approvals (ADR 0037).** `Decision::Ask` parks the script on the
   run's approval path until a human answers. A refusal, or no approval path
   at all, throws `permission_denied`. Denial is data (thrown `McpError`), not
   a crash.
4. **No credential visibility.** Server env values interpolate `${VAR}` at
   spawn time; nothing secret is present in a resolved configuration snapshot
   or in the JS realm.
5. **Constrained aggregation.** `max_output_bytes` truncates oversized final
   results and flags it; scripts are expected to aggregate, not to dump raw
   server payloads into context.
6. **Untrusted data.** MCP responses only ever re-enter host code as JSON
   strings through the envelope; no content is interpreted as instructions by
   the runtime.

## Budgets (default; `[code_mode]` in agentos.jsonc)

| Limit | Default |
|---|---|
| JS execution (`timeoutSeconds`) | 30 s, excluding time parked in host calls such as gate authorization and MCP calls (watchdog adds a 2 s unblock grace) |
| Heap (`memoryBytes`) | 64 MiB (engine-enforced) |
| Stack (`stackBytes`) | 768 KiB (engine-enforced) |
| Serialized result (`maxOutputBytes`) | 64 KiB (truncating) |
| `console.log` records | 32 rotating, returned in metadata |

## Tracing

`agentos_codemode` debug spans record duration, bridge calls, underlying MCP
calls, permission denials per execution, and truncation state. Underlying MCP
client trace target `agentos_mcp` keeps per-call structure. No tool arguments
or credentials are recorded at this layer.

## Demo workflow (skills + code mode)

```text
task → runtime loads relevant SKILL.md catalog → model selects skill
     → mcp_execute script: mcp.search → mcp.inspect → mcp.call(...)
     → aggregated result returned in one workflow execution
```

The skill contributes strategy only; every tool call inside the sandbox is
authorized against the same session policy as though the agent had driven it
directly.
