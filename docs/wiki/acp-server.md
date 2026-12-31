---
title: AgentOS in a code editor (ACP server)
last_synthesized: 2026-12-30
sources: [ADR 0056, specs/acp-server.md]
---

# AgentOS in a code editor (ACP server)

## Purpose

`agentos acp` lets an editor that speaks the Agent Client Protocol (Zed, JetBrains IDEs) use AgentOS as its
agent. It is the agent of `agentos run`, with the same rules and tools, shown in the editor. It speaks the stable
protocol version 1 only.

## How it works

```mermaid
sequenceDiagram
    participant Editor
    participant Server as mod.rs
    participant Turn as turn.rs
    participant Runtime
    Editor->>Server: session/prompt
    Server->>Turn: turn reserved, then a task
    Turn->>Runtime: stream_with_options
    Runtime-->>Turn: events (text, calls)
    Turn-->>Editor: session/update
    Runtime->>Turn: approval handler
    Turn->>Editor: session/request_permission
    Editor-->>Turn: answer
    Turn-->>Runtime: approved or not
    Runtime-->>Turn: journal (result), output view
    Turn-->>Editor: tool_call_update
    Turn-->>Editor: stopReason
```

- **Connection.** One JSON-RPC message per line. The process copies descriptors 0 and 1 for itself, points 1 at
  standard error and 0 at nothing, so no print and no child process can disturb it.
- **Order.** Modes, options and the start of a prompt are handled in the order they arrive. Everything else runs
  in a task of its own. A second prompt during a turn is refused with -32600.
- **Sessions.** Each has its own folder (`cwd`), configuration, tool servers, mode, model and agent. The agent
  is built right after `session/new` and again when the model changes.
- **Reading everything again.** `session/resume` on a session that is open reads the configuration, tool servers,
  skills and hooks again and builds the agent anew. Mode, model, effort, "Always allow" and waiting mail stay. The
  answer says in `_meta["agentos.dev/reloaded"]` what is new and what is gone. With a mistake in the file it is an
  error and the open session goes on as it was. `/reload` of `agentos code` is this.
- **Who it says it is.** The system prompt names it `AgentOS` (or `agent.name`) and tells it the current model with
  the fallback models, so it can answer when asked. `agentos run`, the terminal chat and the bots get the same.
- **Records.** `~/.agentos/acp/sessions/<id>.json` (mode 0600) holds folder, conversation id, title, mode and
  model, from the first prompt on. The conversation itself is in the session store of the folder.
- **Tool calls.** Shown when the model asks for them, before they run. The journal waits up to 5 s for that, so
  that the diff has the old text. Results are cut at 48 KB on screen; the model gets the whole one.
- **Live output.** The last 16 KB of a running command, whole lines only, at most 5 times a second.
- **Permission.** Plan mode first, then the rules of the configuration, then the mode, the "Always allow" of the
  project (`allowed.rs`) and auto mode, then the person. No answer means not run.
- **Plan mode** (`specs/plan-mode.md`, `plan.rs`) lets the model write `specs/<name>.md` and nothing else. The tool
  `hand_in_plan` checks the spec (also with `specos lint`), shows it as a call of the kind `switch_mode` and asks how
  to go on; only that answer or the person leaves the mode. The tool `finish_task` ticks a task after `specos check`,
  else after the finish check, else after the person says so. The approved plan and the proofs of its ticks are in
  `~/.agentos/acp/plans/`, outside the project, and a tick of the model without a proof is taken back.
- **Attached files** come behind a marker at the end of the message. Auto mode and the replay ignore what is
  behind it.
- **Messages of other agents** arrive through the `channel` of an extension (FleetOS). Each is written to
  `~/.agentos/acp/sessions/<id>.mail` (0600) first, because the channel sends it once, and leaves the file when the
  conversation has it. A running turn reads it at its next step. Else a client that says
  `clientCapabilities._meta.agentos.mail` gets `_agentos/mail` and starts a turn with an empty prompt and
  `_meta["agentos.dev/mail"]`; other clients get a notice, and the message goes with the next prompt. They stand
  behind the marker of attached files, so they never count as the person's words. After 10 without a prompt of the
  person the server refuses more until the client sends `goOn`.
- **`_agentos/fleet`** lists the other agents, follows the workers with `follow: true` (from `fleetos events`, no
  polling), and with `to` and `text` sends a message of the person.
