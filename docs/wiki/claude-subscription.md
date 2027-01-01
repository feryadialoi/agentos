---
title: Claude subscription
last_synthesized: 2027-01-01
sources: [ADR 0052, ADR 0046, specs/claude-subscription.md]
---

# Claude subscription

## Purpose

Lets the owner's own Claude plan answer, instead of API credits, without tying
AgentOS to Claude. It answers only the owner. It does not call the Claude API, and it
does not use Claude Code's tools, settings or sessions.

## How it works

- **A program as a model.** Each run starts the signed-in `claude` program as a child
  with no tools of its own. It streams text and tool calls like any other provider.
- **Tools.** The child sees the tools of the model request over a local MCP server
  (127.0.0.1, one random token per run). A call is held open there while the executor
  checks permission, shows a card and runs the tool. The result goes back with the
  next model request. A held call has no time limit.
- **One child per conversation.** Later requests of the run continue in it while the
  messages it saw are unchanged. After the answer it waits for the next message of the
  same conversation, and answers it without starting and reading everything again. At
  most 2 children wait, each for at most 30 minutes. A change of model, effort, system
  prompt, tools or earlier messages (compaction) starts a new child. A new child gets the
  earlier conversation as text, tool calls and results included; images only from the
  newest message.
- **A message while it works.** It goes to the child as a message of the person, just
  before the tool results, and the model reads it at its next step. Notes of AgentOS
  itself travel inside the last tool result.
- **Only the owner.** The CLI and TUI, a Discord turn whose author is bound to
  `operator`, and an HTTP request with the configured API key. Subagents, reminder
  turns and summaries count as the person they act for. Everyone else, and a request
  whose requester is unknown, gets the next fallback model. That is not a failure: no
  cool-down, no owner alert.
- **Independent.** Sessions are stored in the same neutral format, so a conversation can
  move to another provider and back. Without a `claude-code` entry the program is never
  looked for.
- **Ending.** Dropping an unfinished answer, or ending a run that waits for tool results,
  sends SIGTERM to the child's process group, and SIGKILL 2 s later. If AgentOS itself is
  killed, the pipe on which it sends messages closes and a small watcher does the same.
- **Tokens.** Input counts what was read from and written to the prompt cache.

## Configuration

```jsonc
"model": "claude/opus",
"fallback_models": ["opencode/glm-5.3-flash"],
"providers": { "claude": { "type": "claude-code" } }
```

| Key | Default | Meaning |
|---|---|---|
| `type` | | `claude-code` |
| `command` | `claude` | The program, as a name on `PATH` or a path |

Models: `opus`, `sonnet`, `haiku`, `fable`, or a full model id. `apiKey`, `apiKeyEnv`,
`baseURL` and `headers` are refused. Sign in with `claude auth login`. On a server
without a browser, run `claude setup-token` and set `CLAUDE_CODE_OAUTH_TOKEN` for the
AgentOS process. `agentos doctor` shows the version and the login.

## Failure modes

- **Plan limit reached:** `plan_limit`, not retried, next fallback model. Without one the
  error says when the limit resets.
- **Signed out or not installed:** `auth`, next fallback model. The error names the
  command that fixes it.
- **The child dies in the middle:** `network`, handled by the same-turn retry.
- **No fallback model, and someone else asks:** the turn fails with a message that the
  model is reserved for the owner.
- **`ANTHROPIC_API_KEY` is set:** it is not passed on, so the API is never billed.
- **A long next message (fixed after 0.1.66):** one of more than about 8 KB was never answered on macOS, and the child
  stayed behind when AgentOS ended. `claude` stops reading a named pipe once it was full, so it now reads from an
  ordinary one (`RUN_WITH_LIFELINE`).
- **Memory:** about 230 MB per child, also for the 2 that may wait for a next message.
- **Not verified:** real Discord turns, the VPS, an approval that waits for hours, a plan
  limit that is really reached.

## Source pointers

- `crates/agentos-provider/src/claude_code/mod.rs`: `ClaudeCodeProvider`, `Live::continues`,
  `Live::follows` and `keep` (the next message), `Live::deliver`, `Turn`, error mapping.
- `crates/agentos-provider/src/claude_code/process.rs`: arguments, `PASSED_ENV`,
  `RUN_WITH_LIFELINE`, `status`.
- `crates/agentos-provider/src/claude_code/transcript.rs`: the conversation as text.
- `crates/agentos-provider/src/mcp_bridge.rs`: `McpBridge`.
- `crates/agentos-core/src/model.rs`: `RequestOrigin`; `provider.rs`: `serves`,
  `complete_stream_for`, `run_finished`, `PlanLimit`.
- `crates/agentos-runtime/src/executor.rs`: `RunToolPolicy::owner`, `RunFinished`.
- Tests: `crates/agentos-provider/tests/claude_code.rs`,
  `crates/agentos/tests/claude_subscription.rs`.

## Related

[Model fallback](model-fallback.md), [Token budgets](token-budgets.md),
[Permissions and approval cards](permissions-and-approval-cards.md), ADR 0052.
