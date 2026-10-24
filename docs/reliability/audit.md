# AgentOS v0.5 — Reliability & Production Hardening Audit

> Phase 0 deliverable. Every claim below was verified by reading the current working
> tree (not git history, not prior prompts). Line references are from the audited
> revision (post `06423bd`). Findings marked ✔ were directly reproduced/verified in
> code by the lead auditor in addition to the subsystem reviewers.

## 0. Executive summary

The codebase is substantially more hardened than a "pre-hardening" starting point:
bounded queue + semaphore supervision, one-active-per-session, idempotent submission
with durable replay, subscribe-first SSE handoff, a headless permission broker with
atomic single-use decisions, deny-by-default approvals, startup recovery sweep,
terminal-immutability enforced both in the state machine and in SQL, process-group
shell cleanup, workspace containment for tools, and staying within ~190 tests
across 46 suites — all verified present.

The audit nevertheless found **13 High** and **~25 Medium** concrete defects that make
the system unreliable or unsafe under realistic failure conditions. The most
consequential clusters:

1. **Provider streaming assembly** — OpenAI adapter drops tool-call fragments,
   collapses parallel calls, and fabricates tool-call ids (✔ several High fixes
   already landed previously, but conflation/late-id/index-defaults remain). Silent
   repair of truncated tool arguments can fabricate *valid-but-wrong* JSON.
2. **Cancellation holes** — approval waits and permission evaluation are not raced
   against the run cancellation token (✔ verified), so a pending human approval can
   trap a cancellation forever.
3. **Server event plane** — WebSocket replay subscribes to the live hub *after*
   bootstrap replay finishes (✔ verified): events emitted in that window are
   permanently lost. Replay bootstrap also swallows DB errors into an
   authoritative-looking `subscribed` frame.
4. **Tool/plugin safety** — `atomic_write` skips containment when the target does
   not exist, so a symlinked *intermediate directory* writes outside the workspace
   (✔ verified); the MCP client silently drops concurrent responses by id; the
   executor never deduplicates `ToolCallId`s.
5. **Operability** — no execution duration/active gauges, no provider
   request/error counters, no JSON log mode, no property-based tests, no
   dependency-audit CI gate.

## 1. Subsystem audit

