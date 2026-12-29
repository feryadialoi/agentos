---
title: Harness scoreboard
last_synthesized: 2026-12-28
sources: [specs/harness-scoreboard.md, ADR 0054]
---

# Harness scoreboard

## Purpose

Answers with numbers whether AgentOS or Claude Code is the better harness, in coding and in
everyday work, separately. Both run as whole programs on the same task with the same model,
plan, time limit and graders. It adds nothing to AgentOS itself.

## How it works

```bash
agentos eval versus --suite versus-coding          # shows how many runs, starts nothing
agentos eval versus --suite versus-coding --yes    # runs them, or goes on where it stopped
agentos eval versus-report versus-coding-claude-sonnet-5-6
```

Run it in a checkout of this repository, where the tasks are (`benchmarks/`).

- **Suites.** `versus-coding` (10 tasks) and `versus-everyday` (4). `versus-coding-final` and
  `versus-everyday-final` (2 each) are kept aside: run them only to check a result, never while
  improving the harness.
- **AgentOS side.** `agentos run --output-format json`, this very program, with the coding profile
  and a configuration of its own. `AGENTOS_USER_CONFIG=""` keeps the settings of the machine out.
- **Claude Code side.** `claude -p` with its own tools and prompts, project settings only, no MCP
  servers and a list of allowed tools. Its permission checks stay on. When it loads a plugin or MCP
  server of the machine, the comparison stops. Plugins marked `builtin` are part of the program.
- **One run** gets a fresh copy of the project. The sides take turns, one run at a time.
- **Not counted:** the plan's limit, the login, a failing service. Such a run is done again. A
  time limit counts as a failure.
- **On disk:** `.agentos/eval/versus/<name>/` with `plan.json`, `runs.jsonl`, `traces/` and
  `report.md`. Another version of a task or program needs another `--name`.
- **The report** names a winner only when the 95 % interval of the difference leaves out 0. It
  compares time and tokens only on tasks both solved every time, and calls a side cheaper only from
  10 runs per side on.

**A task** is a manifest in `benchmarks/versus/` with `"agent": {"kind": "versus"}`. It can have
earlier `messages`, a `setup` script, hidden tests (`overlay` of a `command` grader) and a limit on
`tool_calls`. `fixture.fails` names the command the task says fails. Each needs a known solution in
`fixture-solutions/`; `crates/agentos-eval/tests/versus.rs` checks all of them in CI.

## Configuration

`--model` (full id), `--trials` (3), `--only`, `--name`, `--max-runs`, `--max-tokens`, `--yes`. Needs a
signed-in `claude`. The runs use the plan's limits.

## Failure modes

- **A task that tells the agent something wrong.** In the pilot `cargo test` passed although the
  task said it failed. AgentOS said so and changed nothing. Since then `fixture.fails` is checked.
- **3 runs per task show only large differences:** with 10 tasks, 100 % against about 83 %.
- **Tokens of AgentOS** include what its connection through the `claude` program costs. It starts
  a new one for every message of a conversation.
- **A run that hits its time limit** has no token count.
- **Intervals were wrong** in all eval reports until 2026-12-28, too wide and shifted up:
  `wilson_interval` divided by the number of runs twice. Tokens of cancelled eval runs were counted several times.

## Source pointers

- `crates/agentos-eval/src/versus/`: `mod.rs` (schedule, resume), `side.rs` (both programs),
  `report.rs`, `program.rs`. `crates/agentos-cli/src/versus_cmd.rs`; `main.rs`: `print_json_events`.
- `benchmarks/versus/`, `benchmarks/.suites.jsonc`.

## Related

[Evals and verification](evals-and-verification.md), [Coding harness](coding-harness.md),
[Claude subscription](claude-subscription.md), ADR 0054.