- **`_agentos/peers`** with `joined` and `left` goes to a client that says `clientCapabilities._meta.agentos.peers`,
  from `fleetos events --sessions`. An event only makes it compare the agents with those it knew, 3 s later, so one
  that connects again is no news. The feed is started again after 1 s to 60 s when FleetOS restarts.
- **A script behind a gateway** (`wraps` with `tools`) has one grant for each tool it names, the same as a single
  call of that tool has.
- **`_agentos/gate`** lists the connections behind the gateway of an extension and the latest calls, after `action`
  (`test`, `enable`, `disable`, `open`) on `slug` if given. It runs the gateway's own program (`gate.rs`), which has
  the person's sign-in.
- **Hooks** of the person (`specs/hooks.md`) run at the fixed moments of a session. SessionStart begins with the
  answer to `session/new`, and the first prompt waits for it. A prompt that a hook stops ends with `refusal` and
  `_meta["agentos.dev/blocked"]`, and nothing of it is stored. A call that a hook stops ends with its reason; other
  words of a hook are notices. A client with `_meta.agentos.terminal` gets `_agentos/terminal` with sequences for
  its terminal. `_agentos/hooks` lists the hooks.
- **End.** When the input ends or on SIGTERM: turns are cancelled, up to 4 s to store, exit 0.

## Configuration

- `agentos acp`: started by the editor. `agentos acp --setup`: questions in a terminal, writes the user
  configuration (mode 0600) when there is none.
- Everything else comes from `agentos.jsonc` of the session's folder and of the user. The mode Auto is offered
  unless `permissions.mode` is `ask` or `shadow`. A session starts in it with `permissions.mode: "auto"`, and in
  `agentos code` also when nothing is set; an editor or a supervising agent starts in Manual and may choose it.
- How to add it to an editor: `docs/guides/editors.md`.

## Failure modes

| What breaks | What the person sees |
|---|---|
| No provider, no model or no key | Error -32000 at `session/new`; the editor offers the setup |
| The session store cannot be opened | A notice that the conversation is not saved; it lives in memory |
| A tool server does not start | A notice, and `/mcp` says why. The agent works without it. |
| A provider lists no models within 2.5 s | Only the current model at first; the others arrive later |
| The editor refuses or does not answer a file request (30 s) | The tool fails; the file is not written another way |
| The process dies during a turn | The conversation up to the last stored step is there at the next load |

## Source pointers

- `crates/agentos-cli/src/acp/mod.rs`: `serve`, the methods, opening and reopening sessions
- `crates/agentos-cli/src/acp/rpc.rs`: `Client`, `take_stdio`
- `crates/agentos-cli/src/acp/session.rs`: `Session`, `Settings`, `Mode`
- `crates/agentos-cli/src/acp/turn.rs`: `run`, `View` (what is shown), `EditorApproval`
- `crates/agentos-cli/src/approval.rs` (`grant_of`, `warnings`) and `chat_text.rs` (live output, `/undo`, `/mcp`):
  shared with the [chat in the terminal](terminal-chat.md)
- `crates/agentos-cli/src/acp/host.rs`: `HostSession`, `EditorFiles`, `PlanPolicy`, `PlanGate`, `AskUser`
- `crates/agentos-cli/src/acp/content.rs`: `Prompt`, `written`, `replay`
- `crates/agentos-cli/src/acp/describe.rs`: titles, diffs, results; `records.rs`; `setup.rs`
- `crates/agentos-cli/src/acp/mail.rs` (`Letter`, `Mailbox`) and `fleet.rs`; `crates/agentos/src/mcp_hub.rs`: `listen`
- `crates/agentos-cli/src/hooked.rs` (`Hooked`: the hooks of a session), `crates/agentos/src/hooks/` (reads and runs
  them), `crates/agentos-core/src/hooks.rs` (the contract); `crates/agentos-cli/tests/hooks.rs`
- `crates/agentos-cli/src/main.rs`: `build_agent_builder`
- `crates/agentos-tools/src/host.rs`: `HostFiles`, `show_output`
- `crates/agentos-cli/tests/acp.rs`, `tests/acp/editor.rs`: an editor that checks every message against
  `tests/acp/schema-v1.json`

## Related

- [Permissions and approval cards](permissions-and-approval-cards.md), [Auto mode](auto-mode.md)
- [Coding harness](coding-harness.md), [Tool safety](tool-safety.md)
