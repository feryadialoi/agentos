# Coding harness

What AgentOS needs to compete with Claude Code on coding tasks, on any model. Asked by 兴来大人 on
2026-12-26. Status: approved on 2026-12-27.

Found on 2026-12-26 with Sonnet on a small Rust project, not assumed:

- The project's `AGENTS.md` was ignored: a rule in it (a changelog line for every fix) was not followed.
- The model wrote a test and tried to run the tests without being told. A stronger model does this by
  itself, so checking matters most for weaker models and for rules that must always hold.
- CodeOS, MemoryOS and SpecOS connect through MCP, and the model chose CodeOS by itself. Every lookup
  needed an approval, although CodeOS marks 22 of its 38 tools as read-only and MemoryOS 8 of 15.
- Two edits of one file in the same response lost one of them. Fixed apart from this spec, on branch
  `fix/parallel-edits`.

## Diagrams

What each part adds around the model:

```mermaid
flowchart LR
    rules["AGENTS.md of the project<br/>and its folders"] --> prompt["System prompt"]
    notes["Instructions of<br/>MCP servers"] --> prompt
    prompt --> model["Model"]
    model <--> tasks["Task list"]
    model --> edit["File tools"]
    model --> shell["Shell"]
    model --> mcp["MCP tools"]
    edit --> undo[("Undo log")]
    shell --> background["Background commands,<br/>end with the run"]
    shell -->|"first quarter and last<br/>three quarters"| model
    mcp -->|"read-only and trusted:<br/>no approval"| model
```

The finish check:

```mermaid
flowchart TD
    done["Model wants to finish"] --> changed{"Files changed?"}
    changed -->|no| finish["Run ends"]
    changed -->|yes| check["Run the finish check"]
    check --> ok{"Passed?"}
    ok -->|yes| passed["Run ends:<br/>the check passed"]
    ok -->|no| third{"Third failure?"}
    third -->|no| back["Model gets the output<br/>and goes on"]
    back --> done
    third -->|yes| failed["Run ends:<br/>the check still fails"]
```

## Requirements

### Project rules

- R-001: `AGENTS.md` in the workspace root is part of the system prompt of every run of a coding agent.
  Without one, `CLAUDE.md` is used. The assistant profile does not read them.
  Why: several people talk to an assistant, and one who gets it to write such a file would give it
  standing orders for everyone.
- R-002: When a tool first touches a file under a folder with its own `AGENTS.md`, the model gets that
  file's text with the tool's result, once per run, and again after compaction.
- R-003: Rules over 32 KiB are cut, and the text says so.
- R-004: Rules cannot allow a tool that the permission settings ask about or deny.
  Why: a cloned repository could otherwise give itself permissions.

### Command output

- R-005: Output over the limit keeps its first quarter and its last three quarters, with a line that says
  how much is missing.
  Why: today the end is cut, and the end is where a compiler or test names the error.
- R-006: A command stopped by its time limit returns what it printed until then.

### 兴来大人's own tools

- R-007: An MCP server entry with `"trustReadOnly": true` runs the tools it marks as read-only without an
  approval. Without the setting nothing changes.
- R-008: The instructions a connected MCP server sends are part of the system prompt, up to 4 KiB per
  server, marked as coming from that server.

### Finish check

- R-009: `agent.finishCheck` names a command, such as `specos check` or `cargo test`. When a run changed
  files and the model wants to finish, the command runs first.
- R-010: When it fails, the model gets its output and goes on. After 3 failures the run ends and its answer
  says that the check still fails.
- R-011: A run that changed no file finishes without the check.
- R-019: The answer ends with a line that says whether the check passed or still fails.
  Why: without it the model told the person that nothing had been tested, right after the check passed.
- R-012: The command comes only from the owner's configuration, never from the project's rules.

### Long work

- R-013: The model can keep a task list, which the person sees when it changes and which survives compaction.
- R-014: The shell tool can start a command in the background. The model can read its new output and stop it,
  and is told with the next result when it ends.
- R-015: No background command outlives its run.

### Undo

- R-016: `agentos undo` restores the files that the last run changed with the file tools, new files included.
  Why a command: `agentos` has no interactive chat yet. The chat on `feat/tui` can offer the same as `/undo`.
- R-017: A file changed by something else since then is left alone and named.
- R-018: `agentos undo` says that changes made by shell commands or subagents are not covered.

## Success criteria

- SC-001: The probe of 2026-12-26 follows all three rules of its `AGENTS.md`.
- SC-002: On the `versus-coding` suite, with the same model, the success rate is not below Claude Code's.

## Order

1. Command output, project rules, own tools: small, and each fixes something seen in the probe.
2. Finish check.
3. Task list, background commands, undo.

## Not included

- Web search. It comes from an MCP server today.
- An own code index. CodeOS does that.
