# ADR 0030: MCP Resource Integration for Knowledge

Date: 2026-10-25
Status: Accepted

## Context

v0.8 delivered an MCP client (transports, capabilities, prompts/resources
hardening, ADR 0028) but nothing AgentOS-side *exposes* knowledge against
MCP — meaning external MCP clients (any editor, IDE, or agent) can reach
the Knowledge Base only by importing the documents. The v0.9 spec asks for
exposure through MCP Resources with the same authorization model as
native retrieval, and no leaking of private knowledge onto an MCP
connection merely because a client connected.

## Decision

`agentos-knowledge-mcp` — a minimal stdio MCP server binary (JSON-RPC 2.0,
line-delimited, the same dialect as the fake test server used by
`agentos-mcp`). Methods: `initialize`, `ping`, `notifications/initialized`
(no-op), `tools/list` (empty; the server has a resources-only surface),
`resources/list`, `resources/read`, `resources/templates/list`.

- Resource URIs: `agentos-kb://<doc-id>`, section reads via
  `agentos-kb://<doc-id>#<anchor>`.
- Authorization: the invocation context (cwd/workspace/project flags +
  HOME) is resolved **once** into a KnowledgeContext at startup. Listing
  and reading see only those scopes; foreign projects are absent by
  construction, not filtered per request. No MCP client flag can widen
  scope — the same resolution that governs native tools governs them.
- Content is framed untrusted-data on read, so any downstream agent
  consuming KB resources inherits the injection boundary (ADR 0011/0029).

## Consequences

- MCP clients connect with no extra configuration in AgentOS configs;
  invocation flags (`--cwd`, `--project-*`) define the visible scope set.
- Per-connection (not shared) servers: gRPC-style connection-sharing and
  listChanged notifications stay out until consumers ask.
- `tools/list` is an honest, empty list: the Knowledge Base exposes no
  MCP tools — document mutation flows through the CLI and the approval
  gate, under AgentOS's own permission engine.
