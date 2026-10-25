# ADR 0032: Artifact Integration via Task Branches and Sequential Merge

Date: 2026-10-25
Status: Accepted

Consultation: Jev jev-1.14.0 (2026-10-25), noul 0.89.

## Context

Parallel developing agents run in isolated git worktrees. Their output
must land in one integrable result on the parent repository with conflict
detection, single-owner rework on conflict, rollback, and a full audit
trail. The existing `isolation::create_worktree` produces **detached**
worktrees, and `remove_worktree` executes `git worktree remove --force`
unconditionally — today every child's changes are destroyed on cleanup.
That is acceptable for read-only subagents, disqualifying for parallel
developers.

## Decision

1. Each isolated task worktree is created with a **task-scoped branch**
   (`agentos/task-<task-id>`), not a detached head. Commits the agent
   makes inside its worktree land on that branch by default.
2. Integration = deterministic, sequential `git merge --no-ff` of each
   task branch into an integration branch (default
   `agentos/integration-<workflow-id>`), in task-completion order,
   driven by the integrator. Merge order only affects conflict surface,
   not correctness; three-way merge handles independent parallel edits.
3. On conflict: the integration transaction is rolled back
   (`git merge --abort`), and the conflicting task gets a **bounded
   rework task** re-executed alone against the integration branch
   (single writer, one worktree). Escalation after the rework budget.
4. Nothing is merged into the parent's working branch without passing
   the quality gates; the integrator advances the parent target
   (fast-forward or explicit commit) only on gate PASS.
5. Rollback at any point is `git branch -F`/`git reset` + worktree
   removal — every artifact is a git object, making history the audit
   trail. `remove_worktree` remains for cleanup **after** integration
   (or for discarded branches), never before export.

## Alternatives rejected

- Diff-export + patch-apply accumulation (`git diff` in worktree, then
  `git apply` in target): loses branch/commit semantics, drifts on
  interleaved edits, conflicts surface as failed applies that are hard
  to attribute, no per-task history.
- Marker-based file concatenation (agents must own disjoint files):
  restricts parallelism to non-overlapping file sets instead of
  non-overlapping hunks, and needs out-of-band ownership metadata.

## Consequences

- A worktree child must commit before completion for its artifacts to
  exist on the branch; uncommitted changes are exported as-is on the
  branch tip only if the agent commits. The executor's task prompt
  instructs agents to commit; the integrator detects "nothing committed"
  and reports a failed artifact handoff rather than silently dropping
  work.
- Merge conflicts detected hold evidence (conflicted paths) used to
  drive bounded rework, not silent retries.
