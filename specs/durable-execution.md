# Durable execution

A run that a restart cuts off goes on from its last saved step, and no action is silently done twice.
Asked by 兴来大人 on 2026-12-28. Status: approved on 2026-12-28.

What is saved during a step, and in which order:

```mermaid
sequenceDiagram
    participant Model
    participant Run
    participant Store
    participant Tool
    Model-->>Run: answer with tool calls
    Run->>Store: save the calls
    Run->>Store: save "started"
    Run->>Tool: run
    Tool-->>Run: result
    Run->>Store: save the result
    Run->>Model: next request
```

What happens to each call after a restart:

```mermaid
flowchart TD
    restart["Restart"] --> result{"Result saved?"}
    result -->|yes| use["Use it, the tool<br/>does not run again"]
    result -->|no| started{"Saved as started?"}
    started -->|no| check["Permission check,<br/>then run normally"]
    started -->|yes| repeat{"Declared<br/>repeatable?"}
    repeat -->|yes| again["Run it again"]
    repeat -->|no| tell["Tell the model: may have<br/>partly run, check first"]
    tell -->|"same call again"| card["Always a card"]
```

The life of a run:

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Queued
    Queued --> Running
    Running --> Waiting: card raised
    Waiting --> Running: answered
    Running --> CutOff: restart
    Waiting --> CutOff: restart
    CutOff --> Running: goes on
    CutOff --> Failed: 3 crashes without progress, or over 1 hour
    Running --> [*]: done or cancelled
    Failed --> [*]
