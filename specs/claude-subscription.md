# Claude subscription

Lets AgentOS use 兴来大人's own Claude subscription as its model, by running the installed and
signed-in `claude` program (Claude Code) as a child process. AgentOS stays in charge of tools,
permissions, history and budgets. Asked on 2026-12-26: "not api credits, just use my subs".
Status: approved on 2026-12-26.

- AgentOS never reads, stores or sends the subscription login. Only the `claude` program uses it.
  Why: Anthropic limits that login to Claude Code and its own apps
  (https://code.claude.com/docs/en/legal-and-compliance).
- Only the owner's own turns use the subscription. Other people's turns use another model.
  Why: the same page forbids routing other users' requests through a personal plan.

## How one turn works

```mermaid
sequenceDiagram
  participant E as AgentOS executor
  participant P as claude-code provider
  participant C as claude program
  E->>P: model request (history, tools)
  P->>C: start, history on stdin, tools over local MCP
  C-->>P: text and tool calls, streamed
  P-->>E: tool calls
  C->>P: MCP tools/call (held open)
  E->>E: permission check, approval card, run the tool
  E->>P: next model request with the results
  P-->>C: answer the held MCP call
  C-->>P: final answer
  P-->>E: completed
```

## Requirements

### Setup

- R-001: A `providers` entry with `"type": "claude-code"` makes `<name>/<model>` usable as
  `model`, as a fallback model and as a subagent model. An optional `command` names the program;
  the default is `claude` on `PATH`.
- R-002: `agentos doctor` reports for each such entry whether the program was found, its version,
  and whether it is signed in with a subscription, without sending a model request.
- R-003: The child gets an allowlisted environment that never contains `ANTHROPIC_API_KEY`,
  `ANTHROPIC_AUTH_TOKEN` or `ANTHROPIC_BASE_URL`. `CLAUDE_CODE_OAUTH_TOKEN` (made with
  `claude setup-token`, for a server without a browser) is passed on when it is set.
  Why: an API key takes precedence over the plan and would bill the API without a word.
- R-004: The value of `CLAUDE_CODE_OAUTH_TOKEN` never appears in a log, an error or debug output.

### Tools stay with AgentOS

- R-005: The child is started with no built-in tools, no user settings, hooks or plugins, and no
  MCP server except the one AgentOS provides for that run.
- R-006: The child is offered exactly the tools of the model request, under their AgentOS names in
  every event, stored message and approval card.
- R-007: A tool call runs only after the AgentOS permission engine allows it. A denied call reaches
  the model as an error result.
- R-008: Several tool calls in one response each get their own result, matched by tool call id.
- R-009: A call that waits 6 minutes for an approval card still gets its result afterwards.
- R-010: The MCP endpoint listens on 127.0.0.1 only and refuses a request without the random token
  made for that run.
- R-011: A tool result of up to 200,000 characters reaches the model whole.
  Why: Claude Code by default moves text over 50,000 characters into a file, and the model has no
  tool to read it.
- R-012: A message sent while the bot works reaches the model as a message of the person, at its
  next step after the tool results. Other text that AgentOS adds next to tool results (the
  stuck-loop note) reaches the model with those results.
  Why: inside a tool result the model takes the person's words for the words of a tool, and does
  not follow them (seen on 2026-12-30).

### Conversation

- R-013: A run starts one child, and every later model request of that run continues in it.
- R-014: The child gets the earlier conversation as text in its first message, including tool calls
  and their results, marked as a record of what happened.
- R-015: Images in the newest user message reach the model as images.
- R-016: When the messages the child has already seen are changed, as compaction does, the next
  request starts a new child from the changed conversation.
- R-017: Text reaches the caller while it is generated, not only at the end.
- R-031: The next message of a conversation goes to the child that gave the last answer, as long as
  the model, effort, system prompt, tools and earlier messages are the same. Otherwise a new child
  starts.
  Why: a new child has to start and read the whole conversation again before each answer.
- R-032: A next message of any length reaches the child.
  Why: up to 0.1.66 one of more than about 8 KB (a paste, a file, recalled memories) was never answered and the run
  waited for good. On macOS `claude` stops reading a named pipe once it was full, so it gets an ordinary one. Found
  on 2027-01-01.

### Limits and failures

- R-018: Reported input tokens include tokens read from and written to the prompt cache, so budgets
  and usage records count everything the model read.
- R-019: When the plan's usage limit is reached, the request moves to the next fallback model
  without retries. With no fallback, the error says that the plan limit was reached and when it
  resets.
- R-020: When the program is missing or signed out, the request moves to the next fallback model.
  With no fallback, the error names the command that fixes it.
- R-021: When the child dies before a response is complete, the request fails with a retryable error.
- R-022: When a run fails, is cancelled or loses its client, its child and everything the child
  started are gone within 5 seconds. After a finished answer the child may wait for the next
  message (R-031): at most 2 wait, each for at most 30 minutes. All are gone within 5 seconds after
  AgentOS ends.

### Only the owner

- R-023: The provider answers only requests made for the owner: the CLI and TUI, a Discord turn
  whose author is bound to `operator`, and an HTTP request that carries the configured API key.
- R-024: A request for anyone else, or whose requester is unknown, goes to the next fallback model.
  It does not start the subscription's cool-down.
- R-025: With no other model configured, a request for anyone else fails with a message that says the
  model is reserved for the owner.
- R-026: A summary request made by compaction counts as made by the person whose run it is.

### Independence

- R-027: A session started on the subscription continues on a provider of another family with its
  whole history, tool calls included, and the other way round.
- R-028: Removing the `claude-code` entry and changing `model` is enough to stop using it.
- R-029: With no `claude-code` entry configured, the `claude` program is never looked for or started.
- R-030: The stored session format is the same whichever provider answered.

## Success criteria

- SC-001: On 兴来大人's Mac the first text of a short answer arrives within 5 s. The test of
  2026-12-26 took 0.6 s to start and 1.7 s to the first output, with Haiku 5.5.
- SC-002: In a real Discord conversation the owner gets an answer from Claude, approves a card, and
  sees the tool's result in the answer.

## Checked on 2026-12-26 with Claude Code 2.1.358

- It runs on the Max login with AgentOS's tools only, and holds a call open until it is answered.
- Each MCP call carries the tool call id in `_meta["claudecode/toolUseId"]`. The docs do not mention
  this field, so a missing id must be handled: match by tool name and arguments, in order.
- One child uses about 230 MB of memory, so 4 run slots need about 0.9 GB.

## Not included

- Calling the Claude API with the subscription login.
