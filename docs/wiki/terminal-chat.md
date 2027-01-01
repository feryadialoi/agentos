---
title: Chat in the terminal
last_synthesized: 2027-01-01
sources: [ADR 0056, docs/wiki/acp-server.md]
---

# Chat in the terminal

## Purpose

`agentos` without a command (also `agentos chat`) opens a full-screen chat for the folder it is started in. It is
the agent of `agentos run`, with the same rules and tools, for people who work in a terminal and want to see and
allow what the agent does. Conversations are in the session store of the folder. Of its own the chat keeps which one
was the last in each folder, and the messages of other agents that the conversation does not have yet.

## How it works

```mermaid
flowchart LR
    keys[Keys and mouse] --> app["App (app.rs)<br/>state, no I/O"]
    app -->|effects| loop["Event loop (mod.rs)"]
    loop -->|start_run| run[Runtime]
    run -->|events| loop
    run -->|"journal: results<br/>output view: live output"| loop
    run -->|approval handler| loop
    loop -->|messages| app
    app --> view["Drawing (view.rs,<br/>transcript.rs)"]
```

- **State and drawing.** `App` holds everything on screen and does no I/O; what must be done comes back as an
  `Effect`. The loop draws only after input, a message or, while something runs, a tick of 120 ms for the spinner.
- **Size.** The chat fills the window from edge to edge at every width, and the status is its last row.
- **A new chat** shows the header (name and version, model and plan, folder) and no list of keys. The empty input names
  `/`, `@` and `!`, and `/help` has every key.
- **The dragon** in the header (`dragon.rs`) flaps while the agent works. `/config` changes its color (`mascotColor`)
  and shows each one on it while the person moves through the list. A dark color has an eye that glows.
  The logo in Agent Studio has the same color (`GET /api/v1/mascot`), and the official gray when none is set.
- **Options of one chat.** `--mascot <color>` and `--nickname <name>` are not saved. `agentos code` hands the name to
  its agent (`agentos acp --nickname`). `/reload` keeps both; a nickname chosen in `/config` later goes before it.
- **Long turns.** A turn has no limit of model requests unless `agent.max_turns` sets one, here as everywhere, and
  neither have subagents. After 25 equal calls in a row with equal results the model is told, and one more stops the
  turn (`AgentBuilder::stuck_call_threshold`).
- **Conversation.** Rows are cached per entry and width. Only a running tool is drawn anew each time.
- **Messages while the agent works** go into the running turn with enter, through the run's `SteerQueue`: the model
  reads them together with the next tool results. The row above the input says "at the next step" until then.
  Images and the note of a skill go along (`agentos::Steered`). Only a `!` command waits for the end of the turn
  ("after this answer"), and so does everything for an agent that cannot read while it works. What a turn did not read starts the next one, plain
  messages together (`App::next_waiting`). A message that waits when a call needs a card ends the wait for that card:
  the model reads the message first. It also ends the wait for a background command, and a shell command that runs
  longer than 2 seconds goes to the background for it. Any other call (MCP, a script, a subagent) goes on beside the
  model after 3 seconds (`aside.rs` in `agentos-runtime`), and its result comes to the model when it ends. A call that
  can change something and has not started is not run while a message is unread, and its row says "not run": the model
  reads the message first and calls again what is still right. Auto mode counts these messages as the person's words.
  Esc stops the turn and puts unread messages back into the input; what a stopped command had printed stays in its
  details.
- **Tool calls** are one row each; a click or Ctrl+O shows input and result. A command or a script shows what it is
  for, in the words of the model (`about`), and the command itself once it is open. A running command shows its last 4
  lines, whole lines only, known secrets masked, without color codes. A task list is shown as a list, the newest
  one open. A call that waits longer than a second for its turn or for the check of auto mode says "checking 3.2s".
  A call that is refused before that (wrong input, a rule, a hook) fails at once and shows why.
- **Steps fold together** (`Transcript::groups`). While the agent works, the newest 3 finished steps keep a row and the
  ones before stand in one: "✓ 5 steps  Read the logs · Match the accounts". Once it writes its answer or goes on to
  another kind of step, two or more go into that row, with the thinking between them. A click opens it. A step that
  failed, changed a file, found a problem or was opened by the person keeps its own row. With `expanded` nothing folds.
- **How much of a call shows** is the setting `toolCalls`: `collapsed`, `preview` or `expanded`. `/config` changes it
  for good, Ctrl+O and `/tools` until the chat ends.
