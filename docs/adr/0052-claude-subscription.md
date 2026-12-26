# ADR 0052: The owner's Claude subscription as a model provider

Date: 2026-12-26
Status: Accepted

Spec: `specs/claude-subscription.md`. Code: `crates/agentos-provider/src/claude_code/`
and `mcp_bridge.rs`.

## Context

The owner wants AgentOS to run on their own Claude plan, not on API credits, and
does not want AgentOS to depend on one vendor. Anthropic limits a subscription
login to Claude Code and its own programs, so AgentOS may not call the Claude API
with it. Claude Code runs its own tool loop, while AgentOS keeps tools,
permissions, history and budgets in its own.

## Decision

**A provider that runs the `claude` program.** Provider type `claude-code` starts
the installed, signed-in program as a child. AgentOS never reads the login. The
child gets no tools, settings, hooks or sessions of its own, and an allowlisted
environment without `ANTHROPIC_API_KEY`, which would take precedence over the plan
and bill the API.

**Tool calls stay in AgentOS.** The child is offered the tools of the model request
through an MCP server on 127.0.0.1 with a random token per run. That server runs
nothing. It holds each call open until the executor has decided, run the tool and
sent the result with its next model request. To the executor it looks like any
other provider, so permission cards, events, storage and budgets are unchanged.

**One child per run.** It serves every model request of the run as long as the
conversation it saw is unchanged. After compaction, and at the start of each run, a
new child gets the conversation as text.

**Only the owner.** Anthropic forbids routing other people's requests through a
personal plan. Model requests carry their origin (`RequestOrigin`: which run, and
whether it is the owner's). A provider says whom it serves (`Provider::serves`),
and a fallback chain leaves out one that does not, without a cool-down or an alert.
An unknown requester is not the owner.

**A lifeline.** The child runs under a small shell script that waits on a pipe
AgentOS holds. When AgentOS ends in any way, the system closes the pipe and the
script ends the child, so nothing goes on using the plan.

**Neutral core.** What `agentos-core` gained names no vendor, the stored session
format did not change, and the MCP bridge knows nothing about Claude.

## Alternatives rejected

- **Calling the API with the subscription's token.** Not allowed by the terms.
- **The official Rust SDK.** It needs an API key, which is what the owner does not
  want, and adds a vendor dependency. Parked in `specs/anthropic-sdk.md`.
- **The plan's monthly API credits.** The owner decided against them.
- **Letting Claude Code run its own tools.** Permission cards, history and budgets
  would then be Claude's, and AgentOS would be a wrapper around it.
- **Resuming Claude's own sessions.** The history would live in two places and
  could not move to another provider.

## Consequences

- A child uses about 230 MB, so 4 run slots can need about 0.9 GB.
- The plan's limits are shared with the owner's own use of Claude Code. A fallback
  model takes over when one is reached (`ProviderError::PlanLimit`).
- `max_output_tokens` and `temperature` are not passed on: the program has no
  option for them.
- The tool call id in `_meta["claudecode/toolUseId"]` is not documented by
  Anthropic. Without it, calls are matched by name and arguments, in order.
- Anthropic's terms describe plan limits as meant for ordinary individual use and do
  not mention a personal bot. Serving only the owner is the careful reading, not a
  permission. If it ends, `model` is changed and nothing else.
- Not verified yet: a real Discord conversation, the VPS, an approval that waits for
  hours (330 s was tested), and a plan limit that is really reached.
