# Usage

What AgentOS used, and how much of the Claude plan is left. Asked by 兴来大人 on 2026-12-31: "start building the
telemetry usage like usage, claude 5h weekly cache hit etc etc".

## Diagram

```mermaid
flowchart LR
    claude["claude program"] -->|"limits, after an answer"| reader["Reader of the program"]
    reader --> latest["Latest limits<br/>of this process"]
    latest --> sheet["/usage and status row"]
    latest --> kept["~/.agentos/plan-limits.json"]
    kept -->|at the next start| sheet
    model["Every model call"] -->|"input, from cache, output"| runs["Table runs"]
    runs --> sheet
    runs --> command["agentos usage"]
```

## Requirements

### Claude plan

- R-001: The 5 hour and the weekly window show how much of each is used and when it resets, as the `claude` program
  reports them after an answer. Nothing else is asked for them, and AgentOS never reads the login of Claude Code.
- R-002: The last known numbers show at the next start too, with their age. A window that has reset since then does
  not show its old number.
- R-003: The status row of the chat names both windows while the model is one of the Claude plan.
- R-009: While the model is one of the Claude plan, the header of the chat shows the model and the plan by the names
  that Claude Code shows, as in `Opus 5.6 · Claude Max` for `claude/opus`. The `claude` program tells both without a
  model request. The chat does not wait for it, and what it does not name shows as configured. The line under the
  input names the model the same way, without the plan. Asked by 兴来大人 on 2027-01-01.

### Tokens and cache

- R-004: `/usage` shows for this session: model calls, input, output, and the part of the input that came from the
  cache of the provider.
- R-005: `/usage` and `agentos usage` show the same for today and the last 7 days, by model. Days are those of the
  computer's own time zone.
- R-006: Runs from before the cache was recorded count as tokens, not as a cache that missed.
- R-007: The answer says what it covers: this folder, or everything in the shared database.
- R-008: `agentos usage --json` gives the numbers to other programs.

## Not included

- Money. Prices are not in the codebase (ADR 0047), and turns on the plan cost none.
- What Claude Code itself used. The plan windows include it, the tokens do not.
- Asking Anthropic for the limits without a message. That needs the login token of Claude Code.