| Component | Current behavior (verified) | Failure modes | Existing tests | Missing guarantees | Severity | Recommended change |
|---|---|---|---|---|---|---|
| SSE decoding (`agentos-provider/sse.rs`) | Byte buffer, `\n\n`/`\r\n` terminators, chunk-boundary safe; `finish()` flushes partial block | Unbounded buffer growth (tar-pit provider); `finish()` fabricates an event from a truncated final block | 4 unit tests | Buffer cap; distinct "stream ended mid-block" classification | Medium | Cap buffer; O(n) rescan offset; classify remainder |
| OpenAI adapter (`openai.rs` :373, :394, :399-404, :449-461) | Frame→accumulator normalization; per-index slots; opening-entry args handled | ✔ Content+tool_calls in one delta: early return drops all tool_calls. ✔ Missing `index` defaults 0 → parallel-call collapse. ✔ Later-arriving real `id` ignored; fabricated `call_{index}` id sent back to provider | 6 mapping + 1 gateway test | Conflation, late-id, index-default fixtures; malformed-frame resilience | **High** | Remove early return; adopt late ids over fallback; guard index default |
| Anthropic adapter (`anthropic.rs` :363-366, :378, :390) | Full event set handled; unknown event→Protocol error | Unknown `content_block.type` (thinking/server_tool_use) kills stream; deltas on mismatched block kind silently dropped while still emitted to consumer | 5 unit tests | Forward-compat with new model families | **High** | Ignore unknown block kinds with warning; error on kind-mismatched deltas |
| Tool-input assembly (`tool_input.rs` :26-52) | strict parse → classify by serde error-text substring → first_document or balance repair | Balance repair can fabricate valid-but-wrong JSON from mid-document corruption, dispatched silently; first_document fallback resurfaces raw string; brittle error-text classification | 8 unit tests | Corruption regression; truncation marker | **High** | Classify parse errors structurally; warn/flag repaired inputs; corruption test |
| Retry (`retry.rs`) | Retries stream establishment only, honors retry-after, bounded attempts; never after side effects | `retry_after` > max_delay silently clamped; docstring promises executor re-invoke behavior that does not exist | 3 tests | — | Low | Fix clamp; align docstring |
| Mock (`mock.rs`) | Scripted turns; emits provider events directly | ✔ `split_at(len/2)` panics on multibyte boundary; can't script fragmented/duplicated/invalid deltas | 2 tests | Reliability fixtures impossible | **High** (test infra) | Char-boundary-safe split; raw-event scripting |
| Executor loop (`agentos-runtime/executor.rs`) | Single-task state ownership; max-turns guard; context budget; tool timeout select; cancel raced vs provider stream and tools | ✔ Approval wait (:708) and permission evaluate (:686) not raced against cancel → cancellation trapped. No total deadline vs forever-trickling stream. `StopReason::MaxTokens` ignored — truncated output returned as success. No `ToolCallId` dedup (double side effects). :461 `let _ = state.transition(...)` discards errors; `Paused` is dead but blocks `Paused→Failed` | 15 executor tests | Stream-fail/timeout, approval-cancel, tool-timeout, event-ordering tests | **High** | Race approval/evaluate with cancel; MaxTokens error; id dedup; log transition failures |
| Events (`agentos-core/events.rs`) | 16 typed variants; Serialize-only | No seq/schema-version/dedup on the type itself (server envelope compensates); no `run_id` on turn/tool events | none | Attribution with concurrent runs for embedders | Low | Add `run_id` where missing |
| State machine (`agentos-core/state.rs`) | 9 states; whitelist transitions; terminal-immutability structurally enforced | `Paused→Failed` illegal while `Paused` is unreachable — latent trap | 4 exhaustive tests | — | Medium (latent) | Log at executor write; keep `Paused` but audit `→Failed` |
| Session persistence (`agentos-session/sqlite.rs`) | Global write lock; single-statement append; WAL+busy_timeout 5s | Append is 3 separate autocommit statements (insert atomic); `try_into().unwrap_or(0)` seq overflow swallowed; `record_run` skips lock; no pagination | 3 + 2 runtime tests | SQLITE_BUSY/crash-durability tests | Medium | Wrap append in one tx; real error on overflow |
| Server supervisor (`agentos-server/supervisor.rs`, `registry.rs`) | Bounded mpsc queue + semaphore; one-active-per-session under global mutex; idempotency (DB partial unique + replay vs hash); shutdown drain; startup recovery to `failed(interrupted_by_restart)` | ✔ Queue-full rollback: durable `execution.queued` persisted then row marked failed with **no terminal event** (replay invariant broken). ✔ `run_pump` detached without panic trap: a panic leaves entry non-terminal → session busy forever. `terminal_stamp` ignores rejected transition (latent duplicate terminal) | 17 server_mode tests | Panic containment; queue-full replay shape | **High** | Terminal event on rollback; panic trap; early-return on terminal |
| Event store/persistence (`persist.rs`, `events.rs`) | Envelope `v:1` + seq; delta-elision at saturation; INSERT OR IGNORE append; hourly event retention | Terminal row update + terminal event append not transactional (no outbox); schema has no version table; `synchronous` unset; `audit_log`/`permission_requests` unbounded; replay can't distinguish elided delta from lost event | via server_mode tests | Crash between row+event → permanent gap | Medium | Transactional `finish_execution_and_event`; pragma; retention sweep |
| SSE transport (`sse.rs`) | Subscribe-first handoff (no-gap), bootstrap dedupe, heartbeats, bounded 256-slot buffer, terminal closes | ✔ Lag re-bootstrap swallows DB errors (`unwrap_or_default()`) → silent gap | 3 server_api tests + 3 mode tests | DB-error path; queue-full rows replay | Medium | Surface bootstrap errors |
| WebSocket (`websocket.rs`) | Auth pre-upgrade, origin allowlist for browsers, bounded outbound 256, pings, hello protocol | ✔ Live hub subscription happens **after** replay loop (:296 vs :217-249) → windowed events permanently lost. ✔ Bootstrap DB errors swallowed. No pong tracking/dead-peer cutoff; per-connection scope count uncapped | 3 tests | Replay/live handoff; decide over WS; saturation | **High** | Subscribe before replay; dedupe live vs cursor |
| Permission broker (`broker.rs`) | Stable uuid ids, register-grip-before-broadcast, single-use oneshot, lost-race falls back to durable replay, deny on timeout/cancel, session-scoped ALLOW cache in-memory, audited | Decision persisted after delivery (crash → `pending` row replayed as "expired"); replay of never-decided rows mislabeled | 3 mode tests | — | Low | Persist at delivery; tighten replay label |
| HTTP surface (`routes.rs`, `api.rs`) | Auth middleware, body limit, timeouts (SSE/WS exempt), CORS allowlist, typed error envelope, `Retry-After` on 503 | ✔/Medium `delete_session` not serialized with `submit_lock` (TOCTOU execution on deleted session); timeout answered 400 not 408/504; idempotency body hash is 64-bit `DefaultHasher` | 34 tests | Delete/submit race; nonce hash | Medium | Lock shared; 408; SHA-256 |
| Config (`config.rs`) | Loopback default; remote bind requires key + explicit acknowledgement; validated | No floor on `body_limit_bytes`/`maxQueuedRuns` in overlay clamps | via tests | — | Low | Clamp mins |
| Tools — filesystem (`fs_safety.rs`, `write_file.rs`) | Lexical normalization; canonicalize containment; symlink-escape tests; atomic temp+fsync+rename | ✔ `atomic_write`: containment only checked when target *exists* — symlinked intermediate directory + new file writes **outside** the workspace. `..` reinterprets absolute paths (accepted). Canonicalize TOCTOU (documented residual) | 12 fs + 5 security tests | Symlinked-parent regression test | **High** | Re-check parent containment after `create_dir_all` |
| Tools — sandbox (`sandbox.rs`) | Seatbelt (macOS) profiles writes+network; allows reads by design; bwrap backend present | Seatbelt profile string injection via quoted workspace names; bwrap likely non-functional (no `--ro-bind /`); `Auto` silently degrades to no sandbox on Linux | 4 tests | bwrap e2e; degradation telemetry | Medium | Escape profile literals; fix bwrap flags; surface degradation |
| Tools — shell (`shell.rs`) | Unrestricted `sh -c` by design (documented); env_clear + whitelist; process-group kill on cancel+timeout; 64 KiB stream caps; stdin /dev/null | `setsid` escape possible; grandchild cleanup untested | 7 tests | Descendant-kill test | Low | Test group-kill of grandchildren |
| Tools — truncation (`trunc.rs`, `git.rs`, `tool.rs` (mcp)) | `truncate_bytes` on read_file + shell streams; grep caps per-line/count | `git.rs` reimplements silent cap without truncation metadata; ✔ MCP output unbounded (context flood); `truncate_text` dead code | 3 trunc tests + others | MCP cap; git metadata | Medium | Cap MCP output; git uses trunc + metadata |
| Tool dispatch / schema validation | jsonschema validation before execute (executor.rs:787) + typed serde re-parse per tool; permission pass before execution | ✔ No duplicate `ToolCallId` dedup; MCP schemas server-supplied verbatim | 2 registry tests | Id dedup test | **High** | Per-run `HashSet<ToolCallId>` |
| MCP client (`agentos-mcp/client.rs`, `tool.rs`) | stdio JSON-RPC, 30 s deadline (both directions), env doctored, qualified name registration, permission-gated as `ExternalProcess` | ✔ Concurrent requests share one stdout mutex; responses with foreign `id` silently dropped → stranding futures to timeout (response stealing). Unbounded line length + output. `start_kill` only in one CLI path; no kill on Drop/timeout. Cancellation ignored by adapter | 6 tests | Concurrency multiplex; lifecycle | **High** | Pending-map multiplexer; kill_on_drop/timeout kill; cap sizes |
| Skills (`agentos-skills/lib.rs` :156) | Workspace-precedence discovery; loader is ReadOnly | `?` inside root loop aborts all roots if workspace `.agents/skills` is missing → global skills unloadable | 2 tests | Missing-root fixture | Medium | `continue` on unreadable root |
| Multi-agent (`agentos-multi/runtime.rs`, `mailbox.rs`) | Bounded 64-slot mailboxes; cancellation chain parent→child; per-child isolation; worktree cleanup on failure | Detached children have no reaper/TTL → map grows unboundedly; `DefaultAgentFactory` lacks inbox/outbox tools → mail silently non-functional; outbox drained only at completion | 10 tests | Sibling-failure, orphan-reap tests | Medium | TTL reaper for uncollected children; default factory tools |
| Facade/SDK (`agentos` crate) | Model mandatory; DenyAll default approvals; additive `RunOptions`; `EventStream` owns handle+token (drop = cancel) | Struct-literal construction breaks on first new field (no `#[non_exhaustive]`/ctor) | 26 tests | — | Low | `#[non_exhaustive]` + ctor before next field |
| Observability (`metrics.rs`, tracing) | Lock-free AtomicU64 registry; Prometheus text at `/metrics`; runs/tools/http/executions/permission counters | ✔ No execution duration, active/queued gauges, provider request/error counters, tool duration, subscriber gauges, permission duration. No JSON log mode; no redaction layer | none for render | Operability gaps | Medium | Add counters/gauges; JSON logging option |
| CI | fmt, clippy -D warnings, test, release build; bench compile | No MSRV check, no cargo-audit/deny, ubuntu-only, no coverage, schema-drift gate | — | Supply-chain + drift | Medium | Add jobs |
| Property/fuzz testing | None anywhere | Parser-heavy code unprotected | — | proptest for SSE/assembly/state machine | Medium | Add proptest suites |

