# Anthropic SDK

Moves the `anthropic` provider (the Claude API, paid with an API key) from hand-written HTTP to
Anthropic's official Rust crate `anthropic`, and makes it work with current Claude models. The
subscription does not use this provider: see [claude-subscription](claude-subscription.md).
Status: parked on 2026-12-26, because AgentOS will not use an API key and should not depend on one
vendor.

## Diagrams

One model request through the new provider:

```mermaid
sequenceDiagram
    participant Runtime
    participant Provider as anthropic provider
    participant SDK as anthropic crate
    participant API as Claude API
    Runtime->>Provider: request
    Note over Provider: marks for caching, drops temperature,<br/>keeps thinking of this run
    Provider->>SDK: request with baseURL and headers
    loop at most 5 attempts
        SDK->>API: HTTP request
    end
    API-->>SDK: stream of events
    SDK-->>Provider: typed events
    Note over Provider: skips types it does not know
    Provider-->>Runtime: AgentOS events, same order as before
```

Where a thinking block may go:

```mermaid
flowchart LR
    think["Thinking block"] --> same["Next request of the same run,<br/>same provider, unchanged"]
    think -.-x|never| store["Session store"]
    think -.-x|never| person["The person"]
    think -.-x|never| other["Another provider family"]
```

## Requirements

### Same behaviour as today

- R-001: A streamed answer gives the same AgentOS events, in the same order, as before the change,
  for text, for tool calls and for several tool calls in one response.
- R-002: Each HTTP status and each in-stream error maps to the same AgentOS error class as before.
- R-003: One model request causes at most 5 HTTP attempts, the limit of AgentOS's own retry policy.
  Why: the SDK also retries, and the two would multiply.
- R-004: A tool call whose arguments were cut off is reported as cut by the token limit.
- R-005: A stream that sends nothing for the configured idle time ends with a `network` error.
- R-006: The API key never appears in a log, an error or debug output.
- R-007: An event, block or delta type the SDK does not know is skipped, and the answer continues.

### Fixed

- R-008: `baseURL` of an `anthropic` provider entry is used for every request.
  Why: today it is accepted and ignored.
- R-009: The `headers` of the entry are sent with model listing too.
- R-010: No empty text block is ever sent.
  Why: today a thinking block leaves one behind in the history.
- R-011: A request with a temperature is sent without it, and one warning is logged per process.
  Why: the API version the SDK uses rejects it, and compaction always sets one.

### Thinking

- R-012: Thinking blocks of the current run are sent back unchanged with the tool results that follow.
- R-013: Thinking blocks are never written to the session store or shown to the user.
- R-014: After compaction, no thinking block from before it is sent.
  Why: current models reject thinking whose earlier conversation was changed.
- R-015: Another provider family never receives a thinking block.

### Prompt caching

- R-016: Every request marks the system prompt with tools, and the end of the conversation, for
  caching.
- R-017: Reported input tokens include tokens read from and written to the cache.

## Success criteria

- SC-001: In a live run with three tool calls, the second and later requests read most of their
  input from the cache.

## Notes

- The crate needs Rust 1.94.1, so `rust-version` rises from 1.85. The toolchain here is 1.95.0.
- The crate is a public beta. Its version is pinned exactly, and an update is its own change.
