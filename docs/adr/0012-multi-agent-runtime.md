# ADR 0012 — Multi-agent runtime: delegating identities, not daemon peers

(Jev-assessed, 0.84)

## Context

Phase 5 adds more than one agent per process: a coordinator must split
repository work between subagent identities while keeping the permission
engine, turn budgets and audit trail authoritative.

## Decision

- New crate `agentos-multi`. An **identity** is an `AgentSpec` in an
  `AgentRegistry` (unique name, model/system/turn overrides, tool hints,
  isolation choice). Identities are static; every delegation instantiates
  a fresh child run.
- **Factory-driven construction**: `MultiAgentRuntime` spawns children
  through an `AgentFactory` that receives a `SpawnContext` (spec, resolved
  workspace, depth, parent-derived cancellation token, `ChildMailbox`).
  The crate stays behavior-agnostic; SDK users and the facade decide how
  real agents are composed.
- **Delegation from the model loop**: `delegate` tool (depth-carrying
  instances; a nested run at depth *d* spawns at *d+1*). `wait: true`
  returns the `ChildOutcome` (status, text, turns, tool_calls, usage,
  session id, outbox messages); `wait: false` returns a `child_id` which
  `delegate_status` can collect later. Delegation is
  `SideEffect::ExternalProcess`, so unattended agents never spawn unless
  the operator allows it.
- **Limits**: a shared semaphore caps concurrent child runs; `max_depth`
  bounds delegation chains; per-child turn budgets come from the spec
  factory. Exceeding depth surfaces as a tool error, not a panic.
- **Messaging**: bounded (64-entry) inbox/outbox per child run. Parents
  message detached children via their inbox; children answer through
  `send_message` onto their outbox, which is drained into the
  `ChildOutcome`; mail queued before the child starts building is seeded
  into its build context. Unwired receivers make sends fail fast —
  bounded queues never grow silently.
- **Cancellation**: every child derives its token from the delegating
  run; cancelling a parent propagates to children, and blocked child
  streams are interrupted by the executor's cancellation gates.
- **Isolation**: `Isolation::GitWorktree` creates a detached git worktree
  under `<workspace>/.agentos/worktrees/<name>-<uuid>` pointed at HEAD,
  and removes it after the run. Non-repos reject worktree isolation with
  a clear error. This sandboxing is *filesystem* only — no network or
  process sandbox (Phase 6/OBELISK do that).

## Consequences

- The coordinator acceptance test drives two independent delegations in
  one model turn; child outcomes land as ordinary `ToolResult` blocks,
  persisted to the coordinator session like any other tool call.
- Detached children whose handles are never collected are constraints:
  their tasks still run to completion, but their outcome is memoized only
  inside the runtime. Cleanup sophistication can grow in later phases.

## Revisit criteria

Remote/daemonized subagents, resumable detached children, priority
queues for the semaphore, and cross-runtime messaging (outbox → other
runtimes) once a second runtime shape exists.
