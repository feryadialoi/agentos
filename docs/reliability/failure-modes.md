# Failure-Mode Map — AgentOS v0.5

Consolidated behavior map for the tested failure scenarios of the v0.5 reliability
release. Sources: `docs/reliability/audit.md` (Phase 0), the implemented fixes
tracked in `plans/v0.5-reliability-progress.md`, and the test suites around
`agentos-server`, `agentos-runtime`, `agentos-provider`, `agentos-tools`.
Every claim names the proving test. **Inspection-only** marks a guarantee that
reads correct in code but has no dedicated failing-injection test in this
release.

Phase coverage note: ✅ = landed and tested; ☐ = still an open tracker item
(mark honest — not guaranteed this release).

## 1. Provider stream failures

| Scenario | System behavior | Proof (test) | Residual risk |
|---|---|---|---|
| Provider stream drop mid-turn | Stream error maps to a typed failure; the run fails with a classified error, terminal event stamped | `provider_error_stream_item_maps_to_typed_error` (executor.rs tests) | No executor-level auto-resume of the turn; caller retries |
| Stream ends without terminal frame | Classified `internal` failure, run still terminates with exactly one terminal event | `stream_ending_without_terminal_event_is_internal_and_fails_run` | — |
| Establishment failure (conn refused, 429, overload) | Established-only retry (bounded, backoff+jitter, `Retry-After` honored); non-retryable passes through | `provider_establishment_failure_maps_to_typed_error`; `retrying_provider_retries_rate_limits_then_succeeds`; `retrying_provider_gives_up_after_max_attempts`; `retrying_provider_does_not_retry_invalid_requests` | `retry_after` clamped to `max_delay` (60 s) |
| OpenAI delta conflation (content + tool_calls in one delta) | Tool calls no longer dropped; conflation handled | `content_and_tool_calls_in_one_delta_both_survive` (`tests/openai_mapping.rs`) | proptest `tool_argument_assembly_is_split_point_invariant` covers fragment assembly |
| OpenAI missing/late `index`/`id` | Missing index no longer collapses parallel calls; late ids adopted over fabricated fallback | `unindexed_single_opening_entries_get_their_own_slots`, `late_provider_id_replaces_fallback_call_id` (`tests/openai_mapping.rs`); `unindexed_argument_fragment_keeps_default_slot_zero` | — |
| Anthropic unknown block type | Ignored with warning; stream continues | `thinking_block_start_ignores_and_stream_continues`, `delta_on_mismatched_or_unknown_block_drops_consumer_event` | New kinds still error until classified |
| Truncated tool arguments | Structural classification (EOF vs syntax); truncation repaired **with a warning** and `Recovery` report; mid-document corruption fails rather than fabricating valid-but-wrong JSON | `mid_document_corruption_fails_instead_of_fabricating`, `truncated_input_reports_repaired_recovery`, `irreparable_garbage_still_fails_with_context` | Repair executes repaired JSON (warn-not-block posture) |
| Silent provider (no frames) | Idle-deadline fires | `idle_deadline_fires_on_silent_stream` | Idle window is a wrapper default, not a config key |
| Truncated SSE frame / chunk boundaries | Byte-buffer decoder flushes on `finish()`, chunk-boundary safe | sse.rs unit tests (4) | audit flags "fabricates event from truncated final block" as Medium — buffer cap still open (☐) |
| Mock split on multibyte | Char-boundary-safe split | `midpoint_is_always_a_char_boundary` | — |
| Provider panic inside the run pump | Panic witness converges the execution to terminal `failed`, session freed, panic recorded | `pump_panic_witness_converges_to_terminal_failed`, `provider_panic_still_terminates_the_execution` | Grandchild thread panics behind process exit path untested |

## 2. Tool hang / crash / timeout

