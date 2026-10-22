# TUI Architecture (v0.4)

This document describes the terminal UI architecture introduced by v0.4.
It replaces the `println!` REPL as the default interactive surface while
leaving the AgentOS runtime, SDK, session subsystem and HTTP server
untouched.

## Relationship to the SDK

```text
agentos-cli (thin: arg parsing, config resolution, wiring)
   |
   +--> agentos-tui  (new crate: the interactive surface)
   |        |                Agent::stream() / stream_resuming()
   |        |                EventStream (AgentEvent)
   |        |                ApprovalHandler (bridge impl)
   |        |                SessionStore (sessions, resume)
   |        |                construct_provider + list_models (picker)
   |        +--> agentos (SDK) --> agentos-runtime --> provider APIs
```

The TUI is a *consumer* of the SDK. Model switching rebuilds an `Agent`
through the existing `AgentBuilder` path (same as the old CLI's
`/model <spec>`), so permission policy assembly, tool registration, MCP
connections and skills survive a model change.

## Process and threading model

- One process, one Tokio runtime.
- The UI runs on the main task: a `tokio::select!` loop over
  (a) crossterm input events, (b) UI messages from the runtime bridge,
  (c) a low-frequency tick (spinner/elapsed timers).
- Blocking/async work (runs, discovery, session listing, `git branch`)
  happens in spawned tasks that communicate back through bounded
  `mpsc` channels. **The render path never performs model calls, tool
  executions, or blocking I/O.**

```text
Terminal Input --crossterm--> input task --mpsc(64)--> ┐
Runs / discovery / sessions ------mpsc(512)----------> +--> select! loop -> AppState -> ratatui render
Tick timer --------------------------------------------------> ┘
```

Backpressure: history events are cheap chunks; a stuck UI simply makes
`send` await (512 buffer ≫ chunk rate), and the coalescer merges
`ModelResponseChunk` text per wake-up so redraw frequency is bounded.

## State and events

Single authoritative `AppState` (one value in the UI task; only the
render function reads it). Input task and runtime bridge send messages
through `mpsc`; there is one message enum:

- `Input(crossterm::event::Event)` — keyboard+mouse (keyboard only is
  actioned; mouse ignored by default)
- `Runtime(UiRuntimeEvent)` — lifecycle + transcript + approval traffic
- `Tick` — timers

`UiRuntimeEvent` covers: run started/phase changes, streaming deltas,
tool call lifecycle (requested / approved / resolved / started /
completed / failed), run outcomes, usage, approval requests and replies,
model discovery results, session query results, errors.

## Application loop skeleton

```rust
loop {
    terminal.draw(|f| render(f, &state))?;
    match select(input, messages, tick).await { ... update(state, msg) ... }
    if state.should_exit { break }
}
```

Render is idempotent and cheap: each transcript item keeps a
`LineCache { width, lines }` so a change-free item re-renders as
`Range<Line>` arithmetic instead of re-wrapping text. Only the visible
window (conversation viewport) is materialized; item line counts are
cached so a `Vec` of items can be summed to the size of the visible
region. Retention caps: transcript keeps the most recent
`MAX_TRANSCRIPT_ITEMS` (512; user configurable later), tool outputs keep
capped detail pages, so long sessions stay flat in memory.

## Terminal lifecycle safety

- `TerminalLifecycle` RAII guard: on construction enters alternate
  screen + raw mode; on Drop (normal exit, error, panic) disables raw
  mode, restores the cursor and leaves the alternate screen.
- A panic hook installed before any terminal manipulation restores the
  terminal first, then resumes the default hook printing into a
  still-usable terminal.
- Ctrl+C: while a run is active it cancels the run (stop-computing, keep
  the session); while idle the first press clears/hints, the second
  exits. SIGTERM: a task converts the signal into the same graceful
  shutdown path (unix).
- Resize events (crossterm) cause a full invalidate + redraw; the layout
  never panics on tiny terminals — sizes are floored with `u16::max(1,…)`
  and components degrade (header collapses to one line, status bar to no
  branch info, hints hidden).

## Runtime bridge

`RuntimeBridge` owns the current `Agent` + `ResolvedConfig` + session
store handle and exposes operations for the command layer:

- `submit_prompt(text)` — creates/continues a durable session, spawns
  the run task, installs a `CancellationToken`. `Ctrl+C` token-cancels;
  the runtime emits `RunCancelled` and the transcript reflects it.
- `select_model(spec)` — validates and rebuilds the agent
  (`AgentBuilder::model(spec)` — the single canonical
  `<instance>/<model-id>` string prevents prefix duplication); returns
  a `Result` so the UI can show errors inline.
- `refresh_model_catalog()` — per configured provider instance:
  `construct_provider` + `list_models()` in a background task, streaming
  progressive results back to the picker. Errors become per-provider
  notes rendered in the picker.
- `list_sessions()` / `resume(session)` — via the existing store trait.
- Approvals: `ApprovalBridge`. The SDK evaluates policy first; only
  `Ask` decisions reach `request_approval`, which forwards the
  `PermissionRequest` to the UI, awaits a `oneshot` reply
  (AllowOnce / AllowSession / Deny) and caches `AllowSession` decisions
  keyed by `(tool, canonical-args)` inside the bridge. Both the dialog
  and the runtime engine enforce the original decision semantics.

Higher-priority traffic (approval requests) is not starved by
streaming-delta coalescing: deltas go through a coalescer task on a
separate channel; the select loop services approval channels first.

## Command layer

Slash commands (`/model`, `/theme`, `/session`, `/new`, `/resume`,
`/clear`, `/help`, `/tools`, `/agents`, `/status`, `/repl`, `/exit`) are
declared once in a single registry (name, description, arg validation,
completion metadata) consumed by both the composer's inline suggestions
and the command palette. The palette and inline completion share the
same command table so they can never diverge.

## What the TUI deliberately does not do

- It does not reimplement permission semantics, tool execution,
  context compaction, or persistence.
- It does not write to stdout/stderr except under trace logging to
  stderr (which is unbound during TUI mode).
- It does not record token counts unless the runtime supplied a real
  `Usage`; placeholders render as em dashes instead of fabricated zeros.
