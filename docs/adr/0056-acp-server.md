# ADR 0056: AgentOS as the agent of a code editor (ACP)

Date: 2026-12-28
Status: Accepted

Spec: `specs/acp-server.md`. Code: `crates/agentos-cli/src/acp/`.

## Context

The Agent Client Protocol (ACP) lets an editor host an agent it did not write. Zed and the JetBrains IDEs
speak it. The editor starts the agent as a child process and talks JSON-RPC with it over standard input and
output. AgentOS had a command line, an HTTP server and Discord, but nothing inside an editor.

## Decision

```mermaid
flowchart LR
    editor["Editor"] <-->|"private copies of<br/>stdin and stdout"| rpc["rpc.rs<br/>messages, requests"]
    rpc --> server["mod.rs<br/>methods, order"]
    server --> session["session.rs<br/>folder, mode, model, agent"]
    session --> turn["turn.rs<br/>one prompt"]
    turn --> runtime["agentos-runtime"]
    runtime -->|"events"| turn
    runtime -->|"journal: results"| turn
    runtime -->|"output view: live output"| turn
    runtime -->|"approval handler"| turn
    noise["prints of libraries<br/>and child processes"] --> stderr["standard error"]
```

**A command of the CLI, on the same agent.** `agentos acp` builds its agent with the function that
`agentos run` uses. Rules, tools, skills, subagents and auto mode are the same. What the editor adds is one
parameter (`HostSession`): its files, its tool servers, a tool to ask the person, its system prompt, and
whether plan mode is on.

**Only the stable version 1.** Version 2 is a preview that its authors ask not to ship by default.

**The messages are written here, without the ACP library.** The Rust library needs Rust 1.88 and pins exact
versions of what it uses; this workspace promises 1.85. The part of the protocol that is needed is small. In
exchange the tests check every message in both directions against the published schema, and refuse fields
that the schema does not know.

**The connection leaves the standard descriptors.** A single line printed by a library or a child would break
the connection. The process moves it to private descriptors at the start. After that descriptor 1 is
standard error and descriptor 0 is empty.

**Plan mode is a rule, not a request.** It sits before the permission rules of the configuration and before the
gate of the tool servers. Telling the model not to change anything would be a request that it can ignore.

**"Always allow" ends with the session.** It is not written to the configuration. The choice names what it
covers. A dangerous command has no such choice, as on Discord.

**Files go through the editor, commands do not.** With the editor's files the agent sees unsaved text. The
checks for protected files and for leaving the folder run first, on the real path. When the editor refuses a
write, the tool fails and the file is not written another way. The editor's terminals are not used: commands
there would run without the filtered environment and the sandbox (ADR 0049).

**Session records are apart from the conversations.** Conversations stay in the store of their folder. An
editor lists sessions across folders and across processes, so a small file per session in
`~/.agentos/acp/sessions` says where each conversation is, with its title, mode and model.

**Values from the editor are taken as they are.** `${NAME}` in the environment of a tool server is not
expanded, because the editor is another program and must not read this process's environment that way.

## Consequences

- The tools `read_file`, `write_file` and `edit_file` can work on the files of a host
  (`agentos_tools::host::HostFiles`), and a run can show the output of a command while it runs
  (`RunToolPolicy::output`). Other hosts can use both.
- The runtime does not report the model's thinking or the steps of subagents, so the editor does not show
  them.
- A new version of the protocol needs a new `schema-v1.json` in the tests and a look at what changed.
