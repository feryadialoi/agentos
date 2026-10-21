# ADR 0003 — Permission model: policy and approval separated

## Context

Coding agents run dangerous operations. The spec requires ALLOW/ASK/DENY
decisions depending on tool identity, arguments, side-effect class, and
user rules, plus human-in-the-loop approval — while an unattended agent
must never auto-approve.

## Decision

Two independent traits in `agentos-core`:

- `PermissionPolicy::evaluate(&PermissionRequest) -> Decision` — fast,
  non-interactive classification (side-effect-based, map-based, or custom).
- `ApprovalHandler::request_approval(&PermissionRequest) -> bool` — resolves
  `Ask` decisions interactively (CLI prompt) or explicitly (AutoApprove /
  DenyAll).

Executor order per tool call: evaluate policy → emit
`ToolApprovalRequested` when asked → resolve via handler → execute or deny.
Denials surface to the model as `is_error` tool results, never as silent
drops.

## Consequences

- The library default handler is **DenyAll**: unattended runs are safe by
  construction. Interactive CLIs must deliberately install
  `InteractiveApproval` (or `--auto-approve`).
- Composability: `MapPolicy` overrides wrap any base policy
  (`SideEffectPolicy` default: read-only → allow, everything else → ask).

## Revisit criteria

Phase 2 adds session-scoped approvals and persistent rules; if rule
expression becomes rich (paths, commands, network destinations), split
`agentos-permission` out of core and add a rule-engine evaluation order.