## 2. Failure-mode inventory (top, by severity)

**High**

1. WS replay/live handoff gap — events lost between bootstrap and `entry.subscribe()` ✔ (`websocket.rs:217-249,296`)
2. OpenAI delta conflation drops tool_calls ✔ (`openai.rs:373-385`)
3. OpenAI missing-`index` slot collapse ✔ (`openai.rs:394`)
4. OpenAI late tool-call id ignored → protocol mismatch with provider ✔ (`openai.rs:449-461`)
5. Approval wait not raced against cancellation ✔ (`executor.rs:708`)
6. `atomic_write` symlinked-parent escape for new files ✔ (`fs_safety.rs:97-126`)
7. MCP concurrent response stealing ✔ (`client.rs:123-174`)
8. No executor `ToolCallId` dedup (double side effects) ✔ (`executor.rs:649-762`)
9. Balance repair can fabricate valid-but-wrong JSON inputs ✔ (`tool_input.rs:87-126`)
10. Anthropic unknown block type kills stream ✔ (`anthropic.rs:363-366`)
11. Queue-full rollback leaves durable record without terminal event ✔ (`supervisor.rs:181-216`)
12. Pump panic → session permanently busy ✔ (`supervisor.rs:470` + registry eviction semantics)
13. Mock panics on multibyte text; cannot script failure deltas ✔ (`mock.rs:132`) — blocks all fixture work

