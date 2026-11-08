# Message Gateway Plan (Discord, provider-neutral core)

Status ledger for the Message Gateway handoff (spec: gateway handoff doc).
This handoff ledger began from the **audited** repository state on 2026-10-26.
The conversation routing entries below reflect the later Discord rule update.

## What exists today (verified)

- **Transport `ws`**: Discord gateway socket outbound (`gateway_ws.rs`):
  HELLO/IDENTIFY/RESUME, heartbeat, reconnect; `INTERACTION_CREATE` and
  `MESSAGE_CREATE` handled; slash commands registered globally + per guild
  (`status`, `tasks`, `help`).
- **Transport `interactions`**: `POST /api/v1/gateway/discord/interactions`
  with Ed25519 signature verification, replay detection, ping handling.
  Component clicks answer a type-4 placeholder.
- **Identity**: `ServerIdentitySource` (`agentos-server/src/gateway.rs:166`)
  consumes `agentos-identity` (`active_identity`, `avatar`, `load_status`,
  `channels.discord` presentation) → `IdentitySnapshot` for rendering.
  No SOUL.md reading in the gateway. ✅ spec §2
- **Pipeline** (`agentos-gateway`): dedup → authorize (`BindingTable`,
  guild/channel allowlists, user→principal bindings) → actions → render →
  delivery, with gateway audit rows (category `"gateway"`).
- **Commands**: read-only `Status`, `ListWorkflows`, `GetWorkflow`,
  `ListApprovals` (typed `GatewayCommand` enum).
- **Conversation**: explicit mention in server channels and unjoined threads;
  mention-free follow-ups in joined threads and DMs; durable per-surface
  sessions; typing heartbeat.
- **Notifications**: `run_notifier` pumps attention-class workflow events
  (approval requested, terminal failure/success, gate fail) to `notify_channel`.
- **Confirmation** (`agentos-gateway/src/confirmation.rs`): mint/consume
  expiring single-use tokens, in-memory only, not yet wired to interactions.
- **Server platform**: supervisor with idempotent submit + 409 busy/503
  queue-full replay; PermissionBroker (scoped approvals, durable); workflow
  store (SQLite durable; approve/cancel endpoints; SSE event streams with
  durable replay); session store (SQLite durable).

## Gap map (spec → today)

