# ADR 0011 — Skills and MCP tools: capability, untrusted content

## Context

Extensibility demands that agents can drive third-party capabilities while
the permission engine stays authoritative. Two surfaces are added: local
skills (SKILL.md) and MCP servers (stdio JSON-RPC client).

## Decision

- `agentos-skills`: discovery (workspace `.agents/skills` first, then
  `~/.agents/skills`; workspace wins name clashes), frontmatter parsing
  with fallbacks, and a read-only `load_skill` tool for progressive
  loading. The skill catalog is injected into the system prompt by the
  orchestrator (CLI), not hardcoded into the runtime.
- `agentos-mcp`: stdio client (initialize handshake, tools/list,
  tools/call) with per-call timeout; discovered tools become
  `McpToolAdapter`s exposed under qualified names (`mcp_<server>_<tool>`)
  to prevent collisions; every adapter is classified `ExternalProcess`,
  so MCP calls flow through the same permission engine, schema validation,
  timeouts and audit events as built-ins.
- Both sources' *content is data*: skill text and tool descriptions/
  responses are shown to the model but never grant execution rights.
  Provider/model errors from MCP `isError` results surface as tool errors.

## Consequences

- Unattended agents cannot execute MCP tools unless explicitly allowlisted
  (validated by the acceptance test: DenyAll default + explicit allow both
  exercised).
- MCP calls are serialized per server connection; servers that need
  concurrent calls become a revisit item, not a blocker.

## Revisit criteria

Streamable HTTP transport (Phase 5/6), MCP server capability (AgentOS
exposing its own tools to other applications), and resource subscriptions
if retrieval workloads appear.
