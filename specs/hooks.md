# Hooks

Commands of the person that AgentOS runs at fixed moments of a run, in the format of Claude Code. Asked by
兴来大人 on 2026-12-29: "aku butuh fitur terpisah seperti hook seperti di claude code juga". The approach was
approved on 2026-12-29, and building it with `if` and `args` the same day.

Read from https://code.claude.com/docs/en/hooks on 2026-12-29. Claude Code has 35 events; this takes the 9 that a
hook written for Claude Code most likely uses.

On 2027-01-01 兴来大人 asked why FleetOS could not run the real chat of AgentOS as a worker. It needs to answer the
cards and to give one chat its settings: PermissionRequest (R-027) and `--settings` (R-028).

Tools such as CodeOS do not need hooks: they are extensions (`extensions.md`).

## Diagrams

Where the hooks of a turn run:

```mermaid
flowchart TD
    start(["Session starts"]) --> ss["SessionStart"]
    ss --> message["The person writes"]
    message --> ups{"UserPromptSubmit"}
    ups -->|blocked| message
    ups -->|goes on| model["Model"]
    model --> wants{"Wants a tool?"}
    wants -->|yes| pre{"PreToolUse"}
    pre -->|deny| model
    pre -->|"allow, ask or nothing"| rules{"Permission rules"}
    rules -->|no| model
    rules -->|yes| tool["Tool runs"]
    rules -->|ask| card{"Card, and PermissionRequest"}
    card -->|no| model
    card -->|yes| tool
    tool -->|worked| post["PostToolUse"]
    tool -->|failed| fail["PostToolUseFailure"]
    post --> model
    fail --> model
    wants -->|no| stop{"Stop"}
    stop -->|"block: go on"| model
    stop -->|goes on| message
    message -->|"closes it"| finish(["SessionEnd"])
```

## The format

In `~/.config/agentos/agentos.jsonc`, the same as `hooks` in a `settings.json` of Claude Code:

```jsonc
{
  "hooks": {
    "PostToolUse": [
      {
        "matcher": "Edit|Write",
        "hooks": [{ "type": "command", "command": "./format.sh", "timeout": 30 }]
      }
    ]
  }
}
```

## Requirements

### Configuration

- R-001: `hooks` has the form of Claude Code: event, matcher, list of commands with `timeout`. The events are
  SessionStart, UserPromptSubmit, PreToolUse, PermissionRequest, PostToolUse, PostToolUseFailure, Stop, Notification
  and SessionEnd.
- R-002: An event or type of hook that AgentOS does not have is named in a warning and does nothing.
- R-003: Hooks come only from the user's configuration file. Those in a project's file are named in a warning and
  do not run.
  Why: a cloned repository could otherwise run its commands. Claude Code asks whether the folder is trusted, and
  AgentOS has no such question yet.
- R-004: `"disableAllHooks": true` switches all of them off.
- R-028: `agentos chat --settings <file or JSON>` gives one chat more hooks, `mcpServers` and `permissions.mode`, in
  the form of the configuration file. Nothing is saved, `/reload` keeps them, and a key it does not know is an error.
  Its hooks run beside those of the file, and also when that one has `disableAllHooks`. A server it gives takes the
  place of one with the same name, and the channel of an extension through that server is not used.
  Why: a program that opens the chat and answers for the person depends on them, and it brings the messages itself.
- R-005: A matcher that is empty, missing or `*` matches all. One of only letters, digits, `_`, `-`, space, `,`
  and `|` is a list of whole names. Any other is a regular expression that may match anywhere in the name.
- R-006: A matcher knows a tool by its name in AgentOS and by the one in Claude Code: `Bash` is `shell`, `Edit` is
  `edit_file`, `Write` is `write_file`, `Read` is `read_file`, `Glob` is `glob` and `Grep` is `grep`. An MCP tool
  is `mcp__<server>__<tool>`, also when it is called from Code Mode.

### Running

- R-007: A hook gets one JSON object on standard input with `session_id`, `cwd`, `hook_event_name`,
  `permission_mode` and the fields of its event, named as in Claude Code. `tool_name` and the fields of
  `tool_input` are those of Claude Code where R-006 names a pair. `session_id` opens the conversation again with
  `--session`; a new one in the plain chat has that id only once its first message is taken, so its SessionStart and
  first UserPromptSubmit have a passing one.
