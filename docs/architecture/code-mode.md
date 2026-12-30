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
7. **Calls run together (2026-12-30).** `mcp.call` returns a promise, so
   `Promise.all` runs independent calls at the same time, at most 8 at once.
   Each is authorized on its own, and one approval card is shown at a time.
   A script ends only when every call it started has ended. A call used
   without `await` is an error that says so.
8. **Scripts that worked are kept (2026-12-30).** A script
   that worked and made at least 3 calls is kept by itself in `scripts/`
   beside the user's configuration file, named after the `about` the model
   gave it. `saved` runs it again. The names stand in the system prompt, so a
   job done before needs one short call and no new script. The 40 used last
   are kept, and none that holds a secret or was denied a call. A kept script has no rights of its own: each call in it is
   authorized like any other. Only for the person at the computer (chat,
   `run`, editor), not for `agentos serve`, where several people talk to the
   agent. Code: `crates/agentos-codemode/src/scripts.rs`.
9. **Few steps of the model (2026-12-30).** The connected tools stand in the
   system prompt with their arguments when they fit in 12 KiB, so nothing has
   to be looked up first; otherwise `mcp_discover` is the way to them.
   `mcp.all` runs calls together and puts a failure in the place of its
   result, so a script needs no code for that. This changes rule 2: one line
   per tool, never a schema.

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
