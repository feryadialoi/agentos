# ADR 0035: Provider-Neutral Message Gateway with a Discord Adapter

Date: 2026-10-27
Status: Accepted (phases 1–3 plus durable chat control implemented; §7 partial)

Related: ADR 0002 (async-trait), 0003 (permission model), 0004 (event
delivery), 0011 (untrusted extensions), 0012 (multi-agent runtime),
0031/0033/0034 (team workflow + durable store + supervisor).

## Context

Operators monitor and steer autonomous team workflows through chat.
Discord is the first provider. The gateway must never become a second
brain: AgentOS stays the source of truth for identity, authorization,
workflows, approvals and audit; the gateway owns only the messaging
boundary (transport, address translation, delivery, conversation UX).

Two facts anchored the design:

- The server's identity subsystem (v0.12) already renders "Orbi" —
  `Arc<dyn IdentityService>` with profile, version hash, avatar, and a
  `DiscordChannel` block (embeds/buttons/threads/detail). The gateway
  consumes it; it never re-implements SOUL.md.
- The server deliberately runs a single shared-token principal over
  HTTP. Discord users therefore need an explicit binding table; guild
  or channel membership never confers authorization.

## Decision

### Crates

- `agentos-gateway` — provider-neutral core, zero Discord code:
  - domain: `ExternalPrincipal`, `ConversationAddress` (provider,
    installation, `scope_id` = guild, channel, thread), typed
    `GatewayCommand`, `InboundCommand` (idempotency + correlation),
    `OutboundMessage` (kind, severity, title/body/fields/actions/link).
  - ports: `MessageAdapter` (ack/send/update), `IdentitySource`
    (snapshot of the active identity incl. degraded flag),
    `AuthorizationService` (binding + command authorization),
    `WorkflowActions` (the only path to AgentOS workflow data),
    `GatewayAudit` (metadata sink).
  - pipeline: dedup window → principal resolution → command-specific
    authorization → execution through `WorkflowActions` →
    channel-agnostic rendering (`render`) → audit record. Identity
    degradation changes presentation only.
  - `ConfirmationRegistry`: expiring, single-use, owner-bound tokens
    (192-bit opaque random; payload never inside the token).

- `agentos-gateway-discord` — everything Discord:
  - `signature.rs`: Ed25519 interaction verification (ed25519-dalek),
    timestamp freshness (±5 min), replay guard. Byte-identical
    redelivery (Discord's own transport retry) passes; command
    idempotency belongs to the core's dedup window.
  - `interaction.rs`: minimal parse of interactions (ping, application
    command, component click); user/member resolution stays lenient
    because authorization judges, not parsing.
  - `gateway_ws.rs`: outbound gateway WebSocket transport (HELLO →
    IDENTIFY/RESUME, heartbeats with resume sequence, reconnect,
    invalid-session recovery). Dispatch surfaces only `MESSAGE_CREATE`
    and `INTERACTION_CREATE`. This removes the public-URL requirement
    of the interactions webhook transport.
  - `render.rs`: embeds/plain rendering *from the identity snapshot*
    (username, status, accent color, avatar URL, embed/button use) —
    operation content (ids, reasons, commands) is transcribed exactly.
  - `rest.rs`, `adapter.rs`: REST delivery + `MessageAdapter` impl.

- Server (`agentos-server/gateway.rs` + config): `[server.gateway]`
  JSONC section (discord adapter: public key, bot token, guild/channel
  allowlists, explicit `user_bindings` rows, studio base URL, notify
  channel, chat channels, transport choice). `POST
  /api/v1/gateway/discord/interactions` is the one public route
  (signature-verified; never bearer). Gateway runs over the durable
  workflow store, audit rows go to the server audit log (category
  `gateway`), and an attention pump subscribes to `WorkflowEventBus`
  for approval-requested / failed / completed / gate-failure events.

### Authorization model

`BindingTable` (v0.13 phase 1): explicit operator-provisioned
`installation,user → principal` rows plus guild/channel allowlists.
Discord-side roles are NOT consulted; a platform admin is never an
AgentOS admin. Interactive buttons re-run binding + authorization at
click time, consume an expiring single-use token, and record the
decision through `WorkflowApi::decide` (durable, audited) — the
gateway invents no approval policy.

### Phases

1. **Secure read-only adapter** — identity binding, allowlists, Orbi
   rendering, status/inspection/approval listing, notifications.
2. **Interactive approvals** — expiring single-use tokens, decision
   execution against the workflow store, in-place message update.
3. **Command group + chat** — `/agentos` family with autocomplete;
   server-channel chat requires an explicit mention, and a thread becomes
   mention-free after Orbi joins it. DMs need no mention.
4. **Durable chat control** — ingress is claimed before Discord side effects;
   each conversation has a persisted turn generation and FIFO inbox; duplicate
   provider events and semantic answer deliveries are idempotent; `/stop`
   interrupts the runtime and clears queued follow-ups; queue/interrupt/steer
   policies share a provider-neutral `ConversationRuntime` boundary. Progress
   is projected from typed execution events and permission cards carry the
   exact tool, requested action, and access class.
5. **Gateway platform** (partial) — durable outbound queue with
   dead-letter management, delivery dashboard, Studio settings page,
   message templates/localization, additional adapters (only once the
   Discord adapter uses no provider-specific core types).

## Testing evidence

`crates/agentos-server/tests/gateway_http.rs` drives a real server on
an ephemeral loopback port with generated Ed25519 keys: PING
handshake, missing/bad signature rejection, disabled-gateway 404,
unbound-user rejection, bound-user status through the full pipeline
(neutral identity), duplicate dedup, component-click refusal matrix,
approval happy path (seeded durable approval → button click →
decision recorded exactly once → second click refused), and the Orbi
package E2E (identity-driven rendering). Unit tests cover signature
tamper/expiry, replay handling, confirmation expiry/single-use,
binding/allowlist decisions, dedup capacity, and exact transcription
of ids/reasons in rendering.

Not yet verified: a live Discord guild installation (needs a real
application + bot token), Studio settings UI, delivery dashboard and
operator-driven dead-letter replay, notification quiet hours.
