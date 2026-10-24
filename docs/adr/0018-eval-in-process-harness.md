# ADR 0018 — Evaluation harness: in-process, temp-dir isolation

(Jev-assessed: in-process ranked #1 of 3, relevance 0.95; temp-dir copy ranked #1 of 3, relevance 0.92)

## Context

v0.6 adds an evaluation & benchmarking system. The engine must execute
versioned scenarios against AgentOS agents and grade them, without
building a second agent runtime and without mutating fixture or
developer workspaces.

## Constraints

- Reuse `Agent::builder()` + the existing executor; no new execution engine.
- CI must run offline (mock provider); live providers only when configured.
- Concurrent trials must not share writable state; cleanup must be reliable.
- Rust 2024 edition; no new infra (no k8s, no external DB, no broker).

## Alternatives

1. **Out-of-process HTTP/SSE harness** against `agentos serve` forces
   production-path parity but adds orchestration load, port management
   and auth plumbing that converts every offline CI scenario into a
   server test — high maintenance for marginal signal.
2. **In-process harness** — the eval crate constructs `Agent`s with
   `workspace` pointed at an isolated directory and consumes the same
   `AgentEvent` stream production uses. One dependency direction
   (`agentos-eval → agentos`), MockProvider works natively, tracing is
   captured in-process.
3. Dual (trait boundary + HTTP adapter) — premature; no operational
   requirement for remote evaluation yet.

## Decision

- `agentos-eval` implements the runner **in-process** over the `agentos`
  SDK facade. Scenario→agent mapping goes through an `RuntimeAdapter`
  trait so an HTTP adapter can be added later without touching graders,
  metrics or storage.
- **Isolation**: every trial gets a fresh temp-directory copy of the
  fixture. No git worktrees (they mutate fixture `.git` refs). The
  agent's containment guarantees (read/write canonicalization, atomic
  writes, shell env filtering) bound the trial further.
- This is **not a security sandbox**: subprocesses run with host
  privileges (same posture as the runtime, documented in the threat
  model). Untrusted fixtures require stronger isolation before their
  shell-graders run — grader commands are declared in *trusted* scenario
  manifests shipped in-repo, not in untrusted manifests.

## Consequences

- Evaluations share the exact execution loop, permission engine and
  event vocabulary production uses.
- HTTP-path parity is deferred; the adapter trait records that debt.

## Revisit criteria

Remote/eGPU evaluation needs, or a scenario suite requiring real OS
sandboxing (then: container backend per the scenario trust policy).
