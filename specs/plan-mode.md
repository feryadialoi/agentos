# Plan mode

Plan mode in `agentos code` ends in a spec with tasks, and each task counts as done only when it is proven. Asked by
兴来大人 on 2026-12-29: "plan is like spec-kit, like SpecOS, so having tasks items there to works on, also
verification perhaps still as skill or else but better action". The approach was approved on 2026-12-29 and built the
same day.

Before this, plan mode only refused changes, and what was planned was lost in the conversation.

## Diagrams

The way of one plan:

```mermaid
stateDiagram-v2
    [*] --> Planning: person picks Plan
    %% ST-001
    Planning --> Review: the model hands in the spec
    %% ST-002
    Review --> Planning: person asks for changes
    %% ST-003
    Review --> Working: person approves and picks a mode
    %% ST-004
    Working --> Working: a task is proven and ticked
    %% ST-005
    Working --> Done: every task is ticked
    Done --> [*]
```

One task:

```mermaid
sequenceDiagram
    participant Model
    participant AgentOS
    participant SpecOS
    actor Person

    Model->>AgentOS: finished with T-002
    AgentOS->>SpecOS: check the requirements of T-002
    alt they pass
        SpecOS-->>AgentOS: pass
        AgentOS->>AgentOS: ticks T-002 in the spec
        AgentOS-->>Person: 2 of 5 tasks done
        AgentOS-->>Model: go on with T-003
    else they fail or have no test
        SpecOS-->>AgentOS: fail, or no test
        AgentOS-->>Model: what fails
    end
```

## The tasks

A section of the spec, below the requirements:

```markdown
## Tasks

- [x] T-001: Read the discount from the config. (R-001)
- [ ] T-002: Apply it to the total. (R-002, R-003)
```

## Requirements

### Planning

- R-001: In plan mode the model can write one kind of file: a spec, `specs/<name>.md`. Every other change is
  refused.
- R-002: The spec has numbered requirements in the format of SpecOS and a list of tasks, each with the requirements
  that it fulfills.
- R-003: A spec is not handed in while a requirement has no task or a task names a requirement that does not exist.
  When SpecOS is there, `specos lint` must pass too. The model gets what is wrong.

### Review

- R-004: The person sees the requirements, the diagrams and the tasks in the conversation with a card below them,
  and can approve the plan, ask for changes, or leave it. After "Ask for changes" the next message says what to
  change.
- R-005: Approving asks how to go on: Manual, Accept edits, or Auto when it is configured. The session is in that
  mode from then on.
- R-006: Nothing but the approval of the person leaves plan mode for the work. The model cannot do it.

### Working

- R-007: After the approval the model works on the tasks in their order. The person sees how many are done and which
  one is worked on.
- R-008: A task is ticked only when a check passes for each of its requirements. The model can ask for the check,
  but a tick that it writes into the file by itself is taken back. A tick that the person writes between two turns
  counts.
- R-009: With SpecOS the check is `specos check` for the requirements of the task, and a requirement without a test
  does not pass.
- R-010: Without SpecOS the check is the finish check of the configuration. With neither, the person is asked
  whether the task is done.
- R-011: A changed requirement unticks its tasks.
- R-012: The tasks are read from the spec, so a new session goes on where the last one stopped. A folder
  follows one plan, the one approved last.

## Success criteria

- SC-001: A feature with 5 tasks is planned, approved and built, and each tick has a passing test behind it.

## Not included

- Several people who review one plan. PlanOS does that.
- Tasks that run at the same time in worktrees. `agentos team` does that.
