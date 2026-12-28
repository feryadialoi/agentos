# ADR 0054: Comparing AgentOS with Claude Code as whole programs

Date: 2026-12-28
Status: Accepted

Spec: `specs/harness-scoreboard.md`. Code: `crates/agentos-eval/src/versus/`.

## Context

The owner wants AgentOS to be a better harness than Claude Code and wants to know whether it is. The
eval engine (ADR 0018 to 0025) drives an agent it builds itself from the SDK. That agent has not the
prompts, project rules and tools of `agentos run`, and Claude Code cannot run inside it.

## Decision

**Both sides are programs.** `agentos run` and `claude -p` are started the way a person starts them, and
both print their events as JSON. `agentos run` got `--output-format json` for this, which other
programs can use too. The engine's project copies and graders are shared.

**Same model, same plan.** The difference that is left is the harness. AgentOS reaches the plan
through the `claude` program (ADR 0052), and what that costs in tokens stays on its account.

**No rights beyond the task.** Claude Code gets a list of allowed tools. Its permission checks are
never switched off, on either side.

**The report prefers silence to a wrong winner.** Few runs show only large differences, so it uses
Newcombe's interval, which holds for few runs, and otherwise says that no difference is shown. It has
no overall score.

**Tasks prove themselves.** Every task has a known solution, and CI checks that the graders reject the
untouched project and accept the solution. Four tasks are kept aside so that improvements are not
made for the tasks alone.

## Consequences

- A comparison costs plan limits and hours, so it runs by hand and never in CI.
- The tasks are in this repository. A model trained on it later could know them, and then they need
  replacing.
- `Usage` now says how much input came from the provider's cache.
