---
title: Coding harness
last_synthesized: 2027-01-01
sources: [specs/coding-harness.md, ADR 0036, ADR 0052]
---

# Coding harness

## Purpose

What AgentOS adds around a model so that it works well on a code project, on any model:
the project's rules, complete command output, the owner's own tools without needless
approvals, a check that must pass before work counts as finished, and for longer work a
task list, background commands and undo.

## How it works

- **Project rules.** A coding agent gets `AGENTS.md` from the workspace root in its
  system prompt, or `CLAUDE.md` when there is none. It is read at the start of every
  run. An `AGENTS.md` in a folder below comes with the result of the first tool call
  that touches the folder, once per run and again after compaction. 32 KiB per file. A
  link that leads out of the workspace is not read. Subagents and team agents get the
  rules too. The assistant profile does not, because several people talk to it.
- **Rules are only text.** Permissions are decided without them, and the finish check
  never comes from them.
- **Command output.** The shell tool reads everything a command prints and keeps the
  first quarter and the last three quarters of 64 KiB per stream, with a line that says
  how much is left out. A command stopped by its time limit returns what it printed.
- **No terminal.** Shell commands, hooks and the person's own `!` commands run in a session
  of their own (`shell::in_own_session`). One that asks for a password (`sudo`, `ssh`, `git`)
  fails at once. On the terminal of the chat it would wait for an answer that nobody knows of.
  A password that `sudo` remembers for that terminal does not count here either.
- **Trusted read-only tools.** With `trustReadOnly` on an MCP server, the tools it marks
  as read-only run without an approval. Rules in `permissions.mcp` still come first, and
  under a `deny` default nothing changes.
- **Server instructions.** What a connected MCP server says about its tools joins the
  system prompt, up to 4 KiB per server.
- **Finish check.** When a run changed files in the workspace and the model ends its
  turn, the configured command runs. On failure the model gets the output and goes on.
  After 3 failures the run ends. The answer ends with a line that says whether the check
  passed. A change is seen from the files themselves, so one made by a shell command
  counts too. `.git`, `target`, `node_modules` and the like do not count.
- **Task list.** With `task_list` the model keeps a list for longer work. The CLI prints it
  at every change. It belongs to one run and is repeated to the model after compaction.
  Coding profile only.
- **Web pages.** `web_fetch` reads one page as Markdown, 40,000 characters at a time. It asks
  per host, and "always" covers that host for the session. It refuses hosts of this computer
  and its network after resolving the name, and hands a redirect to another host back to the
  model. For a server on `localhost` the model uses the shell. Coding profile only. The rules
  are in `specs/web-fetch.md`.
- **Background commands.** `shell` with `background: true` returns at once with an id such
  as `b1`. It has the checks and the approval of any shell command. `background_command`
  reads the new output, waits up to 120 s for some, or stops the command, and is allowed
  wherever `shell` is. The model hears of the end with its next tool results. At most 8 run
  at once.
- **No background command outlives its run.** Its shell watches a pipe that AgentOS holds.
  When the run ends, or AgentOS is killed, the pipe closes: SIGTERM, then SIGKILL after 2 s.
- **Undo.** `agentos undo` takes back what `write_file` and `edit_file` changed in the last
  run that changed files. The files as they were are kept in `.agentos/undo` of the workspace,
  which the agent's tools cannot touch. A file that changed since is left alone and named,
  and the command then exits with 1. Changes by shell commands and subagents are not covered.
- **State per run.** A tool that keeps state implements `Tool::for_run`. The executor uses
  those tools for the run and drops them at its end.

## Configuration

| Key | Default | Meaning |
|---|---|---|
| `agent.finishCheck` | none | Shell command, such as `cargo test` or `specos check`. Runs without an approval, up to 10 minutes |
| `mcpServers.<name>.trustReadOnly` | `false` | Believe the server's read-only marks |
| `agent.profile` | `coding` | `assistant` turns project rules, the task list, `web_fetch` and undo off |

```jsonc
"agent": { "finishCheck": "specos check" },
"mcpServers": {
  "codeos":   { "command": "codeos",   "args": ["mcp"], "trustReadOnly": true },
  "memoryos": { "command": "memoryos", "args": ["mcp"], "trustReadOnly": true } }
```

## Failure modes

- **Output over 64 KiB used to kill the command.** The tool stopped reading and closed the
  pipe, so the command died at the next thing it printed. Fixed with this page.
- **Two edits of one file at once lost one of them** and both reported success. Fixed in
  PR #41 with a lock per file (`lock_for_change`). The finish check caught one such loss
  in a live test.
- **The finish check was skipped on Linux** when a file changed within milliseconds of the
  run's start: Linux stamps files with a clock that runs a little behind. The run therefore
  counts from 10 ms before its start (`finish_check::run_start`).
- **A background command that leaves its process group** (`setsid`, a daemon) is not ended
  with the run.
- **Two runs in one workspace at the same time** share one undo log, which holds only the
  run that changed a file last.
- **A check that changes files** makes no difference: it runs once per finished answer.
- **A server that lies** about a tool being read-only is believed when it is trusted. Set
  `trustReadOnly` only for servers you own.

## Source pointers

- `crates/agentos-runtime/src/project_rules.rs`, `finish_check.rs`; `executor.rs`:
  `drive_loop`, `run_finish_check`.
- `crates/agentos-tools/src/capture.rs`, `shell.rs`; `fs_safety.rs`: `lock_for_change`.
- `crates/agentos-tools/src/background.rs`, `task_list.rs`, `undo.rs`, `web_fetch.rs`; `registry.rs`:
  `for_run`; `crates/agentos-core/src/tool.rs`: `for_run`, `take_notice`, `after_compaction`.
- `crates/agentos-mcp/src/tool.rs`: `trusting_read_only`; `crates/agentos/src/mcp_hub.rs`,
  `mcp_registration.rs`: `server_instructions`.
- Tests: `crates/agentos/tests/coding_harness.rs`, `crates/agentos-tools/tests/long_work.rs`,
  `crates/agentos-mcp/tests/registration_e2e.rs`.

## Related

[Tool safety](tool-safety.md), [Coding handoff](coding-handoff.md),
[Claude subscription](claude-subscription.md), ADR 0036.
