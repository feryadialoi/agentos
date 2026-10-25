# ADR 0033: Durable Workflow State — Dedicated `WorkflowStore`

Date: 2026-10-25
Status: Accepted

Consultation: Jev jev-1.14.0 (2026-10-25), noul 0.80.

## Context

Workflow state (workflow identity, plan, per-task states and
transitions, structured message log, gate results, approval records,
budgets, events) must be durable and recoverable independently of the
HTTP server. Existing durable surfaces:

- `SessionStore` (agentos-session): shaped for conversations —
  sessions → messages → runs. A task DAG does not fit without abuse
  (mirroring the DAG through message payloads).
- Server `persist` tables: server-owned execution/event storage; a
  workflow can run embedded without any server.

## Decision

A dedicated `WorkflowStore` trait inside `agentos-team`, with:

- `MemoryWorkflowStore` — tests, embedding, ephemeral execution.
- `SqliteWorkflowStore` — durable backend, following the `agentos-session`
  SQLite conventions (per-call connections from a pool, W-safe).

Trait verbs are DAG-shaped and recovery-first:

- `create_workflow` / `get_workflow` / `list_workflows`
- `record_task_transition(task, state)` — **persist-before-ack**: the
  engine records a transition before progressing the task.
- `current_state(workflow)` — recovery snapshot (all tasks + states).
- `record_message` / `list_messages` — coordination/audit log.
- `record_gate_result` / `list_gate_results`
- `record_approval` / `get_approval` / `list_pending_approvals` —
  durable, fingerprinted approvals (see ADR 0034).
- `record_event` / `list_events` — workflow event log with sequence
  numbers (replay source for the server surface).

Transitions are appended with a monotonic sequence; recovery replays the
last transitions into a state snapshot via `current_state`. In-flight
tasks found RUNNING at recovery are marked
`failed(interrupted_by_recovery)` by the supervisor — matching v0.5's
honest-restart semantics — and become rework/reassignment candidates
under the rework budget; side effects are never silently resumed.

## Alternatives rejected

- Snapshot-blob JSON payloads: loses transition/audit granularity and
  per-task queries; acceptable only as an internal encoding, not the
  durability model.
- Reusing server tables: couples an embedded workflow's durability to
  the server; the server is optional for SDK embedding.

## Consequences

- Two new tables' schema live in the crate (`workflows`, tasks, state
  transitions, messages, gates, approvals, events), keyed by workflow id.
- The server shares the same SQLite knob pattern as v0.5 when it binds
  the store (one pool, one writer serialization point).
