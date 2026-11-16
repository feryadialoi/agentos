# ADR 0050: Verification as part of the work

Date: 2026-11-15
Status: Accepted

Implemented in PR #24, PR #29, PR #31 and `d202d01`. Related: ADR 0018 to 0025
(evaluation harness and gates).

## Context

The 2026-11-15 hardening batches (PRs #15 to #23) were found by reading code.
Reading missed defects that depend on interleavings and restarts. Behaviour
that only a model shows (what a bot answers to a greeting) had no check at all,
and memory quality had no measurement.

## Decision

Four layers, each with a stated limit:

1. **Property tests** (`proptest`, at most 64 cases each, every binary under
   1.5 s). Gateway inbox against a reference model (claim order, no double run,
   isolation between bots that share message ids, restart rules), the outbox
   (at least once, bounded attempts, final states), chat chunking and
   `truncate` over arbitrary Unicode, memory scopes (recall and forget never
   cross a bot or a user, legacy rows as ADR 0040 says), compaction (tool_use
   and tool_result stay paired), reminder backoff, the bot hop counter, the
   token ledger (`e85c1d6`). They found 4 defects in PR #24 (a finished turn
   re-running after a restart, a new message overwriting an interrupted turn,
   a double-counted hop, an outbox row claimed again after each crash).
2. **TLA+ model of the permission flow** (`docs/verification/permission_flow.tla`,
   checked with TLC, three configurations; 3,026,498 states generated, 689,948
   distinct, no error). It found 2 defects (an "Always allow" grant readable
   after its decision failed to land; permission rows left `pending` forever
   after a crash). The first grant fix was rejected by the model and needed a
   second round. CI runs it in its own workflow `.github/workflows/verification.yml`
   only when `docs/verification/**`, `scripts/check-permission-model.sh`,
   `crates/agentos-server/src/broker.rs` or the workflow change, with TLA+ tools
   v1.7.4 pinned by SHA-256 (about 2 minutes).
3. **Memory quality eval** (`crates/agentos-memory/tests/memory_quality.rs`,
   dataset `benchmarks/memory-quality/dataset.json5`, 56 queries). Offline on
   the local backend, part of `cargo test --workspace`. Baseline asserted just
   inside the measured values: recall@5 at least 0.90 (first run 0.686), stale
   facts 0, forgotten facts recalled exactly 0, leaks exactly 0, packet
   structure breaks 0, duplicates 0, context tokens mean at most 290.
4. **Persona behaviour evals.** Offline: `crates/agentos-server/tests/persona_behaviour.rs`
   drives the real gateway turn path with a fake Discord socket and a scripted
   model; part of `cargo test`. Live: `benchmarks/persona-live` (six chat turns)
   through `.github/workflows/persona-evals.yml`, by hand or Mondays 03:17 UTC,
   never on pull requests, one paid run at a time, fails unless every trial
   passes. The offline suite fails when the gateway's wording drifts from the
   live scenarios' copy of it.

## Alternatives rejected

- **Run TLC on every pull request.** Rejected: it runs only when the model's
  inputs change, so normal CI never waits for it.
- **Run the live persona suite in CI per PR.** Rejected: it costs money and its
  answers vary.
- **Assert nothing for MemoryOS.** The MemoryOS path of the memory eval asserts
  only leaks, forgotten facts and errors, as there is no baseline.

## Consequences

- A change to `broker.rs` needs a model update when it changes the flow.
- The grant race has no deterministic Rust test (a timing window); the model
  covers it.
- Not verified: the MemoryOS run of the memory eval has not been run; the live
  persona suite ran once by hand against the real model (PR #31) and its
  workflow downloads the newest release, so it works only once a release holds
  the suite.
- A hung test job is cut at 20 minutes (`fec0f7d`), after a single-thread
  runtime deadlock in a supervisor test held main for 100 minutes on 2026-11-15
  (`c679e96`).
