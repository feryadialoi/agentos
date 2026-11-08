# Autonomous Team Workflows (v0.10)

Status: core complete. ADRs 0031–0034.

This document describes the v0.10 layer: autonomous engineering teams
planning, executing, integrating, verifying, and delivering work as a
coordinated multi-agent workflow.

## The namespace map

```text
crates/agentos-team        the workflow namespace (ADR 0031)

  spec.rs        declarative team config (JSONC, ADR 0016): agents
                 (role/model/isolation/permissions), workflow policy
                 (concurrency, rework budget, timeouts, approvals),
                 gates. No role is hardcoded — any team shape composes.
  plan.rs        WorkflowPlan + deterministic validation (unique ids,
                 existing deps, acyclicity, registered roles, non-empty
                 acceptance criteria). The planner agent drafts JSONC;
                 validation is pure code before anything executes.
  state.rs       task state machine (PENDING→READY→ASSIGNED→RUNNING with
                 BLOCKED/FAILED/COMPLETED/CANCELLED) and workflow
                 phases (Planning→Execution→Delivery→terminal).
  store.rs       WorkflowStore trait: persist-before-ack transitions,
                 messages, gate results, approvals, events with durable
                 sequence numbers. Memory + SQLite backends (ADR 0033).
  comm.rs        structured envelopes (AgentMessage): kind, from, to,
                 task_id, correlation_id, timestamps, typed payloads.
  executor.rs    per-round task workspaces: task branches
                 (`agentos/task-<id>[-r<n>]`) cut fresh per round; round
                 N>1 bases off the integration tip (ADR 0032).
  integrate.rs   Integrator: merges task branches into
                 `agentos/integration-<wf>` (–no-ff), evidence-able
                 conflicts (paths), ancestor-checked delivery, rollback.
  gates.rs       evidence-backed gate evaluation (shell runner +
                 reviewer gates); failures grant bounded rework or
                 escalate, never loop.
  approvals.rs   durable fingerprinted approvals (SHA-256 over
                 workflow+kind+action); deny-all default; HTTP polling.
  supervisor.rs  deterministic policy supervision (ADR 0034): budgets,
                 stall/deadline sweeps, bounded rework decisions,
                 escalation. No model calls.
  engine.rs      the driver loop: promote→supervise→integrate→dispatch→
                 deliver. Durable, idempotent, recovery-safe.
  events.rs      WorkflowEvent enum + broadcast bus (server SSE-surface).
```

Subagent primitives (spawn, bounded mailboxes, worktree creation) are
`agentos-multi`'s, reused — not rebuilt.

## Execution model

1. **Planning** — a plan (from a planner agent or operator) validates
   against the team config; one illegal construct aborts before any
   model call.
2. **Execution** — the engine promotes tasks when dependencies are
   terminal-success, dispatches Ready tasks to role agents (bounded by
   `maxConcurrent`), each in its own worktree for developing roles.
   Children run through the multi-agent runtime (permission engine,
   turn budgets); role permissions come from the team config only —
   prompt text cannot grant capabilities.
   Completed work integrates deterministically; merge conflicts become
   single-owner rework rounds off the integration tip.
3. **Delivery** — final gates (shell evidence + reviewer verdicts) run
   against the integrated tree; PASS + approval advances the working
   branch (`git deliver_to_branch`) — ancestor-checked, audit-able.
  FAIL grants bounded rounds (supervisor budget), then escalates via a
   durable approval request; budget exhaustion fails the workflow.

## Recovery

State persists before acknowledgment. `Engine::resume` rebuilds the
engine from the store snapshot; RUNNING tasks are marked exactly
`interrupted_by_recovery` (honest failure, v0.5 semantics) and re-enter
supervision (bounded rework). Interrupted side effects never silently
resume.

## Observability

Every transition, message, gate, approval, integration outcome writes a
durable event with a store-assigned sequence number. The server exposes:

```text
POST   /api/v1/workflows                            start (plan+team+workspace)
GET    /api/v1/workflows                            list
GET    /api/v1/workflows/{id}                       snapshot (tasks+report)
GET    /api/v1/workflows/{id}/events                ordered durable replay
POST   /api/v1/workflows/{id}/approvals/{fingerprint}   approve|deny
POST   /api/v1/workflows/{id}/cancel                cancel live engine
```

Approvals over HTTP are durable and fingerprinted; the engine parks and
polls until an operator decides. Every approval wait (delivery, task
retry) races the workflow's cancellation token: a cancel ends the wait
at once, closes the parked request durably as cancelled
(`ApprovalDecision.cancelled = true`, authority `workflow-cancelled`,
neither approved nor rejected), and the workflow ends `Cancelled` with
its usual terminal event. A later decision on that request, over HTTP
or a gateway button, is refused with 409 `approval_cancelled`.

## What this layer deliberately does NOT do

- No Agent Studio/UI (server endpoints are the surface).
- No PR management products (git branches and delivery are the contract).
- No Sprint planning, no Jira-specific workflows.
- No new memory/knowledge subsystems: per-role access flows through the
  factory's `RoleAgentEnhancer` hook, so Skills/KB/Code-Mode MCP attach
  per role using their existing subsystems.
