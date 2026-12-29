---
title: Claude subscription
last_synthesized: 2026-12-26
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
- **One child per run.** Later requests of the run continue in it while the messages it
  saw are unchanged. After compaction a new child starts. A new child gets the earlier
  conversation as text, tool calls and results included; images only from the newest
  message.
- **Only the owner.** The CLI and TUI, a Discord turn whose author is bound to
  `operator`, and an HTTP request with the configured API key. Subagents, reminder
  turns and summaries count as the person they act for. Everyone else, and a request
  whose requester is unknown, gets the next fallback model. That is not a failure: no
  cool-down, no owner alert.
- **Independent.** Sessions are stored in the same neutral format, so a conversation can
  move to another provider and back. Without a `claude-code` entry the program is never
  looked for.
- **Ending.** Dropping the answer or ending the run sends SIGTERM to the child's process
  group, and SIGKILL 2 s later. If AgentOS itself is killed, a pipe it holds closes and a
  small watcher does the same.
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
- **Memory:** about 230 MB per running child.
- **Not verified:** real Discord turns, the VPS, an approval that waits for hours, a plan
  limit that is really reached.

## Source pointers

- `crates/agentos-provider/src/claude_code/mod.rs`: `ClaudeCodeProvider`, `Live::continues`,
  `Turn`, error mapping.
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
