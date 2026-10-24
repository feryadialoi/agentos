# Threat Model (v0.5 — Local vs Remote deployments)

Supersedes the Phase-1 version of this file. The Phase-1 model scoped a single
workspace process; v0.5 adds `agentos serve` (ADR 0017) with an HTTP surface,
so the trust boundary now depends on **where the server binds**. Doc
complements: [docs/reliability/runbook.md](../reliability/runbook.md),
[docs/reliability/retry-matrix.md](../reliability/retry-matrix.md).

## Scope

AgentOS executes LLM-directed tools against a local workspace and, in server
mode, exposes that runtime over HTTP. Assets: workspace files, process
environment, host system, provider credentials, the durable SQLite store
(sessions, events, audit records). Adversaries: a malicious/misaligned model,
hostile repository content (prompt injection), hostile skills/MCP servers,
local users, and — only in remote deployments — network-adjacent clients.

## Two deployment classes

| | LOCAL (loopback bind) | REMOTE (non-loopback bind) |
|---|---|---|
| Bind default | `127.0.0.1:4096` | opt-in only |
| Auth | `api_key` optional; unset ⇒ principal `local` (unauthenticated dev) | `api_key` **required** (bearer) |
| Config gate | none needed | two independent gates: key present AND `securityAcknowledgeRemoteBind: true` / `--acknowledge-remote-bind`; both are **startup-fatal** errors otherwise (`config.rs::validate`) |
| CORS | empty ⇒ same-origin only | explicit allow-list recommended |
| Trust reach | anyone on the host who can open a connection | anyone who can reach the socket AND holds the token |

**Honest framing: the loopback bind is not an authorization boundary.** It
restricts who can *connect* to same-host processes; any local process (and any
user able to run one in your login session, or via local privilege paths) is a
client. Treat "LOCAL" as "user-takes-responsibility mode" — do not advertise
containment as isolation.

## Auth posture — single shared token, single principal

- `routes.rs::auth_middleware`: everything except `/health/live`,
  `/health/ready`, `/v1/health` and CORS preflights requires a valid bearer
  token when a key is configured. Comparison is a direct string equality
  (no timing-hardened comparison; residual: token-value side channels are out
  of scope for the shared-token model).
- **Single shared-token model**: all token holders are one principal
  (`Principal("bearer")`). There is no per-user identity, no ownership, no
  scoping — remote multi-user deployments need a real ownership model that
  v0.5 explicitly does not have.
- **Broker/ownerless-session-cache implication (be explicit)**: the permission
  broker is unowned. `POST /api/v1/executions/{id}/permissions/{pid}/decision`
  is not tied to who created the run or which client observed the request.
  **Any token holder can ALLOW (or deny) any tool execution in any session.**
  The in-memory `allow_session` cache is likewise global per session-tool-args,
  not per principal. In an environment with multiple humans sharing one token,
  one person's `allow_session` grants standing approval to everyone's runs.
  Same for cancellation and session deletion: no ownership check exists.
- Metrics are protected by default; `metrics_public: true` exposes counters to
  the world — an explicit operator choice. Metrics are label-free: ids never
  appear (brief §16).

## Trust boundaries (unchanged from Phase 1, plus transports)

```text
┌ trusted ────────────────────────────────────────────────┐
│  AgentOS runtime, tools, policy engine, server process  │
│                    ▲ model output claims                │
│  model provider (semi-trusted transport)                │
│  HTTP/WS/SSE clients  ←─ bearer token boundary (remote) │
│  ─────────────────────────────────────────────────────  │
│  workspace content (untrusted data & instructions)      │
│  skills, MCP server descriptors/results (untrusted)     │
└─────────────────────────────────────────────────────────┘
```

## Mitigations (implemented, v0.5)

