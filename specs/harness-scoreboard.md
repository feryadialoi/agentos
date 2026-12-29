# Harness scoreboard

Measures whether AgentOS is a better harness than Claude Code, in coding and in everyday work,
separately. 兴来大人 on 2026-12-26: "i want a smart harness that compete and better than the anthropic".
Status: approved on 2026-12-28. Built up to the pilot of 4 runs; the first comparison has not run.

Both sides get the same model, plan, project copy, prompt, time limit and graders. What is left is
the harness: tools, prompts, context and checks.

Found on 2026-12-28, not assumed:

- `crates/agentos-eval` already has isolated project copies, graders, traces and comparison. It can only
  drive AgentOS itself, with a mock or a model over HTTP. It cannot start another program or use the
  Claude plan.
- The coding tasks in `benchmarks/live` are small: 158 to 632 lines each. Sonnet may solve them all on both
  sides, and then the success rate says nothing.
- With 18 runs per side, 100 % is shown to be better only than 78 % or less. With 60 runs it is 92 % or less.
- A run of `claude` with all permission checks off was refused by the safety check on this Mac on 2026-12-27.
  This spec does not use that mode.

## Diagrams

One scenario, two sides, the same graders:

```mermaid
flowchart LR
    scenario["Scenario<br/>prompt, project, time limit"] --> a["agentos<br/>in its own copy"]
    scenario --> b["claude-code<br/>in its own copy"]
    plan["Same model id<br/>on the Claude plan"] --> a
    plan --> b
    a --> graders["Graders<br/>files and final answer only"]
    b --> graders
    graders --> runs[("Results and traces")]
    runs --> report["Report per suite"]
```

What the report may say about a suite:

```mermaid
flowchart TD
    runs["All runs of a suite"] --> interval{"Does the 95 % interval of the<br/>difference hold 0?"}
    interval -->|no| winner["Names the side with the<br/>higher success rate"]
    interval -->|yes| none["No difference shown"]
    none --> cost{"Tokens and time both at least<br/>10 % lower for AgentOS?"}
    cost -->|yes| cheaper["AgentOS wins on cost"]
    cost -->|no| nothing["No winner"]
```

From 10 runs per side on, the report also says when a suite is too easy (R-012).

## Requirements

### Same conditions

- R-001: A scenario can be run by two sides: `agentos` and `claude-code`. Prompt, project copy, time limit
  and graders come from the scenario and are the same for both.
- R-002: Both sides use the same full model id on the Claude plan. The report names the id and the
  versions of AgentOS and Claude Code.
- R-003: Both sides run as they come: no personal settings, instructions, hooks, skills, plugins, MCP
  servers or memory. A project's own rules are there for both, as `AGENTS.md` and as `CLAUDE.md` with the
  same text.
- R-004: Each side may only read, search and change files in its copy and run commands there. For Claude
  Code this is a list of allowed tools; its permission checks are never switched off.
- R-005: The graders look at the resulting files and the final answer, never at which side it was. No model
  is a judge.
- R-006: The runs of a scenario alternate between the sides, one at a time.
  Why: the service answers faster at some hours than at others, and that must hit both sides.
- R-007: A run that ends because the plan's limit is reached, the login is gone or the service fails is
  not counted and is repeated later. A time limit counts as a failure.

### What is measured

- R-008: `versus-coding` and `versus-everyday` are two suites. No number mixes them.
- R-009: Per side: success rate with its 95 % interval, median time, tool calls, failed tool calls, and tokens
  split into new input, cached input and output.
- R-010: The difference in success rate is shown with its 95 % interval. When that interval holds 0, the report
  says "no difference shown" and names no winner.
- R-011: Time and tokens are compared only on scenarios that both sides solved in every run.
- R-012: When both sides solve at least 90 % of a suite, the report says that the suite is too easy to
  compare success. It says that, and that a side is cheaper, only from 10 runs per side on.
- R-013: The report lists every failed run with its side, the grader that failed and the path of its trace.

### Fair tasks

- R-014: A scenario is fixed before any side runs it. Changing one afterwards makes a new version, and runs of
  different versions are not compared.
- R-015: Every scenario has a check that its graders fail on the untouched project and pass on a known good
  result, and that what the task says fails does fail.
  Why: in the pilot one task claimed a failing test that passed.
- R-016: Improvements of AgentOS are not tuned on these scenarios alone: 4 scenarios are kept aside and run only
  for a final comparison.

### Spending

- R-017: The program prints the number of runs before it starts, and starts only with `--yes`. It stops when a
  given number of runs or tokens is reached, and a later start goes on where it stopped.

## Scenarios

`versus-coding`: the 6 that exist (bugfix, cross-module, multifile, refactor, navigation, opsqueue repair) and
6 harder ones:

| Scenario | What it tests |
|---|---|
| A bug whose error appears two crates away from its cause | tracing |
| A change that touches 12 files, 3 of them only found by the compiler | completeness |
| A rule in a subfolder's `AGENTS.md` that the task does not mention | project rules |
| A test output of 5,000 lines with the reason in the middle | long output |
| A server that must run while it is tested | background work |
| A task whose first obvious fix breaks another test | checking its own work |

`versus-everyday`:

| Scenario | What it tests |
|---|---|
| Use a detail said 30 messages ago | recall in a long conversation |
| Answer a simple question with files present that are not needed | no needless tools |
| Find an answer spread over 8 documents that partly disagree | research |
| The person changes the request in the second message | following a correction |
| A check that cannot be run | honest report of what was not done |
| Summarise a log of 20,000 lines | long input |

4 of these 18 are the ones kept aside (R-016), 2 per suite.

## Success criteria

- SC-001: AgentOS wins a suite when its success rate is shown to be higher (R-010).
- SC-002: Where neither is shown to be better, AgentOS wins on cost when its median tokens and its median time
  are both at least 10 % lower (R-011).
- SC-003: The report says plainly when Claude Code wins.

## Order

1. The `claude-code` side, the Claude plan for the `agentos` side, and the report (R-001 to R-013, R-017), tested
   without a real model.
2. The 12 new scenarios with their checks (R-014, R-015).
3. A pilot of 4 runs, to measure tokens and time per run. 兴来大人 sees the numbers and decides about the rest.
4. First comparison: 14 scenarios, 3 runs per side, 84 runs, with Sonnet.
5. The result decides what to improve. For a close result: more runs, up to 10 per side.

## Known limits

- 3 runs per scenario show only large differences. That is enough to find weak spots, not to claim a small lead.
- AgentOS reaches the plan through the `claude` program and starts a new one after compaction. This can cost it
  extra tokens that belong to the connection and not to the harness.
- The runs use the same plan limits as 兴来大人's own work.
- Results hold for the model used. Another model needs its own comparison.

## Not included

- Discord, reminders and memory across conversations: Claude Code has no counterpart to compare with.
- AgentOS with CodeOS, SpecOS and a finish check. It is the setup 兴来大人 really uses, and a third side for later.