```

A run that waited for a card has no time limit: its card stays, and the run goes on after the answer.

Found in the code on 2026-12-28, not assumed:

- A restart marks every unfinished run `failed` (`recover_interrupted`), and Discord asks the person to send
  the message again. Queued API runs that never started are failed too.
- A planned stop waits 30 s, then cancels what still runs. Every merge to `main` causes one.
- The conversation is saved after every step, but the results of one response are saved together. When one of
  four parallel calls is cut off, the results of the three finished ones are lost.
- `ReadOnly` does not mean safe to repeat. `reminder_set`, `reminder_cancel`, `memory_remember`,
  `memory_forget`, `send_message` and `read_inbox` are all marked `ReadOnly`, because they need no approval.
- The record of a run lacks who it acts for, its tool limits, its extra context and its token limit. Those
  are only in memory.

## Taken from Pi Durable

Read on 2026-12-28: the README and code of `@earendil-works/pi-durable` 1.12.0. It is a TypeScript library
that calls itself experimental, so AgentOS takes its rules, not its code.

| Rule in Pi Durable | Here |
|---|---|
| Save the intent before a tool runs | R-004 |
| A tool runs again only when it declares `replay: "safe"`; otherwise the model gets an `interrupted` error | R-007 to R-009 |
| Count crashes without progress, 5 at most; a planned stop does not count | R-014, R-015 |
| A call that waits for a person holds no process, and the rules are checked again when it wakes | R-017 to R-019 |

Added here: R-010, a card before an uncertain action is repeated. Pi Durable leaves that to the model.

## Requirements

### Switching it on

- R-001: `server.execution.resumeAfterRestart` is `true` or `false`. The default is `false`, which is today's
  behaviour.
  Why: a merge deploys at once, and this should be tried before it acts on real conversations.
- R-002: It covers every run of the server: API, Discord and reminders that run as a turn.

### What is saved

- R-003: Before a run starts, everything needed to go on is saved: who it acts for, whether that is the owner,
  its tool limits, workspace, extra context and token limit. A resumed run never has more rights than before.
- R-004: Before a tool runs, its call is saved as started. If that cannot be saved, the tool does not run.
- R-005: The result of each call is saved when that call ends, not when all calls of the response have ended.
- R-006: These records are deleted when the run ends. The conversation keeps the results, as today.
  Why: arguments can hold private text, and nothing needs them afterwards.

### Going on after a restart

- R-007: A saved result is used as it is. Its tool does not run again.
- R-008: A tool runs again only when it is declared repeatable. A tool that declares nothing is not
  repeatable. These are:
  - `read_file`, `list_files`, `glob`, `grep`, `git_status`, `git_diff`, `load_skill`
  - `knowledge_search`, `knowledge_read`, `knowledge_list`, `memory_recall`, `reminder_list`
  - `ask_user`, which asks its question again
  - MCP tools marked read-only, on a server with `trustReadOnly`
- R-009: Any other call that started and has no result is not run again. The model gets an error result that
  says the call was interrupted, may have partly run, and must be checked before it is repeated.
- R-010: When the model then makes the same call again, with the same tool and arguments, in that run, it
  raises a card that says why. No grant, rule or auto mode skips it.
  Why: only a person can accept that a push or a payment may happen twice.
- R-011: A call that was saved but not started goes through the permission check and then runs normally.
- R-012: The run keeps its id. Its turn count, used tokens and limits go on from the saved values, and its
  events continue in the same stream with an `execution.resumed` event.
- R-013: The model is told what the restart ended: background commands and subagents. The task list is kept.

### When it does not go on

- R-014: A run that is cut off by a crash 3 times in a row without saving a new step ends as failed.
  Why: a run that crashes the server would otherwise crash it forever.
- R-015: A planned stop, such as a deploy, does not count as a crash.
- R-016: A run that was cancelled does not go on, also when the server stopped before the cancel had finished.
- R-020: A run that was cut off more than 1 hour ago ends as failed, unless it waits for a card.
  Why: nobody expects yesterday's work to start again by itself.

### Cards

- R-017: A card that waits for an answer survives a restart. The same buttons work, and the run goes on after
  the answer.
- R-018: An answer given before the restart counts for that exact call, unless the call had already started.
  Then R-009 applies.
- R-019: The permission settings are checked again after the restart. When they now deny the call, it is denied.

### Planned stop

- R-021: After a stop is asked for, a run finishes the step it is in and starts no new one. A tool gets up to
  30 s to finish, as today.
  Why: fewer calls are cut off in the middle, and a deploy does not wait for a whole run.
- R-022: Queued runs stay queued and start after the restart.

### Discord

- R-023: The person gets one answer, as a reply to the original message, and is not asked to send it again.
- R-024: `/stop` works on a resumed run, and new messages reach it as they reach any running turn.
- R-025: A follow-up that the run had already read is not answered a second time.
- R-026: When a run cannot go on, the person gets today's restart notice. It also names the calls that may
  have partly run.

### Going back to an older version

- R-027: After a rollback, the older version starts on the same database and treats unfinished runs as it does
  today.
  Why: the deploy rolls back by itself when its checks fail.

## Success criteria

- SC-001: The server is killed with `kill -9` at every save point of a scripted run with reads, writes and
  parallel calls. Over 100 kills, every run ends, and no write happens twice without a card.
- SC-002: 10 deploys in a row, each during a running Discord turn: 10 answers, 0 "please send it again".
- SC-003: Saving adds less than 10 ms to a tool call at p95 on the VPS.

`resumeAfterRestart` is switched on by 兴来大人 after SC-001 and SC-003 hold, never by a release. SC-002 is
measured after that.

## Known limits

- Exactly once is not possible for an outside action. A crash between a push and the saving of its result
  leaves the result unknown. This spec makes that visible instead of guessing.
- R-010 recognises the same call only. A repeat with other words, such as `git push` and then
  `git push origin main`, gets the normal permission check.
- A model answer that was cut off is requested again, so its tokens are paid twice.
- The full conversation is loaded again, so a compacted run may be compacted once more.
- Output that a cut-off command had already printed is lost.
- When the server dies while it posts an answer, the next one posts it again under the same Discord nonce.
  Discord drops the copy only for some minutes, so after a longer outage the answer can show twice.
- When the server dies while it posts a card, the card is posted again (ADR 0038). Both copies work.
- A card that could not be posted before the restart, and then fails for good, no longer ends its run by
  itself. `/stop` does.

## Order

1. Saving: R-003 to R-006. Nothing changes for people yet. Measure SC-003.
2. Going on, the limits and the planned stop, for runs of the API: R-001, R-007 to R-016, R-020 to R-022,
   R-027. Run SC-001.
3. Discord, with reminders that run as a turn: R-002 and R-023 to R-026.
4. Cards: R-017 to R-019.
5. 兴来大人 decides about `resumeAfterRestart`, then SC-002.

The design goes into ADR 0055. It replaces the decision of 2026-11-15 in ADR 0042 that a turn cut off by a
restart is never continued.

## Not included

- `agentos run` and the REPL. They have no server that comes back.
- Team workflows. `Engine::resume` exists for them, but only a test calls it.
- Continuing a Code Mode script in the middle. The script counts as not safe to repeat.
- Continuing a subagent in the middle.
- Moving a run to another machine.