- **Cards.** Asked when the rules of the configuration say so. One answer per row: arrows and enter, a number, or a
  click; esc denies. In the last row the person writes what to do instead: the call is denied and the words go into
  the running turn (`App::tell`). With `permissionCards: "letters"` the answers are in one row, for the keys `y`, `a`
  and `n`. The input of an MCP tool stands there as lines without the marks of JSON, and what it saves to a memory comes
  first. A command is always shown itself, not only what the model says about it.
  Cut-off text is announced ("… 2 more lines"), and a risky call says why it is risky. "Always" covers
  what the card names, in this project, until `/allowed` takes it back. It is kept in
  `~/.config/agentos/always-allowed.json` (`allowed.rs`). A call that always asks has no "always"
  ([Auto mode](auto-mode.md)).
- **Questions** (`agentos code`). The tool `ask_user` arrives as an ACP form and shows as a card with its choices and
  a row for own words. A form that asks for more than one thing is declined, and the chat says so (`Form::read`).
- **`/reload`** reads the configuration, MCP servers, skills and hooks again and goes on in the same session. In
  `agentos code` it is `session/resume` on the open session. With a mistake in the file everything stays as it was.
  The theme, `toolCalls`, `permissionCards` and `mascotColor` are only read at the start.
- **On leaving** the terminal keeps the name of the session and the command that opens it again (`--session <id>`),
  when there is something to open.
- **Auto-approve** (Shift+Tab or `/auto`) allows what "always" could allow. Risky calls still ask, and so
  does what "always" allows only as this one command or file.
- **Auto mode** is on unless `permissions.mode` or "permissions" in `/config` says `ask`. The line under the input says
  "Auto". Rules and a small model decide the clear calls, and the rest shows these cards.
- **`--continue`** (`-c`) opens the last conversation of the folder. A session store does not know folders, and one
  Postgres holds those of all projects and bots, so `last.rs` keeps one small file per folder in
  `~/.agentos/chat/last`, written at each message in the chat and after `agentos run` (not with
  `--output-format json`). In `agentos code` it is the newest session of `session/list`. Conversations from before
  this existed (v0.1.53 and older) are not known by folder: `/sessions` opens them.
- **`/undo`** takes back the file changes of the last run that made any. **`/mcp`** shows the MCP servers.
- **`@`** lists the files of the folder that git does not ignore; they are read again at each `@`. The text of a
  named file goes with the message (`chat_text::named_files`), up to 40 KiB each and 10 files, so the model needs no
  step to read it. A longer one it reads itself. A message that joins a running turn carries only the name.
- **`!`** runs a command of the person. The agent gets what it printed with the next message.
- **`/usage`** (`usage.rs`, `specs/usage.md`) shows how much of the 5 hour and the weekly window of the Claude plan is
  used and when each resets, the tokens of this session, and those of today and the last 7 days by model, with the
  part of the input that came from the cache. The status row names both windows while the model is one of the plan.
  The `claude` program tells the limits after an answer; the last ones are kept in `~/.agentos/plan-limits.json`.
  `agentos usage` (`--json`) prints the same without a chat.
- **`/context`** shows what fills the context: estimated parts, and the total that the provider counted.
- **`/compact`** stores a summary as a message that stands for everything before it (`agentos::COMPACTED`). Each later
  run reads the conversation from there on, also after a restart. The earlier messages stay in the store and on the
  screen. A conversation under about 2,000 tokens stays as it is.
- **Saved scripts** of code mode show as "runs the saved script X"
  ([code mode](../architecture/code-mode.md), rule 8).
- **`/memory` and `/fleet`** open a panel beside the conversation, 30 columns wide, or over its end
  in a narrow window. Tab moves the keys between panel and input. `/memory` shows what the agent recalled and saved
  and searches; `/fleet` shows the other agents that FleetOS knows, opens the messages with one and writes to it.
  A session that the person opened shows only as "open": FleetOS does not know whether it works. The list is read
  again when the panel opens, on mail, on news of a worker and when an agent comes or goes.
- **Agents that come and go** (`agentos code`) are named on one quiet line, which is changed in place while it is the last one. During
  a turn it waits for the end, and on the start screen it shows for a moment only.
- **MCP sign-ins** are in `~/.config/agentos/mcp-auth.json`, by the address of the server, so they count in every
  project. Programs that run at the same time lock it while one of them renews a token. `agentos serve` has its own
  file in its workspace.
- **`/gate`** is a panel of the same kind for the connections behind a gateway: what works, what needs a sign-in, and
  the latest calls. Enter tests the chosen one or opens its page to sign in; space turns it off or on for every client.
  It is read again when the panel opens, after each action, when a turn ends and when the terminal gets the focus.
- **Messages of other agents** show as `⇄ name asks`, by the same rules as in [the editor server](acp-server.md) and
  in the same files, named by the conversation. In `agentos code` the agent behind ACP keeps them; the plain chat does
  it itself (`Post`), because its agent runs in the same process. One that arrives during `/context`, `/compact` or a
  `!` command starts a turn afterwards. When a turn fails before the conversation has them, they wait for the next
  message instead of failing again. For another model, `/reload` or a new nickname the old connection is closed before
  the new one is made, because FleetOS gives a name to one connection at a time.