**Medium:** SSE/WS `unwrap_or_default()` on replay bootstrap; non-transactional terminal row+event; `delete_session`/submit race; `StopReason::MaxTokens` ignored; silent git truncation; MCP unbounded output; seatbelt profile injection; skills missing-root abort; detached-child leak; no durable-state pagination; missing metrics; config clamps; timeout→400; session append 3-statement; idempotency hash; retention unbounded audit rows; no property tests.

## 3. Existing test coverage (baseline)

46 suites ≈ 190 tests. Strong: state machine exhaustiveness, server lifecycle
(contract, idempotency, cancellation, SSE ordering/cursor, restart, permissions),
fs containment, shell bounds, runtime loop, multi-agent mailbox/cancellation.
Weak/absent: streaming fixture corpus (unicode/late-ids/duplication/truncation at
adapter level), provider-stream failure/timeout at executor level, approval-cancel
race, tool-timeout branch, WS decide/saturation/cursor, panic containment, metrics
render, property-based anything, fault-injection suite.

## 4. Performance baseline

Not yet measured in this release cycle (release profile, lto=thin). Target
measurements for Phase 6: server idle RSS, active-run RSS delta, SSE subscriber
overhead, event throughput, queue behavior, tool output memory, shutdown duration.
Recorded in `docs/reliability/runbook.md` as they are taken. No optimization work
is planned without a measured bottleneck.

## 5. Prioritized implementation plan (v0.5)

1. **P1 Protocol & execution correctness** — provider adapter fixes (openai/anthropic/tool_input/mock) + fixture corpus; executor cancel-race + id-dedup + MaxTokens; broken test fix.
2. **P2 Cancellation & tool safety** — fs parent containment; MCP multiplexer + caps + lifecycle; seatbelt escaping; skills fix; duplicate dispatch protection.
3. **P3 Scheduling & durability** — supervisor queue-full terminal event, panic trap, terminal_stamp guard; transactional terminal write; delete-session lock; replay bootstrap error surfacing (SSE+WS); WS subscribe-first.
4. **P4 Streaming & recovery** — covered by P1+P3 transports; add reconnection/saturation/failure-path tests, retention keys.
5. **P5 Security & observability** — metrics additions, JSON logging, config clamps, timeout status, idempotency hash, docs threat model.
6. **P6 Reliability validation** — fault-injection suite (deterministic), proptest suites, perf baseline, runbook, final report.

Backward compatibility: all changes additive or bug-fix in nature; behavior changes
(repair silent → repaired-with-warning) will be reviewed here explicitly.
