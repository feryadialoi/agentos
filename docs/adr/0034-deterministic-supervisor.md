# ADR 0034: Deterministic Supervisor: Policy Code over Observable State

Date: 2026-10-25
Status: Accepted

Consultation: Jev jev-1.14.0 (2026-10-25), noul 0.91.

## Context

The supervisor monitors workflow progress, detects stalls, reassigns
recoverable tasks, enforces budgets/deadlines, drives integration,
enforces bounded rework, and decides completion — continuously, over a
running multi-agent workflow. AgentOS is provider-neutral and
provider-agnostic execution is a hard requirement; using LLM judgment
inside the supervisor loop would make supervision nondeterministic, hard
to audit, cost-bearing on every tick, and provider-dependent.

## Decision

The supervisor is deterministic policy code over the `WorkflowStore`'s
observable state. It uses **explicit declared policies**, not heuristics
or model calls:

- `SupervisionPolicy` (from the team config): per-task max retries /
  rework rounds, per-task deadline, workflow token/input budget, stall
  timeout (no message from a RUNNING task), and escalation target.
- Stall detection compares wall-clock and per-task message activity —
  not model agreement.
- Retries/rework are counted in state transitions; a task exceeding its
  budget moves to `BLOCKED`/`FAILED → escalation`, never a soft loop.
- Completion is decided by the task state machine (all terminal,
  gates passed) — not by model answer.

LLM judgment remains inside the roles that need it: planning (drafts the
DAG, validated deterministically in code), reviewing (reviewer produces
structured findings that the supervisor counts), and inside role agents.
The wizardry stays in roles; the runtime stays a state machine.

## Consequences

- Supervision is testable offline: no provider, no network, mock time.
- Integration and rework orchestration have zero provider dependency.
- Auditable: every automatic transition carries a policy-name string and
  evidence pointer in the transition's detail.