| Spec area | Status | Gap |
|---|---|---|
| §1 architecture | partial | adapter/gateway split exists; components/mockups missing |
| §2 Orbi identity | done | — |
| §3 conversation routing | implemented | Channels require explicit mention; joined threads and DMs allow mention-free follow-ups; reply-only channel messages are ignored |
| §4 sessions | implemented for chat | Per-user channel/thread keys and durable re-bind on restart |
| §5 native commands + autocomplete | ✅ partial | single `/agentos` group registered via canonical diff-sync (skip-when-unchanged, bounded retries); subcommand-aware parsing + JSON autocomplete on workflow ids; progress still open for phase-2 additions |
| §6 free-text intents | missing | no typed proposal pipeline; only portal chat + read commands |
| §7 dynamic messages | partial | buttons render on approval notices (Approve/Reject, expiring single-use tokens, update-in-place resolution); menus/modals open |
| §8 workflow conversations | missing | plan generation/confirmation flow absent |
| §9 active turn | partial | queue-after-turn works; steering needs supervisor mid-run injection API |
| §10 streaming progress | ⚠️ partial | typing bubble + 👀/⚙️/✅ reaction choreography (an editable card was tried and rejected: Discord's "(edited)" marker noise); no stream of true partial progress yet |
| §11 approvals | ✅ implemented | approval cards with Approve/Reject buttons: click-time binding check, expiring single-use tokens, update-in-place + durable audit-trail decisions; Reject opens a reason modal (optional, 500 chars) whose submit re-checks the binding, spends its own single-use token, and stores the reason on the decision (`ApprovalDecision.reason`, also accepted by the HTTP decide route and Studio); cards state the 5-minute expiry |
| §12 retry/cancel | partial | `task_retry` cards show the rework budget stored at escalation (rounds and rework tasks used of allowed) and what Approve/Reject do; `/workflow-cancel <id>` answers with an ephemeral preview (goal, phase, running/queued/blocked counts, pending approvals) and Confirm/Keep single-use buttons, audited under `gateway`; a cancel ends a workflow parked on an approval at once (the wait races the cancellation token; the request closes durably as cancelled and a late Approve/Reject is refused with 409 `approval_cancelled`); a manual retry endpoint is still absent |
| §13 attachments | ✅ phase-1 | images board agent turns as real content blocks: Discord-CDN-only fetch (SSRF host allowlist at both gateway + adapter), 10 MB cap, magic-byte sniffing (stated types untrusted); non-image media ride as honest metadata notes; voice/PDF transcode open |
| §14 reactions | missing | |
| §15 notifications | partial | attention pump to one notify channel; quiet hours + digest done (ADR 0038 "Quiet hours": fixed-offset window, completions and gate failures held durably as `held` outbox rows, approvals and failures immediate, one digest per channel at window end, survives restart); no subscriptions |
| §16 channel config | missing | only global allowlists |
| §17 multi-user | partial | Binding table and per-user chat sessions exist; broader collaboration rules remain open |
| §18 response recovery | missing | |
| §19 delivery quality | ✅ partial | char-safe chunker with boundary discipline (paragraph > line > sentence > space, no mid-rune cuts, no cutting inside an open code fence) |
| §20 security | partial | signature/replay/allowlists/token TTL done; no per-user rate limit |
| §21 reliability | partial | dedup + durable replay done; durable outbound queue (ADR 0038): attention, permission and MCP sign-in notices go through `gateway_outbox` with exponential backoff (2 s doubling, 5 min cap, 6 attempts), Discord `retry_after` honored on 429, 4xx straight to dead, `sending` rows recovered on restart, dead letters listed/retried/deleted via `/api/v1/gateway/deliveries` and Studio `/gateway/deliveries`; chat answer chunks stay direct but a chunk that exhausts its retries is recorded dead; delivery is at least once; gateway socket cursor persistence still missing |
| §22 Agent Studio | ✅ read-only | `/gateway` overview: effective settings with bot token and public key shown only as configured, live health (socket connected, heartbeat ack age, READY/RESUME times, reconnects, slash-command sync per guild, outbox counts, notifier), allowlists and user bindings, notify-channel subscriptions with quiet-hours routing, test message through the outbox (audited), gateway audit trail with paging; `/gateway/deliveries` dashboard as a sub-tab. Editing stays in `agentos.jsonc` by decision |
| message templates, localization | ✅ English only | message catalog (ADR 0039): every user-visible gateway string has a stable id and a `{placeholder}` template in `agentos-gateway/src/i18n.rs`; operators override single messages with `server.gateway.discord.templates` (ids, placeholders and Discord limits checked at start); `locale` accepts only `"en"` until a second table exists |
| second messaging adapter | skipped | skipped by owner decision (2026-11-08); Discord stays the only adapter |
| §24 tests | partial | `gateway_http.rs`, `gateway_ws.rs` cover parsing/routing basics |

## Phase 1 backlog (current work)

1. **Routing rules** (implemented): DM without mention; server channels and
   unjoined threads require explicit mention; joined threads allow mention-free
   follow-ups. Reply-only channel messages do not count as mentions.
2. **Session scopes** (implemented): DM per user; shared channel per
   user+channel; thread per user+thread.
3. **Session durability** (implemented): re-bind cached surface session to
   the latest matching durable session on restart; then create.
4. Tests for 1–3 in `gateway_ws.rs`/new routing tests.
5. `/agentos` command group (§5 start): central typed registry
   (`agentos-gateway/src/commands_spec.rs`), subcommand-group flattening
   + autocomplete interaction parsing in the adapter, callback type-8
   choices sourced from the workflow store, guild registration diff-sync
   with bounded retries.

## Later phases (in spec order)

- Phase 2: `/agentos` command group + central registry with diff-sync and
  autocomplete (§5), typed intent proposals (§6), buttons/menus/modals +
  confirmation wiring (§7/§8), editable progress cards (§10).
- Phase 3: approvals UI with single-use tokens; active-turn queue/steer
  (needs supervisor mid-run injection API first — flagged as platform work);
  subscription model (§15), channel policies (§16).
- Phase 4: attachments/media, reactions, digests, DLQ, Studio settings UI.

## Confirmed platform facts (from audit)

- No retry workflow HTTP endpoint; engine-internal retries only.
- No artifact store API beyond workflow message-log commit payloads.
- No durable scheduler; no steering/mid-turn injection in supervisor.
- No HTTP audit endpoint (audit is a durably-written table).
- `ProviderMeta`/models HTTP surfaces list the configured agent model, not
  dynamic per-provider discovery.
