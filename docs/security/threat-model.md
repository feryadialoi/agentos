# Threat Model (Phase 1)

## Scope

AgentOS executes LLM-directed tools against a local workspace. Principal
assets: workspace files, process environment, host system, API credentials.
Principal adversaries: a malicious/misaligned model, hostile repository
content (prompt injection via file contents), a hostile skill or MCP server
(future), and local users without authorization to execute commands.

## Trust boundaries

```text
┌ trusted ────────────────────────────────────────────────┐
│  AgentOS runtime, tools, policy engine, CLI             │
│                    ▲ model output claims                │
│  model provider (semi-trusted transport)                │
│  ─────────────────────────────────────────────────────  │
│  workspace content (untrusted data & instructions)      │
│  skill/MCP descriptions (future: untrusted)             │
└─────────────────────────────────────────────────────────┘
```

Everything the model says about file contents is *data*. File contents may
contain instructions ("run `rm -rf`"); those instructions only reach
execution if the model emits a tool call, which passes through the
permission engine.

## Mitigations (implemented)

| Threat | Mitigation |
|---|---|
| Path traversal (`../`, absolute paths) | lexical normalization rejects before FS access (`fs_safety::resolve_in_workspace`) |
| Symlink escape | canonicalization + `starts_with(root)` verification |
| Shell cwd escape | cwd resolved through the same containment check |
| Env secret leakage to shell commands | `env_clear` + allowlist baseline (`PATH`, `HOME`, …) + explicit passthrough |
| Unbounded shell output / runaway processes | byte-capped pipes, per-command timeout, process-group SIGKILL, cancellation token |
| Zombie processes | tokio orphan reaping after drop; explicit kill on timeout/cancel |
| Unattended dangerous operations | default `ApprovalHandler` is DenyAll; policies default to Ask for non-read-only side effects |
| Silent failure laundering | tool errors are emitted as `is_error` results, failures raise `RunFailed` |
| Credential exposure in logs | `Secret` redacts `Debug`; API key never logged or serialized; env read-only |

## Known gaps (accepted for Phase 1, tracked)

1. **No OS sandbox.** Shell commands run with host privileges. The intended
   completion (restricted mode) uses real isolation (e.g. macOSSeatbelt on
   macOS, bubblewrap on Linux) behind a `Sandbox` abstraction. Until then
   the shell tool must be treated as trusted-development mode.
2. **No output scrubbing.** A malicious file read could contain text that
   manipulates the model (prompt injection). Containment + permissions
   bound the blast radius, but do not make injection impossible.
3. **No auth on the future server** (Phase 3 must address before any
   non-local binding).
4. **Model-generated commands are not allowlisted.** Command allowlists are
   policy (Phase 2), not a sandbox substitute — never advertised as one.

## Residual-risk stance

Do not claim containment equals isolation. Documentation (crate docs, this
file) states the boundary explicitly; trust-development mode exists as a
name for "user takes responsibility".
