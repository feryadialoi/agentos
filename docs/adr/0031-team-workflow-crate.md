# ADR 0031: Workflow Orchestration as a New `agentos-team` Crate

Date: 2026-10-25
Status: Accepted

Consultation: Jev jev-1.14.0 (2026-10-25), noul 0.80.

## Context

v0.10 turns AgentOS from single-agent primitives into an autonomous-team
runtime: declarative team config, workflow plans, a dependency DAG
scheduler, durable task state, structured inter-agent communication,
artifact integration across parallel worktrees, quality gates, bounded
rework, supervision, and approvals. `agentos-multi` already provides the
subagent primitives (registry, delegate/spawn, bounded mailboxes, worktree
isolation, `ChildOutcome`) and is correct as-is; the milestone explicitly
forbids rebuilding working infrastructure.

## Decision

A new workspace crate, `agentos-team`, layered **on top of** the existing
primitives rather than extending `agentos-multi` in place:

```text
agentos-team → agentos-multi / agentos → agentos-core
```

`agentos-team` owns the workflow namespace: `TeamConfig`/`WorkflowPlan`
spec types, task state machine, `WorkflowStore`, scheduler, structured
message envelopes, integration, gates, supervisor, approvals, and
workflow events. `agentos-multi` remains pure primitives, unchanged in
behavior except for a minimal isolation extension (see ADR 0032).

## Alternatives rejected

- Extend `agentos-multi` in place — the crate is deliberately small and
  gadget-free; workflow concerns would triple its surface and couple
  scheduling policy to spawn mechanics.
- Put orchestration in the `agentos` SDK facade — the facade is the SDK
  composition layer; embedding a runtime inside it would invert the
  dependency direction and complicate embedding users who do not want
  multi-agent features.

## Consequences

- `agentos-team` depends on `agentos`, `agentos-multi`, `agentos-session`
  (for optional per-agent session persistence), and `agentos-core`.
- Server and CLI bind workflow events/executions through the new crate,
  exactly like they bind single runs today.
- Dependency-direction rule of ADR 0001 is preserved.
