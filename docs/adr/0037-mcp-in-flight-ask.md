# ADR 0037: In-flight approval for MCP tools in Code Mode

Date: 2026-11-05
Status: Accepted
Supersedes ADR 0036's `Ask => Deny` clamp and its outer `mcp_execute` ask, and
ADR 0027's "ask-pending approvals surface as a denial" consequence.

## Context

ADR 0036 gave `permissions.mcp` a rule vocabulary but kept `ask` as a denial
inside the sandbox, so a tool with an `ask` rule failed without a human seeing
it. The only card a Discord user saw was the outer `mcp_execute` ask, which named
a script rather than a tool. Reading the code also turned up these gaps:

- "Always allow" was keyed on tool + exact arguments in the broker, while the
  card said "prompts for this tool are off". (ADR 0036 described it as minting
  `mcp_execute -> allow`; the broker key included the script text.)
- The `Tools:` card field read the `script` input key, but `mcp_execute` takes
  `code`, so the field was always empty.
- `permissions.tools."server.tool"` stopped binding Code Mode once ADR 0036
  moved the gate off the session policy, although the guide still promised it.
- An unmatched read-only MCP tool auto-allowed under a `deny` session default.
- `git_status` and `git_diff` raised cards under an `ask` default because the
  built-in override list named them, despite being read-only.

## Decision

**`ask` parks the script.** `McpCallGate::authorize` stays a pure decision. When
it returns `Ask`, the Code Mode router calls the run's approval handler while the
script stays blocked on its bridge call, then returns the result or a catchable
`permission_denied` error. In the server that handler is the per-run
`PermissionBroker` scope, so the Discord card, audit rows, and permission events
are the same as for outer tools. With no approval path (`approval: None`) or the
builder's default deny-all handler, `ask` is still a denial.

**`ToolContext` carries the approval path.** `ToolContext` gains
`approval: Option<Arc<dyn ApprovalHandler>>`, which the executor fills with the
run's effective handler. The gate trait is unchanged.

**A parked ask ends with its tool call.** If the `execute` future is dropped
(the executor's tool timeout) or the run is cancelled, the ask is cancelled: its
row and event resolve as `cancelled`, the status overlay is restored, and a later
click gets a refusal. A late click cannot run a tool nobody is waiting for.

**No outer ask.** A script reaches nothing except through the gate: the sandbox
has no filesystem, network, process, or environment access, and its only other
bridge ops read the tool catalog. So `session_policy` allows `mcp_execute` and
`mcp_discover` under every default, and all decisions are per inner tool id. An
operator rule in `permissions.tools` on either name still wins, including `deny`
and `ask`. This lives in the policy used by CLI and server assembly, paired with
`McpToolPolicy`. Eval harness and team role agents build their own gates and
policies and are unchanged.

**"Always allow" grants exactly what the card names.**

| Tool | Grant covers | Key |
| --- | --- | --- |
| MCP id (`server.tool`) | that id with any arguments | session + id |
| Built-in (`shell`, ...) | that exact request | session + tool + arguments |

A built-in like `shell` spans every possible command, so a tool-wide grant would
be a much larger promise than the card shows.

Update 2026-12-07: a `shell` grant is now one grant per command name the card
lists (`du`, `sort`, `head`), with any arguments, like a terminal agent's `du:*`
rule; the card names those commands. A command with `$` or a backtick keeps the
exact-request key, and a root or dangerous command never uses a grant. A read-only
command (`command_risk::is_read_only`) runs without a card for an operator. The grant is only consulted when
the resolver returns `Ask`, so explicit `deny` and `allow` rules beat it. It is
stored before the run wakes, so the script's next call to that id finds it.

**Grants are in memory.** They last until restart or session deletion. Discord
re-binds a chat to the same session after a restart, but the grants do not
survive, so the next call asks again. This fails towards asking.

**Resolver precedence** is unchanged: exact id, longest `*` pattern, server rule,
`mcp.default`. Then the session default, with one correction: the read-only pass
exists only under an `ask` default. `deny` denies and `allow` allows, matching
built-ins. `permissions.tools` entries containing a dot are exact rules, and
`permissions.mcp.tools` wins for the same id.

**Built-in policy is by side-effect class.** Under `ask`, read-only tools run and
everything else asks, with no name list to keep current.

**Click authorization.** The click re-resolves the user against the binding
table before touching the token, as before. A permission card also records its
conversation and is only decidable from there. Any bound user in that
conversation may decide, and the first click wins (gateway policy §17). There is
no per-turn owner check: a turn does not belong to the user who started it.

**Card content.** Title and summary are bounded for Discord's limits (256 for the
title, 900 for the summary against the 1024 field limit). Arguments are shown as
compact JSON, with values under credential-looking keys replaced by `[redacted]`
and mentions neutralized. Redaction covers the card only: full arguments still
reach the permission table and events, as they do for every tool. Each ask gets
its own card, and the status stays `waiting_permission` until the last pending
ask resolves.

## Consequences

- An `ask` rule reaches a human on Discord and the same script continues.
- The approval wait counts against the tool call's time budget unless the
  executor-level timeout and script deadline exclude it, which is separate work.
  Until then a slow click produces a timed-out call and a refused click.
- Remote MCP tools are all classified `ExternalProcess` by `McpToolAdapter`, so
  the read-only pass does not apply to them today. A probe like `jev_health` now
  raises a card under an `ask` default unless a rule allows it. Trusting
  `readOnlyHint` from a remote server would let that server opt out of asks, so
  this ADR does not.
- Subagents built by `DefaultAgentFactory` have no approval path and no MCP
  tools: their reads pass, anything that would ask is denied at once. They do not
  inherit the session policy, so `delegate` follows the `deny` default unless an
  operator rule allows it.
