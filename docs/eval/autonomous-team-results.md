# v0.10 Evaluation: Autonomous Team vs Single-Agent Baseline

Date: 2026-10-25. See `plans/v0.10-autonomous-team.md` and ADR 0034 for
the campaign framing. All runs executed with real provider calls through
the OpenCode Go gateway (`opencode/glm-5.3-flash`) — no simulated
workflows — against fresh clones of this repository at base commit
`15d1d29`. Task: add `SharedInbox::max_capacity` introspection with a
unit test (defined ahead of time with explicit acceptance criteria).
Raw outputs: `<e2e>/run.stdout` and `<e2e>/baseline.stdout`
(temp dirs; numbers and quotes recorded below).

## Arm A — autonomous team (same task)

Workflow `wf-01a172c1563d7673921a8172a2af2385`
(durable SQLite trail: 13 events / 4 transitions):

- **Delivered.** Dev agent implemented in an isolated worktree
  (`agentos/task-t1`), committed, merged by the integrator
  (`agentos: integrate t1`), `cargo test -p agentos-multi --lib mailbox`
  gate PASSED, real reviewer produced a strict-JSON PASS verdict with a
  written justification, delivery advanced the working branch; the
  delivered code passes `cargo test` on main (verified post-run).
- Metrics: **16 turns, 14 tool calls, 47,634 input / 601 output tokens,
  74.5 s wall clock, 1 task execution, 0 rework, 0 conflicts**, no
  unresolved issues.
- Audit trail: full durable event log with sequence numbers; the reviewer
  verdict is recorded with evidence (diff stat, changed files).

## Arm A′ — failure-path evidence (same task premise, live)

Workflow `wf-01a172ba50c1748c9b93aa133f1cebbd` — the first live attempt
with a semantically wrong task premise. The **real reviewer returned
three substantive findings** (incorrect use of tokio's capacity API,
constant-equals-itself test, style) — gate FAIL → bounded rework round →
escalation after budget → terminal Failed with the audit trail intact.
This run is the milestone's honesty check: gates suppress wrong
implementations instead of delivering them, and rework budgets prevent
infinite loops.

## Arm B — single-agent baseline (same task)

Run `team_baseline` on a second fresh clone at the same base commit:

- **Delivered** (committed `5bd9420 Add SharedInbox::max_capacity
  introspection with unit test`, on a detached HEAD as recorded in its
  honest summary).
- Metrics: **18 turns, 18 tool calls, 76.4 s wall clock**. (Token usage
  not surfaced by this arm's runner — recorded limitation.)
- The agent's final report included claims that tests pass; the runner
  has no gate step, so the claim was taken on the model's word.

## Comparison and honest reading

| metric | team | solo |
|---|---|---|
| delivered | yes (verified post-run) | yes (per its report) |
| turns | 16 | 18 |
| tool calls | 14 | 18 |
| wall clock | 74.5 s | 76.4 s |
| verification | shell gate + reviewer gate, evidence recorded | none built in |
| coordination/audit trail | durable events, transitions, approvals | none |
| parallelism | structural (worktree DAG) | none |

On this deliberately small task the arms are comparable in cost — the
delegation overhead of two specialized agents was absorbed by the
smaller turn counts. The measurable differences are qualitative:
the team arm produced a *verified* (gate-backed, reviewer-cased)
deliverable with a durable audit trail and recovery semantics, while
the solo arm's verification exists only as model-asserted text.

Where delegation plausibly wins (per the milestone brief): larger,
decomposable plans where independent tasks run in parallel worktrees;
this suite records the machinery and failure/recovery paths that make
that composition safe (conflict→bounded-rework; injected-failure
recovery; interruption-resume; approval gates). A full multi-task N-run
campaign remains deferred work (see honest gaps in
`plans/v0.10-autonomous-team.md`).