| Scenario | Behavior | Proof | Residual risk |
|---|---|---|---|
| Tool hangs beyond timeout | Executor races tool on its timeout; timeout produces an error tool result and the run completes | `tool_timeout_produces_error_result_and_completes_run` | Per-tool timeout value is executor-internal, not operator-configurable |
| Tool crashes (returns Err) | Error tool result fed back to the model; not a run failure unless model exhausts turns | `unknown_tool_becomes_error_result`, registry validation tests | — |
| Shell child ignores cancellation | Process-group kill on cancel and timeout; orphan reaping | `shell_respects_cancellation`, `shell_kills_on_timeout` (shell_tool.rs) | `setsid` escape possible; grandchild-kill only inspection-only |
| Shell floods output | 64 KiB stream caps + truncation metadata | `shell_output_truncated`, trunc.rs tests | — |
| MCP server delivers response for wrong/foreign id | Id-multiplexed pending map; no response stealing | MCP client concurrency tests (tracker Phase 2) | — |
| MCP child refuses to die | Kill on Drop/timeout; bounded 4 MiB lines / 128 KiB output | tracker Phase 2 tests | — |
| Duplicate `ToolCallId` in one run | Rejected without double execution | `duplicate_tool_call_id_is_rejected_without_double_execution` | — |
| `StopReason::MaxTokens` with plain final text | Typed `execution.max_output_tokens` failure | `max_tokens_final_text_fails_the_run` | — |
| `StopReason::MaxTokens` with tool calls | Continues executing the tool calls | `max_tokens_with_tool_calls_continues_executing` | — |

## 3. Persistence / durability

| Scenario | Behavior | Proof | Residual risk |
|---|---|---|---|
| Event log unreadable mid-replay (e.g. DROP TABLE) | SSE: `error` frame `event_store_error`, stream ends WITHOUT `closed`; WS: error frame closes the scope. Never masquerades as empty history | `sse_replay_db_error_surfaces_error_event`, `websocket_replay_db_error_surfaces_error_frame` | Client must reconnect; no auto retry-loop server-side |
| Crash between terminal row and terminal event | Single transaction `finish_and_emit` writes both | `finish_and_emit_stamps_row_and_terminal_event_together` | Older pre-fix rows may still replay without terminal event |
| Duplicate terminal stamp | `terminal_stamp` early-returns on terminal | `terminal_stamp_does_not_emit_duplicate_terminal_events` | — |
| Queue-full after durable queued row | Row rolled back to terminal `failed(queue_full)`; replay stays consistent | `queue_full_rollback_stamps_terminal_failed_log` | — |
| Delete-session racing a submit | submit_serialization guard; delete rejects while active (`409 session_busy`) | `delete_session_rejects_active_and_succeeds_after_terminal` | — |
| Seq-overflow / schema versioning | — | — | Inspection only / not covered (audit Medium) |
| `audit_log` / `permission_requests` / execution rows unbounded | Not pruned yet | ☐ tracker Phase 4 | Disk growth; monitor file size |
| `event_persist_dropped_total` (delta elision) | Elided `message.delta` under saturation are counted; replay cannot distinguish elision from loss | metrics counter; audit documents the class | Event-log gap for elided deltas is by-design |

## 4. Queue / scheduling

| Scenario | Behavior | Proof | Residual risk |
|---|---|---|---|
| Queue saturation | `503 execution_queue_full` + `Retry-After: 1`, nothing queued | `queue_saturation_answers_503_with_retry_after` | — |
| Second execution for the same session | `409 session_busy` | `one_active_execution_per_session_is_enforced` | — |
| Concurrency slot starvation | Global semaphore `maxConcurrentRuns`; queued gauges visible | metrics render tests; `metrics_expose_prometheus_counters_after_a_run` | Priority inversion possible (FIFO only) |

## 5. Permission plane

| Scenario | Behavior | Proof | Residual risk |
|---|---|---|---|
| Approval never answered | Waits for an answer and gives its run slot back meanwhile; a new message from the author skips it; auto-**deny** only when `permissions.timeoutSeconds` is set | `permission_timeout_denies_and_releases_the_run`, `headless_permission_allows_after_decision`, `approval_denied_produces_error_tool_result` | None |
| Decision after expiry / cancel / already-resolved | `409 permission_expired` | `permission_decision_is_atomic_and_expired_requests_fail` | Crash between event emission and row determination labels never-decided rows "expired" on replay (known mislabel, audit) |
| Duplicate/conflicting decision | Atomic replay: same decision → same outcome; different → `409 decision_conflict` | `permission_decision_is_atomic_and_expired_requests_fail` | — |
| Decision against unknown permission | `404 permission_not_found` | broker.rs/api.rs contract | — |
| Cancellation while an approval is pending | Cancel races the approval wait; denial recorded, run finishes | `cancel_during_approval_wait_resolves_denial_and_finishes_run` | — |

## 6. Cancellation in each phase

