# Extensions

How a tool such as CodeOS or MemoryOS becomes a part of AgentOS without AgentOS knowing its name. Asked by
兴来大人 on 2026-12-29: "for various tooling i have like CodeOS, MemoryOS, GateOS, FleetOS, how to make it have
modular but good integration?" and "aku mau integrasi yang akurat dan paling bagus". The approach was approved on
2026-12-29; this text is waiting for review.

An MCP server alone is not enough: the model has to remember to call it. An extension says when AgentOS calls
the tool by itself. Commands that a person sets up for themselves are not this, they are hooks (`hooks.md`).

## Diagrams

Who brings what:

```mermaid
flowchart LR
    subgraph tool["A tool, such as CodeOS"]
        file["Extension file"]
        server["MCP server"]
    end
    subgraph agentos["AgentOS on the person's computer"]
        loader["Loads the files in<br/>extensions/"]
        hub["MCP connections"]
        run["A run"]
        view["Terminal or editor"]
    end
    file --> loader
    loader -->|"its server"| hub
    loader -->|"what to call, and when"| run
    run -->|"calls it by itself"| hub
    hub <--> server
    run -->|"what it said"| view
```

One edit with CodeOS as an extension:

```mermaid
sequenceDiagram
    actor Person
    participant Model
    participant AgentOS
    participant CodeOS

    Model->>AgentOS: edit_file shop.py
    AgentOS->>AgentOS: writes the file
    AgentOS->>CodeOS: diagnostics, files: shop.py
    alt problems
        CodeOS-->>AgentOS: shop.py:5:7 error ...
        AgentOS-->>Person: row under the edit, with the problems
        AgentOS-->>Model: result of the edit and the problems
        Model->>AgentOS: edit_file with the fix
    else nothing found
        CodeOS-->>AgentOS: nothing found
        AgentOS-->>Person: row under the edit: no problems
        AgentOS-->>Model: result of the edit
    end
```

A check that takes long:

```mermaid
flowchart TD
    edit["A round changed files"] --> open{"A check is<br/>still open?"}
    open -->|yes| on["The model goes on"]
    open -->|no| wait["Starts a check,<br/>waits up to 5 s"]
    wait -->|answer| model["Goes to the model"]
    wait -->|"no answer yet"| on
    on --> later{"The answer is there"}
    later -->|"files unchanged since"| model
    later -->|"files changed since"| wait
    on --> last{"The turn would end"}
    last -->|"the tool answered before"| rest["Waits up to timeoutSeconds"]
    rest -->|answer| later
    last -->|"it never answered yet"| said["The person reads that<br/>it was not ready"]
```

## The file

`~/.config/agentos/extensions/codeos.jsonc`:

```jsonc
{
  "name": "codeos",
  // The same form as in agentos.jsonc.
  "mcpServers": { "codeos": { "command": "codeos", "args": ["mcp"] } },
  "on": {
    // After file changes, in one call for all of them.
    "filesChanged": {
      "tool": "codeos.diagnostics",
      "input": { "files": "${files}" },
      "match": ["*.rs", "*.go", "*.py"],
      // This answer means that all is well.
      "clean": "nothing found"
    }
  }
}
```

For MemoryOS it is `"message": { "tool": "memoryos.recall", "input": { "query": "${message}" } }`.

## Requirements

### Loading

- R-001: Every `*.jsonc` and `*.json` file in the folder `extensions` beside the user's configuration file is an
  extension. A project cannot bring one.
  Why: an extension makes AgentOS start programs and call tools without a question.
- R-002: The MCP servers of an extension are connected like those in the configuration. For the same name the
  configuration wins.
- R-003: A file that cannot be read is named in a warning, and the others are still used. An unknown key makes a
  file unreadable.
- R-004: `agentos serve` does not load extensions.
  Why: several people talk to a server, and what a tool knows about its owner must not reach them.

### Calls by themselves

- R-005: After a round of tool calls that changed files in the workspace, the `filesChanged` tool is called once
  with all of them. A change by a shell command counts too. Files that `match` does not name are left out, and
  with none left there is no call.
- R-006: What it says goes to the model together with the results of the round, or later when it comes later (R-026).
- R-026: A round waits at most 5 s for the check of its changes. Then the model goes on and the check beside it. Its
  answer goes to the model with the next results, or in a message of its own before the turn ends. An answer about
  files that have changed since is not given to the model; the files are checked anew. At the end the turn waits up
  to `timeoutSeconds` for an open check, but not for a tool that has not answered yet in this project since AgentOS
  started: the person reads that it was not ready. Asked by 兴来大人 on 2026-12-30.
  Why: CodeOS took 121 s for its first answer in a fresh copy of a large Rust project, and every edit until then
  waited 20 s for nothing.
- R-007: An answer equal to `clean` is not given to the model.
- R-008: The same answer about the same files is given to the model once.
  Why: old warnings in a file would otherwise come back with every edit.
- R-009: On a new message of the person the `message` tool is called before the model starts, and its answer goes
  to the model as background, marked as data and not as instructions.
- R-027: The model waits at most 1 s for that answer. A later one goes to it with the results of its next step. When
  the turn ends first, the lookup is stopped and the person reads why. Asked by 兴来大人 on 2026-12-30.
  Why: a memory lookup took 0.7 to 1.4 s, and once 2.4 s, before each message.
- R-010: Only a tool that its server marks as read-only is called by itself. Another one is refused with a warning.
- R-011: When the server is not connected, the tool fails, or the run has waited longer than `timeoutSeconds`
  (default 20) for it, the run goes on without it. The model is not told.
- R-012: An answer over 16 KiB is cut, and the text says so.

### Messages of other agents

