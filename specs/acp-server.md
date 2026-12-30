# ACP server

AgentOS inside a code editor. The Agent Client Protocol (ACP) lets Zed, the JetBrains IDEs and other
editors host an agent they did not write: the editor starts `agentos acp` and talks JSON-RPC with it over
standard input and output. Asked by 兴来大人 on 2026-12-28: "tugas selanjutnya: ACP Server comprehensive!!!".

Built against the stable protocol version 1 (schema 1.39.1 of 2026-12-22). Version 2 is a preview that its
authors ask not to ship by default, so it is not part of this.

## Diagrams

### What talks to what

One process serves every session of the editor. Each session has an agent of its own.

```mermaid
flowchart LR
    subgraph editor["Editor (Zed, JetBrains)"]
        chat["Agent panel"]
        buffers["Open files,<br/>also unsaved"]
    end

    subgraph process["agentos acp (one process)"]
        rpc["JSON-RPC<br/>one message per line"]
        subgraph sessions["One per session"]
            session["Session<br/>folder, mode, model"]
            agent["Agent<br/>same rules as agentos run"]
        end
        tools["Tools<br/>files, shell, git, skills"]
    end

    store[("Conversations<br/>SQLite or Postgres")]
    model["Model provider"]
    mcp["MCP servers<br/>from the config and the editor"]

    chat <-->|"stdin and stdout"| rpc
    rpc <--> session
    session --> agent
    agent --> model
    agent --> tools
    agent --> mcp
    agent --> store
    tools -.->|"fs/read, fs/write<br/>when the editor offers it"| buffers
```

### One turn with an edit that needs approval

```mermaid
sequenceDiagram
    actor Person
    participant Editor
    participant ACP as agentos acp
    participant Model
    participant Tool

    Person->>Editor: writes a prompt
    Editor->>ACP: session/prompt
    ACP->>Model: conversation and prompt
    Model-->>ACP: text, piece by piece
    ACP-->>Editor: session/update (agent_message_chunk)
    Model-->>ACP: call edit_file
    ACP-->>Editor: session/update (tool_call, pending)
    ACP->>Editor: session/request_permission with the diff
    Editor->>Person: shows the diff and the choices
    alt allowed
        Person->>Editor: Allow
        Editor-->>ACP: selected
        ACP->>Tool: run
        Tool-->>ACP: result
        ACP-->>Editor: session/update (tool_call_update, completed)
    else rejected or no answer
        Editor-->>ACP: rejected or cancelled
        ACP-->>Editor: session/update (tool_call_update, failed)
    end
    ACP->>Model: result of the call
    Model-->>ACP: last text
    ACP-->>Editor: answer to session/prompt (end_turn)
```

### The life of a session

```mermaid
stateDiagram-v2
    direction LR
    state "Turn" as Turn {
        direction LR
        [*] --> Running
        Running --> Waiting: needs approval
        Waiting --> Running: answered
    }
    [*] --> Idle: session/new
    Idle --> Turn: session/prompt
    Turn --> Idle: ended or cancelled
    Idle --> Stored: session/close
    Stored --> Idle: session/load, session/resume
    Stored --> [*]: session/delete
```

Closing a session during a turn cancels the turn first.

### Who decides a tool call

```mermaid
flowchart TD
    call["Tool call"] --> plan{"Plan mode, and the<br/>call changes something?"}
    plan -->|yes| no["Does not run"]
    plan -->|no| rules{"Permission rules<br/>of the config"}
    rules -->|deny| no
    rules -->|"allow, and not dangerous"| run["Runs"]
    rules -->|"ask, or dangerous"| known{"Covered by the mode<br/>or an Always allow?"}
    known -->|"yes, and not dangerous"| run
    known -->|no| card["Permission request in the editor"]
    card -->|allow| run
    card -->|"reject, cancel or no answer"| no
```

## Requirements

### Connection

- R-001: `agentos acp` reads one JSON-RPC message per line from standard input and writes only such
  messages to standard output. Logs go to standard error. Nothing that a library or a child process
  prints, and no child that reads its input, can disturb the connection.
