---
title: Coding harness
last_synthesized: 2026-12-27
sources: [specs/coding-harness.md, ADR 0036, ADR 0052]
---

# Coding harness

## Purpose

What AgentOS adds around a model so that it works well on a code project, on any model:
the project's rules, complete command output, the owner's own tools without needless
approvals, and a check that must pass before work counts as finished. Task list,
background commands and undo are specified but not built yet.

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

## Configuration

| Key | Default | Meaning |
|---|---|---|
| `agent.finishCheck` | none | Shell command, such as `cargo test` or `specos check`. Runs without an approval, up to 10 minutes |
| `mcp.servers.<name>.trustReadOnly` | `false` | Believe the server's read-only marks |
| `agent.profile` | `coding` | `assistant` turns project rules off |

```jsonc
"agent": { "finishCheck": "specos check" },
"mcp": { "servers": {
  "codeos":   { "command": "codeos",   "args": ["mcp"], "trustReadOnly": true },
  "memoryos": { "command": "memoryos", "args": ["mcp"], "trustReadOnly": true } } }
```

## Failure modes

- **Output over 64 KiB used to kill the command.** The tool stopped reading and closed the
  pipe, so the command died at the next thing it printed. Fixed with this page.
- **Two edits of one file at once lost one of them** and both reported success. Fixed in
  PR #41 with a lock per file (`lock_for_change`). The finish check caught one such loss
  in a live test.
- **A check that changes files** makes no difference: it runs once per finished answer.
- **A server that lies** about a tool being read-only is believed when it is trusted. Set
  `trustReadOnly` only for servers you own.

## Source pointers

- `crates/agentos-runtime/src/project_rules.rs`, `finish_check.rs`; `executor.rs`:
  `drive_loop`, `run_finish_check`.
- `crates/agentos-tools/src/capture.rs`, `shell.rs`; `fs_safety.rs`: `lock_for_change`.
- `crates/agentos-mcp/src/tool.rs`: `trusting_read_only`; `crates/agentos/src/mcp_hub.rs`,
  `mcp_registration.rs`: `server_instructions`.
- Tests: `crates/agentos/tests/coding_harness.rs`,
  `crates/agentos-mcp/tests/registration_e2e.rs`.

## Related

[Tool safety](tool-safety.md), [Coding handoff](coding-handoff.md),
[Claude subscription](claude-subscription.md), ADR 0036.
