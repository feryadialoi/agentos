# `agentos code`

A terminal client for coding agents. Asked by 兴来大人 on 2026-12-29: "aku sepertinya tetap butuh client acp custom",
"jangan di codeos, aku butuh yg superpower", and that it beats OpenCode and Claude Code in the terminal. It was built
in the same days with 兴来大人 watching each step. This text was written afterwards from what was built. At the
request of 兴来大人 it was checked against the running program on 2026-12-30, which corrected R-004 and R-011. Not
checked then: R-001 with another agent, R-007, R-015, R-016, ctrl+enter, and drawings.

Parts with a text of their own: `acp-server.md` (the agent's side), `plan-mode.md`, `hooks.md`, `extensions.md`,
`web-fetch.md`.

## Diagrams

Who talks to whom:

```mermaid
flowchart LR
    person(["Person"]) <--> chat["agentos code<br/>(the client)"]
    chat <-->|"ACP over<br/>standard input and output"| agent["agentos acp"]
    chat <-->|"ACP"| other["Another ACP agent"]
    agent --> tools["Files, shell, web pages"]
    agent <-->|"MCP"| servers["CodeOS, MemoryOS,<br/>FleetOS, GateOS"]
    chat -->|"idle, working,<br/>blocked, done"| terminal["Terminal, such as Rex"]
```

A turn, as the person sees it:

```mermaid
stateDiagram-v2
    [*] --> Ready
    Ready --> Working: a message is sent
    Working --> NeedsYou: a call needs an answer
    NeedsYou --> Working: allow, always or deny
    Working --> Working: enter adds a message
    Working --> Ready: the answer is complete
    Working --> Ready: esc stops the turn
    Ready --> [*]: ctrl+c twice
```

The screen. The panel is only there when it was opened:

```text
┌──────────────────────────────────────┬──────────────┐
│ Conversation                         │ Panel, 30    │
│ messages, calls, answers             │ columns:     │
│                                      │ /memory,     │
│                                      │ /fleet or    │
│                                      │ /gate        │
├──────────────────────────────────────┴──────────────┤
│ A card with a question, or the input                │
│ mode, model, how full the context is                │
├─────────────────────────────────────────────────────┤
│ what it does, session, folder, branch               │
└─────────────────────────────────────────────────────┘
```

## Requirements

### Agent

- R-001: Without more, the client starts AgentOS. It can start any other agent that speaks ACP, whose own modes and
  models it then offers. What only AgentOS has is not offered there.
- R-002: The client keeps no conversation of its own. `/sessions` opens one that the agent has stored.

### Conversation

- R-003: A call is one row with its name, what it is about, how long it took and how it ended. A click or ctrl+o
  opens it. A running command shows the end of what it prints.
- R-004: Markdown shows as such: code with colors, tables with a thin frame, diagrams and charts as drawings where
  the terminal can show pictures, else as their text. A short line keeps its line break; long lines that were wrapped
  by hand flow together.
- R-005: Thinking folds away when the answer begins.
- R-028: A command shows what it is for, not its text. Steps that went well fold into one row, with the thinking
  between them: all but the newest 3 while the agent works, all of them once it goes on to something else. A click
  opens the row. A step that failed, changed a file or needs a look keeps its own.
  Why: rows of raw commands and thinking times hide what the agent does.
- R-006: A new width keeps the place in the conversation. Each size of the window shows a usable screen.
- R-007: Dragging selects and copies on every part of the screen.
- R-023: A click opens a web or mail address in the browser or mail program, on its label too, and also where the
  address is broken over rows, stands in a table or is cut at the edge. Links are underlined. Paths and other
  addresses open nothing.

### Input

- R-008: A message written while the agent works is given to the running turn with enter, and the model reads it at its
  next step. What the turn did not read starts the next one, plain messages together. A message with images
  and a skill are given too, with the images. Only a command of the person (`!`) waits for the end of the turn. An agent that cannot read while it works gets all of them
  after the turn; there ctrl+enter stops the turn first. ctrl+b moves a running command to the background. Asked on
  2026-12-30, after three messages had waited 7 minutes, and for images on 2027-01-01.
- R-030: A turn has no limit of model requests, in a chat, `agentos run`, on a server or in a subagent, unless one is
  configured (`agent.max_turns`, `agents.list.<name>.max_turns`, `--max-turns`). Asked by 兴来大人 on 2027-01-01, when a
  long turn ended with "max turns (32) reached".
- R-009: `! command` runs a command of the person. The agent reads its result with the next message.
- R-024: `@` lists the files of the folder that git does not ignore. Enter, tab or a click writes the chosen one out.
  The text of a named file goes with the message, up to 40 KiB each and 10 files, so the agent needs no step to read
  it. A longer one the agent reads itself. Asked on 2026-12-30 with "build the parity and beat claude code".
- R-025: `/context` shows what fills the context. `/compact` puts a summary in the place of the conversation: the
  agent goes on with the summary, also after a restart, and the person can still read everything.
- R-010: `/` lists the commands and the skills, a skill as `plugin:skill`. `/` in the middle of a text is text.

### Permission

- R-011: The modes are manual, accept edits and plan, and auto when the configuration has auto mode on
  (`acp-server.md` R-018). shift+tab goes through them, and the input names the one that is on.
- R-012: A card says what the call does and what "always" covers. A dangerous call has no "always".
- R-013: While a card is open, typing does not go into the input.
- R-021: A card has one answer per row. The arrows and enter choose, a number or a click answers at once, and esc
  denies. In the last row the person can write what to do instead: the call is denied and the running turn reads the
  words. `permissionCards: "letters"` has the short card with y, a and n instead. Asked on 2026-12-30.
- R-022: When the agent asks the person something, the question is a card with its answers, one per row, and a row for
  an answer in the person's own words. Auto-approve never answers it. Asked on 2026-12-30.

How a call that needs an answer is answered:

```mermaid
flowchart LR
    call["A call needs<br/>an answer"] --> card["Card, one answer<br/>per row"]
    card -->|allow| runs["It runs"]
    card -->|always allow| always["It runs, and the like<br/>of it from now on"]
    card -->|"own words"| instead["Denied, and the turn<br/>reads the words"]
    card -->|esc| denied["Denied"]
```

### Configuration and sessions

- R-018: `/reload` reads the configuration, the MCP servers, the skills and the hooks again and goes on in the same
  session, with its mode, model and what is always allowed. It says what is new and what is gone. With a mistake in
  the file it says so and everything stays as it was. Asked on 2026-12-30.
- R-019: `/exit` (also `/quit`) leaves the chat. On leaving, the terminal keeps the name of the session and the command that opens it again
  (`agentos code --session <id>`). Nothing is printed when nothing was saved. Asked on 2026-12-30.
- R-020: `/config` changes how much of each call shows (`toolCalls`: collapsed, preview, expanded) and how cards are
  answered (`permissionCards`). Both count at once and in later sessions. Asked on 2026-12-30.
- R-026: `/config` changes the color of the dragon (`mascotColor`). The dragon shows each color while the person moves
  through the list, enter keeps it and esc takes it back. Four of the colors are dark, with an eye that glows. The
  wings never touch the tail. Asked on 2026-12-30.
- R-027: `agentos --continue` (`-c`, also with `chat`, `code` and `run`) goes on with the last conversation of the
  folder, never with one of another folder or of a bot, also when all are in one database. Without one, a chat says so
  and begins a new session, and `run` ends with an error. The last one is where the person wrote last: in the chat or
  with `agentos run`, but not `run --output-format json`, which is for programs. `agentos code` asks its agent for the
  newest session of the folder. Asked on 2026-12-31.

### Sign-in to tool servers

- R-017: A person signs in to an MCP server once on a computer. It counts in every project, for the server at that
  address, and in `agentos mcp`. `agentos serve`, which several people use, has its own sign-ins and never gets
  these. Approved on 2026-12-30.
  Why: with one file per project the sign-in had to be done again in every folder.

### Look

- R-014: The colors follow the light or dark background of the terminal, and `/theme` changes them.
- R-015: The cursor stays in the input while the agent writes.
- R-016: The terminal is told whether the agent is idle, works, is blocked or done (OSC 7501).
- R-029: The tab or window is titled `AgentOS`, and `<conversation> · AgentOS` once the conversation has a name. It
  follows `/new` and `/sessions`. The title from before comes back at the end. No name can steer the terminal, and
  known secrets in it are masked. Asked by 兴来大人 on 2027-01-01, when Rex named the tab `fleetos`.

- R-031: `--mascot <color>` and `--nickname <name>` (with `agentos`, `chat` and `code`) set the color of the dragon and
  the name of the agent for one chat. Nothing is saved, `/reload` keeps them, and a later choice in `/config` goes
  before them. Asked by 兴来大人 on 2027-01-01.
- R-032: The logo has the color of the dragon (`mascotColor`) where AgentOS shows it: in Agent Studio beside the name
  and in the browser tab. Each of the 11 colors has a pair, and `onyx` is the official gray. Without a color it is
  that gray, while the dragon itself is green. A color chosen in `/config` counts when the person comes back to the
  window, without a restart of the server. The colors of `--mascot` do not count: they are for one chat. Asked by
  兴来大人 on 2027-01-01.

## Success criteria

- SC-001: 兴来大人 uses it for a whole working day in place of Claude Code, and every reason to go back is written
  down here as a new requirement. Not measured yet.

## Not included

- An editor. CodeOS is that.
- A tree of files, and tabs with several sessions in one window. A terminal such as Rex has tabs.