- R-008: `CLAUDE_PROJECT_DIR` and `AGENTOS_PROJECT_DIR` name the project's folder. Keys and tokens of AgentOS
  are not in the environment.
- R-009: All hooks that match run at the same time, and the same command runs once. Each may take 600 s, 30 s for
  UserPromptSubmit and 1.5 s for SessionEnd, unless `timeout` says otherwise. One that takes longer is stopped
  with everything it started.
- R-010: Exit code 0 is success, and a JSON object on standard output is read. Exit code 2 blocks, with standard
  error as the reason. Any other code is an error that the person sees and that blocks nothing.

### What a hook can do

- R-011: PreToolUse with `deny` stops the call and the model gets the reason. With `ask` the person is asked. With
  `updatedInput` the call runs with that input, after a new look at the permission rules.
- R-012: PreToolUse with `allow` skips the question of the person, but not a rule that denies, plan mode, or the
  card of a dangerous command.
- R-013: When hooks disagree, `deny` wins over `ask`, and `ask` over `allow`.
- R-014: UserPromptSubmit can block a message, and the person sees why. What it prints is added to the message for
  the model. SessionStart adds in the same way.
- R-015: PostToolUse and PostToolUseFailure can add text to the result that the model gets.
- R-016: Stop with `block` makes the model go on with the reason. `stop_hook_active` is then true for the next
  Stop, and after 8 in a row without a tool call the turn ends.
- R-017: `continue: false` ends the turn, and the person sees `stopReason`.
- R-018: Text from a hook over 10,000 characters is cut, and the text says so.

- R-021: `if` on a hook of a tool call, such as `Bash(git push *)`, `Edit(src/**)` or `WebFetch(domain:docs.rs)`,
  narrows it to the calls that the permission rule fits. With `args`, `command` is a program that runs without a shell.
- R-022: `"onFailure": "block"` makes a PreToolUse, UserPromptSubmit or Stop hook that fails or takes too long
  block. Without it a failure blocks nothing (R-010).
- R-023: `terminalSequence` reaches the terminal only when it consists of OSC 0, 1, 2, 9, 99 or 777, or a bell. Any
  other is left out.
- R-024: SessionStart gets the path of a file in `CLAUDE_ENV_FILE`. The variables it writes there are set for every
  command that the agent runs in the session. The first message waits for the end of these hooks.
- R-025: `"async": true` starts a hook and goes on. What it says for the model comes with the next message or call.
- R-026: PostToolUse with `updatedToolOutput` replaces the result that the model gets.
- R-027: PermissionRequest runs when the plain chat shows a card for a call, with the whole call. `allow` or `deny` in
  `decision.behavior` answers the card in place of the person, also that of a dangerous command; a `deny` tells the model
  its `message`. A hook that says nothing or fails leaves the card. The first answer counts, and when it is the person's
  the hook is stopped. `updatedInput` is refused, because the card showed another call. Words that come with a denial,
  of the hook or of the person, are in the turn before it goes on, also when a UserPromptSubmit hook takes its time.
  Why: one step later they stopped the next call, which then never got its card.

### What the person sees

- R-019: A hook that blocks, fails or has a `systemMessage` is shown with its command. One that only succeeds is
  not.
- R-020: `/hooks` lists the hooks by event, with where they come from.

## Success criteria

- SC-001: The example hooks of the Claude Code page for the events above work with no change, but for `updatedInput` of
  PermissionRequest (R-027).

## Not included

- The types `http`, `mcp_tool`, `prompt` and `agent`, `asyncRewake`, and the other 26 events. They are named in a
  warning.
- PermissionRequest outside the plain chat: with `agentos code` and in an editor the client answers, and `agentos run`
  asks on its own.
- The fields `transcript_path`, `background_tasks`, `session_crons` and `mcp_server` on standard input: there is no
  transcript file, and the rest is not known where hooks run.
- The answers `reloadSkills`, `watchPaths`, `initialUserMessage` and `sessionTitle`. They do nothing. `defer` counts
  as `ask`.
- Hooks in `agentos serve`. In `agentos run`, Notification does not run, and Ctrl+C ends it without SessionEnd.