| Phase | Behavior | Proof | Residual risk |
|---|---|---|---|
| queued | Drained by dispatcher under shutdown → `cancelled(shutdown)`; explicit cancel before start | `shutdown_refuses_new_work` | — |
| running (provider streaming) | Cancel token raced against the provider stream | `cancellation_during_tool_execution`, `cancel_terminates_a_running_run` | — |
| running (tool in flight) | Tool cancelled, terminal stamped; completion racing cancellation records exactly one terminal | `completion_racing_cancellation_records_one_terminal_outcome` | — |
| waiting_permission | Cancel resolves the pending approval → denial → run finishes | `cancel_during_approval_wait_resolves_denial_and_finishes_run` | — |
| cancelling overlay | Terminal states immutable once stamped | `terminal_stamp_does_not_emit_duplicate_terminal_events`; state machine exhaustiveness tests in state.rs | — |

## 7. Restart with in-flight work

| Scenario | Behavior | Proof | Residual risk |
|---|---|---|---|
| Server killed mid-run | Startup recovery flips the row to `failed` / `interrupted_by_restart` (API code `service.interrupted_by_restart`, retryable hint true); **no resume, no repeat** | `events_survive_restart_and_recover_in_flight`, persist.rs `recover_interrupted` | An already-executed-but-unrecorded side effect (external API call, file write) is not undoable — at-least-once honesty, see retry-matrix.md |
| Server killed during a Discord turn, `resume_after_restart` on | The turn goes on and the person gets one answer, as a reply | `durable_resume/discord.rs`: `killed_at_every_save_point_a_turn_is_answered_once` | An answer cut off while it was posted can show twice after an outage longer than Discord checks nonces |
| Server killed mid-run, `resume_after_restart` on, API run | The run goes on from its last saved step; a cut-off call runs again only when its tool is repeatable, else the model is told and the same call needs a person | `durable_resume.rs`: `a_killed_run_goes_on_from_its_last_saved_step`, `killed_at_every_save_point_no_write_happens_twice` | A repeat in other words (`git push`, then `git push origin main`) gets only the normal permission check |
| The run itself crashes the server | Ends as `interrupted_by_restart` after the third crash in a row without a new saved step | `the_third_crash_in_a_row_ends_the_run` | none |
| Sessions/messages survive | Same SQLite file; completed history + events replayable | `events_survive_restart_and_recover_in_flight` | Retention prunes old event rows |
| Survivor SSE/WS connections reconnect | Reconnect with `Last-Event-ID` replays + tails | `sse_replays_with_last_event_id_cursor`; subscriber-disconnect test (`subscriber_disconnect_does_not_stop_the_run`) | — |
| Event ordering / terminal uniqueness | Envelope `v:1` + seq; exactly one terminal | `sse_orders_events_and_terminal_is_unique`; state.rs tests | Formal proptest suite still open (☐ Phase 6) |

## 8. Slow / dead subscribers

| Scenario | Behavior | Proof | Residual risk |
|---|---|---|---|
| Slow SSE/WS subscriber never blocks the run | Saturated broadcast hub; lagged receiver re-bootstraps from durable log | `subscriber_disconnect_does_not_stop_the_run` | — |
| WS peer stops answering pongs | Reader closes at 2× ping interval | `websocket_closes_dead_peers_while_keeping_active_ones` | — |
| WS outbound queue saturated | Connection closed with `outbound_saturated`; client reconnects + replays | behavior verified in `websocket.rs` code; **no dedicated test this release** | silent-loss risk bounded by reconnect+replay |
| Unbounded subscriptions per connection | 64-scope cap; further subscribes refused with an error frame | `websocket_subscription_cap_is_bounded_per_connection` | — |
| Client disconnect mid-run | Run continues; events persist for replay | `subscriber_disconnect_does_not_stop_the_run` | — |

## 9. Inspection-only items (read checked, test absent this release)

- Pump JVM-style cleanup of every edge: the witness trap is tested for a
  panicking provider, not for panics in all pump phases (inspection-only).
- WS replay/live exact-coverage beyond the streaming case (the lab test
  `websocket_subscribe_while_streaming_covers_durable_log_without_gaps` covers
  the main window; other windows are inspection-only).
- Event monotonicity / terminal-uniqueness **property tests** — open Phase 6.
- Retention sweep for execution + audit rows — open Phase 4.
- Performance baseline — open Phase 6 (target numbers to be recorded in the
  [runbook](runbook.md)).