- R-002: `initialize` answers with version 1, whatever version is asked for, and with exactly the
  capabilities that work. A request before it is refused with -32600.
- R-003: Every message that is sent matches the official schema. Errors use the codes of the protocol:
  -32700, -32600, -32601, -32602, -32603, -32800, -32000 for a missing sign-in and -32002 for an unknown
  session, with its id.
- R-004: When the input ends or the process is asked to stop, running turns are cancelled, what they did is
  stored, and the process exits with status 0 within 5 seconds.

### Sessions

- R-005: One process serves several sessions at once. Each has its own folder, configuration, model, mode,
  tool servers and conversation. The folder is the `cwd` of the request, never the folder of the process.
- R-006: A session can be listed, loaded, resumed, closed, renamed and deleted, also by a later process.
  A session without a prompt is not listed. Loading shows the whole conversation again, without the notes
  the runtime writes for the model. Resuming shows nothing.
- R-007: A session gets its title from its first prompt. A title the person gave is never replaced.
- R-008: When conversations cannot be saved, the session still works while the process runs, and the person
  is told.

### Turns

- R-009: A prompt can hold text, links, embedded files and images. A linked or embedded file inside the
  folder is named by its relative path, which the tools take. Audio is refused.
- R-010: The answer appears while it is written. The end of a turn says why it ended: finished, out of
  tokens, too many steps or cancelled. A failure is an error with its reason.
- R-011: Every tool call appears with a title a person can read, its kind, the files it touches and its
  result. An edit appears as a diff, before it is approved.
- R-012: The output of a running shell command appears while it runs.
- R-013: The task list of the agent appears as the plan of the editor.
- R-014: Cancelling stops the model and the tools, and the turn ends as cancelled, not as an error.
- R-015: A session runs one turn at a time. A second prompt is refused until the first has ended.

### Permission

- R-016: A call that needs an approval asks in the editor, with the same rules as `agentos run`. Without an
  answer it does not run.
- R-017: "Always allow" holds for this session only and says what it covers: file edits, the named shell
  commands, or one tool. It is not offered for a dangerous command, and never covers one.
- R-018: The person can switch the mode at any time: default, accept edits, plan, and auto when the
  configuration has auto mode on. Accept edits covers ordinary project files only. In plan mode nothing is
  changed, whatever the configuration allows.
  Why auto needs the configuration: an editor menu must not skip its trial run (auto-mode R-002).
- R-019: The text of an attached file never counts as the words of the person for auto mode.

### Editor features

- R-020: The model can be chosen per session from the models of the configured providers.
- R-021: Files are read and written through the editor when it offers that, so that unsaved text counts and
  the editor can show the change. The protection of secret files applies before. A write the editor refuses
  does not happen another way.
- R-022: Tool servers (MCP) that the editor sends, over stdio or HTTP, are connected in the session's
  folder. Their environment and headers are used as they are and are never logged or shown.
- R-023: The agent can ask the person a question with a form, when the editor supports forms.
- R-024: Slash commands: `/undo` takes back the file changes of the last run, `/mcp` shows the tool servers,
  `/context` and `/compact` are those of `agentos-code.md` R-025, and every skill has a command.
- R-025: The editor can ask for the sign-in state. `agentos acp --setup` sets up a model in a terminal; an
  editor offers it when nothing is set up.

## Not included

- Protocol version 2 and the methods still marked unstable in version 1 (fork, archive, quota, providers).
- Commands in the editor's terminal. They would run without the filtered environment and the sandbox of
  AgentOS, so the agent runs them itself and shows their output (R-012).
- Additional folders of a session. The tools are bound to one folder; the capability is not advertised.
- The model's thinking and the inner steps of subagents. The runtime does not report them.

## Success criteria

- SC-001: The official schema accepts every message of the test suite.
- SC-002: An official ACP client library completes a session with a real model: prompt, approval, edit,
  cancel, load.
- SC-003: The official test kit for agents (`acp-tck`) finds no failure that is not explained here.