- **Hooks.** `/hooks` lists the commands of the person that run at fixed moments. One that stops something, fails or
  has a message shows in the conversation; one that only works does not. A `PermissionRequest` hook can answer a card
  of the plain chat (`TuiApproval::card`): the first answer counts, and the hook is stopped when the person is first.
- **`--settings`** of `agentos chat` (`config_resolve::Given`) gives one chat hooks, MCP servers and a permission mode,
  so that a program such as FleetOS can open the chat as its worker and answer the cards. `/reload` keeps them. When
  they bring the server of a channel, the chat does not listen to that channel: the program brings the messages.
- **Program status.** The chat tells the terminal what it does with OSC 7501, which Rex shows in its tabs: `idle`,
  `working` with the message, `blocked` with the call that needs an answer, `done` with the answer or `error` until
  the person comes back. It is taken back at the end. Other terminals ignore it, and tmux may not pass it on.
- **Title of the tab** (OSC 0, `status::Told::name`): `AgentOS`, and `<conversation> · AgentOS` once the conversation
  has a name, cut after 60 characters. Without it the terminal keeps the title of the shell or names the tab after a
  running program. A title that a hook writes stays until the conversation changes. At the end the title from before comes back where the terminal
  kept it; else it is empty and the terminal names the tab itself.
- **Model and plan** stand in the header by the names of Claude Code (`Opus 5.6 · Claude Max` for `claude/opus`)
  while the model is one of the Claude plan. At the start and at `/reload` the chat asks the `claude` program for them
  (`claude_code::names`, the `initialize` request of its stream), in the background and without a model request. A
  model it does not list shows as configured, and without a named plan only the model shows. The line under the input
  shows the same name of the model.
- **Images** are pasted or dropped. A thumbnail needs a terminal with kitty graphics; else a caption shows.
- **Links.** A click opens a web or mail address (underlined) in the browser of the computer the chat runs on, also
  one that is broken over rows or cut. `links.rs` marks them in the style of the text and takes the marks off the
  screen before it is shown. The first row of a tool call and changes to files have no links.
- **Copying.** Dragging selects and copies on release: in the conversation, the start screen, a card and the status
  row. In the conversation a double click copies a word or path, a triple click a line. Ctrl+C or Cmd+C while text
  is marked copies it again and does nothing else.

## Configuration

- Model, tools, permissions and MCP servers come from `agentos.jsonc`. Only for the chat are `theme`, `toolCalls`,
  `permissionCards` and `mascotColor`.
- `AGENTOS_TUI_IMAGES=off` switches thumbnails off.

## Failure modes

| What breaks | What the person sees |
|---|---|
| No provider or key | The status row says why; `/model` still opens |
| The session store does not open, or a database does not answer within 5 s | The start screen says why. The chat works and remembers, but only until the program ends |
| A turn fails | A notice in the conversation; the next message goes on in the same session |
| The program is closed during a turn | The turn is cancelled; `/sessions` opens the conversation up to the last stored step |
| The terminal is too low for the help | The help scrolls with the arrows and the wheel |
| No clipboard | "could not reach the clipboard" |

Not there: skills as commands (the model loads them itself), and answering while a card waits. Plan mode is only in
`agentos code` (`acp-server.md`).

## Source pointers

- `crates/agentos-cli/src/tui/mod.rs`: `run`, `start_run`, `TuiApproval`, `AutoTuiApproval`, `Watching`
- `crates/agentos-cli/src/tui/app.rs`: `App`, `Effect`, `COMMANDS`, `PendingApproval`
- `crates/agentos-cli/src/tui/view.rs`: `draw`, `approval_lines`, `draw_help`
- `crates/agentos-cli/src/tui/transcript.rs`: `Transcript`, `render_tool`; `markdown.rs`, `wrap.rs`, `composer.rs`
- `crates/agentos-cli/src/tui/memory.rs`, `fleet.rs`: the panels; drawn by `draw_side` in `view.rs`
- `crates/agentos-cli/src/tui/post.rs`: `Post`, messages of other agents in the plain chat; `tests/chat_mail.rs`
- `crates/agentos-cli/src/tui/status.rs`: `Status`, the program status, and the title; `crates/agentos-cli/src/hooked.rs`: `Hooked`
- `crates/agentos-cli/src/approval.rs`: `grant_of`, `warnings`, shared with the editor server
- `crates/agentos-cli/src/chat_text.rs`: live output, `/undo`, `/mcp`, `/context`, `/compact` and named files,
  shared with the editor server; `crates/agentos-cli/src/tui/files.rs`: the list of `@`

## Related

- [AgentOS in a code editor (ACP server)](acp-server.md), [Coding harness](coding-harness.md)
- [Permissions and approval cards](permissions-and-approval-cards.md), [Auto mode](auto-mode.md)