| Threat | Mitigation |
|---|---|
| Remote bind without auth/acknowledgment | startup-fatal validation (`SettingsError::RemoteWithoutAuth` / `RemoteWithoutAcknowledgment`) |
| Unauthenticated API access | bearer middleware on all non-health routes; legacy `/v1` covered too |
| Path traversal / symlink escape | lexical rejection + canonicalize containment (`fs_safety::resolve_in_workspace`); deepest-existing-ancestor check re-done after `create_dir_all` (fixes the symlinked-parent escape) — tested by `write_file_rejects_symlinked_parent_escape` |
| `workingDirectory` mismatch at session creation | canonical containment against the deployment workspace root (`validate_working_directory`, `409`-class `workspace_mismatch`) |
| Env secret leakage to shell | `env_clear` + allowlist baseline + explicit passthrough |
| Runaway processes | byte-capped pipes, per-command timeout, process-group SIGKILL, cancellation; MCP children killed on Drop/timeout |
| Unattended dangerous operations | default approval handler denies; headless broker defaults to DENY on timeout and cancel; decisions atomic + single-use + audited |
| Secrets from MCP child processes | env doctored for spawned MCP servers; credentials never leave the server process (`models`/`providers` endpoints return metadata only) |
| Internal leaks in error responses | `internal` errors keep details server-side (`routes.rs` clients get generic message plus short outcome-shaped messages); execution errors name outcomes and keep the raw diagnostic in `error.detail`; it is available to authenticated clients by design, so treat error detail as crossing the bearer boundary |
| Secrets in config | API key via env (`AGENTOS_API_KEY`) preferred; `Secret` redacts Debug; provider keys read from env refs in config, never logged |
| Oversized bodies / abusive clients | `body_limit_bytes` clamped 1 KiB..64 MiB; per-request `408 request_timeout` (SSE/WS exempt by design) |
| Request tampering / lost replay semantics | `Idempotency-Key` + full SHA-256 body fingerprint; conflict and missing-key semantics defined (`idempotency_conflict`, `idempotency_missing`) |
| Browser CSRF / cross-origin reads | CORS default empty (same-origin only); opt-in allow-list; **CORS is not authentication** and never substitutes the bearer check |
| WebSocket hijacking from browsers | origin-bearing upgrade refused unless the configured allow-list contains the origin; auth applies pre-upgrade |

## Residual risks (accepted, stated)

1. **Workspace confinement TOCTOU**: containment canonicalizes paths at
   resolution; between that and the syscall, another local actor can replace
   a path component (symlink swap). Bounded for tools that re-check discovered
   parents post-`create_dir_all`; unbounded for the generic race window
   (canonicalize-then-open). Mitigation is OS sandboxing (next item), not fix.
2. **Shell is by-design unrestricted.** `sh -c` with filtered env under host
   privileges; property sandbox `auto` (macOS Seatbelt / Linux bubblewrap)
   bounds writes + denies network, but Seatbelt **allows all reads by design**
   and `auto` silently degrades to no-sandbox on non-bwrap Linux
   (`sinks.rs`-level telemetry for degradation still weak, tracker). Sandbox
   posture: use `sandbox: seatbelt`/`bwrap` explicitly to fail-closed.
3. **MCP third-party trust.** A configured MCP server is executed locally
   (stdio, env doctored) and its tool results cross the model boundary as
   data; its schemas are supplied verbatim by the server. Trust posture: treat
   every MCP description/result as untrusted data; permissions gate
   invocations as ExternalProcess, but a malicious server can shape what the
   model sees (prompt injection, bounded only by the permission layer).
4. **Prompt injection via file contents** remains unscrubbed: containment and
   permissions bound blast radius, not injection.
5. **No per-token identity**: see the auth section — one token = one principal
   = full authority across every execution and permission. Do not deploy remotely
   with multiple holders sharing the token.
6. **Unpruned audit & permission rows**: no security downside, but decisions
   and inputs persist indefinitely in the SQLite file; relevant for secrets
   passed through tool inputs (avoid passing secrets as tool args).
7. No cargo-audit/dependency gate in CI yet (tracker).

## Stance

Same as Phase 1: never claim containment equals isolation. Loopback is a
reachability fence, not a security boundary; the bearer token is the sole
authorization fact in remote mode and it confers total authority; the durable
store inherits this authority's decisions. Operators deploying beyond
loopback should provide the acknowledgment only after hardening their network
position.
