# ADR 0024 — Eval CLI and CI tiers

(Jev-assessed: part of 0018–0023 consultation rounds)

## Context

Evaluation must be runnable locally, from CI, and at release time,
without making every PR pay for live-model trials.

## Decision

- CLI group `agentos eval` wired into the existing `agentos` binary
  (reuses the config/provider registry):
  - `agentos eval list` — enumerate registry scenarios by category;
  - `agentos eval run --scenario <id> | --suite <id> [--trials N]
    [--model provider/model] [--offline]` — execute + persist;
  - `agentos eval report --run <id>` — JSON or Markdown report from
    recorded artifacts;
  - `agentos eval compare --baseline <id> --candidate <id> [--policy
    <file>]` — regression gate resolution;
  - `agentos eval baseline promote --run <id>` — explicit only.
- CI tiers:
  - **Tier 1 (every PR)**: offline suite over MockProvider — grading
    lifecycle, limits, isolation, trace capture. No credentials.
  - **Tier 2 (scheduled/manual)**: live-model representative suites
    with explicitly-configured credentials and budget.
  - **Tier 3 (release)**: full suite + repeated trials + regression
    analysis against the promoted baseline; critical safety violations
    are independent blockers.
- Every live run carries a budget: max trials, wall time, tool calls
  and estimated-spend cap; scheduling stops at the cap and the report
  marks the run `budget_exhausted` (partial evidence, never presented
  as complete).

## Consequences

- Tier 1 gives regression signal on eval-system logic itself with zero
  spend; live comparisons are deliberate, budgeted actions.