```mermaid
sequenceDiagram
    participant Other as Another agent
    participant FleetOS
    participant AgentOS
    participant Model
    actor Person

    Other->>FleetOS: asks
    FleetOS->>AgentOS: message, through the channel
    AgentOS->>AgentOS: writes it to a file
    AgentOS-->>Person: ⇄ another agent asks
    alt a turn runs
        AgentOS->>Model: with the next tool results
    else idle, under 10 in a row
        AgentOS->>Model: starts a turn
    else 10 in a row
        AgentOS-->>Person: stopped, enter lets them go on
    end
    Model->>FleetOS: fleetos_reply, asked about as every call
    FleetOS->>Other: the answer
```

- R-015: `channel` names a server whose messages of other agents reach the conversation, idle or working: in the plain
  chat (`agentos`), in `agentos code` and in an editor. The plain chat was asked by 兴来大人 on 2026-12-30.
- R-016: Such a message is shown with its sender and is never taken for the person's words. It allows nothing.
- R-017: A message is kept until the conversation has it, also when the process ends.
- R-018: After 10 such messages without one of the person, the model gets no more until the person says so.
  Why: two agents that answer each other never stop.
- R-019: A conversation that is opened again keeps its name among the agents, unless another one has it.
- R-028: The plain chat keeps its name when it gets another model or reads its configuration again.
  Why: who asked before would otherwise write to a name that is gone.
- R-025: `agentos code` says which other agents come and go, on one quiet line that is kept up to date and never cuts
  an answer. One that is back within 3 s is no news, and the model gets nothing of it. It follows
  `fleetos events --sessions`; with a FleetOS that does not know the flag it says nothing. Approved on 2026-12-30.

### Tools that run another tool

A gateway such as GateOS can have one tool that takes the name of the real one. Without more, "always allow" on it
would allow every tool of every service behind the gateway. Approved on 2026-12-29.

```jsonc
{
  "name": "gateos",
  "mcpServers": { "gateos": { "type": "http", "url": "https://gateos.example/mcp" } },
  // This tool has the real tool in `name` and its input in `arguments`.
  "wraps": {
    "gateos.gateos__call_tool": { "tool": "name", "input": "arguments" },
    // This one runs a script and has the list of the tools it may call in `tools`.
    "gateos.gateos__run_code": { "tools": "tools" }
  }
}
```

```mermaid
flowchart LR
    call["gateos__call_tool<br/>name: notion__create_page"] --> open["AgentOS opens it"]
    open --> real["gateos.notion__create_page"]
    real --> rules["Rules of the configuration"]
    rules -->|ask| card["Card: notion: create_page (gateos)"]
    card -->|always allow| grant["Covers only create_page of notion"]
    rules -->|deny| no["Not run"]
```

- R-020: For a tool in `wraps` the card, "always allow" and auto mode are about the real tool, named
  `<server>.<real tool>`, and its input. A call that does not name it is asked about each time.
- R-021: The rules in `permissions.mcp` are asked about the tool that is called and about the real one, and the
  stricter answer counts.
- R-022: For a tool in `asksEachTime` "always allow" is not offered. A rule of the configuration can still allow it.
  Why: what a script calls inside a gateway cannot be seen from here, so no rule can hold it back either.
- R-024: A tool in `wraps` with `tools` runs a script and names the tools it may call. "Always allow" covers exactly
  these, with the same effect as on a single call of each; when all of them are allowed already, there is no card.
  The strictest rule of all of them counts. The card shows the names and the script. A call that names none, more
  than 50, or something that is not a plain name is asked about each time. Approved on 2026-12-30.
  Why: this holds only because the gateway refuses every other call, as GateOS does since 2026-12-30. For a gateway
  that does not, use `asksEachTime`.

```mermaid
flowchart LR
    call["gateos__run_code<br/>tools: notion__search, notion__add_page"] --> allowed{"All of them<br/>always allowed?"}
    allowed -->|yes| run["GateOS runs the script"]
    allowed -->|no| card["Card: the names and the script"]
    card -->|"allow or always allow"| run
    run --> named{"Calls a tool<br/>on the list?"}
    named -->|yes| done["The tool runs"]
    named -->|no| refused["GateOS refuses it"]
```

### The connections of a gateway

`gateway` names the server and the program of the gateway, for the panel of `/gate`:

```jsonc
"gateway": { "server": "gateos", "command": "gateos" }
```

```mermaid
flowchart LR
    panel["/gate"] --> ask["AgentOS"]
    ask -->|"gateos connections --json"| command["Program of the gateway"]
    keychain["Sign-in in the keychain"] --> command
    command --> gateway["Gateway that the agent uses"]
```

- R-023: The connections, their state and the latest calls come from the program, for the address of `server`.
  AgentOS never reads the person's sign-in to the gateway, and the model gets nothing of it. Only `test`,
  `enable`, `disable` and `open` can be asked for.

### What the person sees

- R-013: Every such call is a row like a tool call, right after the change it is about: what was checked, and
  whether there are problems. A failed call says why.
- R-014: `/mcp` shows which servers come from an extension.

## Success criteria

- SC-001: A wrong type written into a Python file is fixed in the same turn without the model calling CodeOS.
- SC-002: A check adds less than 1 s to a round once the language server runs.

## Assumptions

- A tool installs its own file, as `codeos mcp install` does for other agents today. Until CodeOS, MemoryOS,
  FleetOS and GateOS do so, the files are copied by hand.

## Not included

- The panels of the terminal client (`/memory`, `/fleet`, `/gate`). They belong to the spec of `agentos code`.
- Saving to MemoryOS at the end of a turn: choosing what is worth keeping needs the model, which has the tool.
