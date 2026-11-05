# ADR 0036: MCP tool policy — layered rules for sandboxed tool calls

Date: 2026-10-30
Status: Accepted; the sandbox ask-clamp, the outer `mcp_execute` ask, and the
read-only pass under a `deny` default are superseded by ADR 0037.
Supersedes the blanket wiring in ADR 0027's "permission-checked per underlying
MCP invocation" clause with a dedicated MCP policy surface.

## Context

Code Mode (ADR 0027) funnels every underlying MCP invocation through one
`McpCallGate`, which today re-uses the *session* `PermissionPolicy` built for
built-in tools. Three failures fall out of that reuse:

1. **No vocabulary.** The policy decides per flat tool name (`shell`,
   `read_file`). MCP tools have a two-part identity — `server.tool` — and 56
   of them can arrive from one server. A config that wants "trust gateos,
   gate playwright" has no form to say so.
2. **Wrong denominator for approvals.** The outer `mcp_execute` ask mints
   `mcp_execute → allow` for the session. Because the sandbox's fail-closed
   rule lets *allowed* outer executions run every inner call, "Always allow"
   on one card silently grants every server in the config for the session —
   the operator saw one button, agreed to dozens of tools.
3. **Class noise.** Remote tools run unclassified conservatively as
   `ExternalProcess`; jev health (read-only) therefore asks — and from inside
   the sandbox, `Ask` is a denial. The first real request
   (`check jev health`) died without ever reaching a human decision.

## Decision

**One resolver, two planes.** MCP tool decisions live in a dedicated policy
type (`McpToolPolicy`) consulted only by the Code Mode gate; the session
policy stays flat over built-in tool names.

**Config surface** — `[permissions.mcp]`, four rule planes, strict precedence:

```jsonc
"permissions": {
  "default": "ask",
  "mcp": {
    "default": "ask",                  // unmatched tools
    "servers": { "gateos": "allow" },  // whole server namespaces
    "tools":   {                       // exact ids or `server.prefix_*` flags
      "gateos.jev__jev_health": "allow",
      "gateos.crm_*": "deny"
    }
  }
}
```

Precedence, first match wins: **exact id → longest `*_` flag → server rule →
`mcp.default`**. An unmatched tool falls to the session default, except
`ReadOnly` classified tools, which auto-allow — symmetric with built-in read
tools that already skip asks. Every rule decision and the fallback resolve
through one clamp when in-flight: **`Ask` ⇒ `Deny`** (unchanged from
ADR 0027; a sandboxed isolate cannot take an interactive approval; interactive
asks belong to the *outer* `mcp_execute`/direct-tool asks that already work).

- `servers` keys are validated against configured MCP server names at agent
  assembly; an unknown name loads and logs a warning instead of silently
  never matching (typo = loud, not quiet).
- Decision strings keep the existing `allow | ask | deny` spelling

**Informed outer asks.** The permission card for `mcp_execute` lists
`Tools: <ids>` — the tool ids declared by the script's `mcp.call("id", …)`
literals in source order (deduplicated). The operator now sees what one
"Always allow" covers. Recorded session approvals still key on the outer
tool name; shrinking them to per-id minting is deferred with the resumable
sandbox (below), because per-id session memory without in-flight asks has no
way to ask again for newly seen ids.

**Direct mode unchanged.** `executionMode = "direct"` adapters gate through
the session policy exactly as before; this ADR scopes the Code Mode gate.

## Consequences

- Operators can express trust per server or per tool; read-only probes work
  without ceremony; side-effecting remote tools still prompt — outside the
  sandbox, where a human can answer.
- Policy review is local: the gate resolver is a pure function over (id,
  class, rules), exhaustively testable without an isolate.
- Known deferred gaps: session approvals for inner ids stay coarse (v2), and
  the resumable sandbox (`in-flight Ask` → park → interactive prompt →
  resume) is its own milestone; until then `Ask` remains deny-in-sandbox.
- `needs-auth` servers install no tools, so auth state is outside the
  policy's lexicon by construction.
