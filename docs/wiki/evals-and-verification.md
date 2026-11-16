---
title: Evals and verification
last_synthesized: 2026-11-16
sources: [ADR 0050, ADR 0018, ADR 0023, ADR 0024, ADR 0040]
---

# Evals and verification

## Purpose

Behaviour that depends on interleavings, restarts and model output is not found
by reading code. Four layers check it, and CI asserts baselines so a regression
fails a build. Each layer has a stated limit.

## How it works

| Layer | What it checks | Where it runs |
|---|---|---|
| Property tests (`proptest`, at most 64 cases, each binary under 1.5 s) | inbox, outbox, chat chunking and `truncate`, memory scopes, compaction pairing, reminder backoff, bot hop counter, token ledger | `cargo test --workspace` |
| TLA+ permission model (`docs/verification/permission_flow.tla`, TLC, 3 configs) | decided at most once, only requester or operator, no run without an allow, no run after timeout, cancel or crash, no deadlock, every request settles | `.github/workflows/verification.yml`, only on changes to `docs/verification/**`, `scripts/check-permission-model.sh`, `crates/agentos-server/src/broker.rs`; about 2 minutes |
| Memory quality eval (56 queries, `benchmarks/memory-quality/dataset.json5`) | recall, precision, MRR, stale facts, leaks, forgotten facts, structure, duplicates, context size | `cargo test --workspace`, offline, local backend |
| Persona evals | bot greeting, no tool markup, persona voice, reply language, no context leakage, answer fits one message | offline suite in `cargo test`; live suite `benchmarks/persona-live` opt-in |

- **Memory baseline asserted:** recall@5 at least 0.90 (first run 0.686), recall@18 at
  least 0.90, precision@5 at least 0.28, MRR at least 0.72, stale facts 0, stale
  messages at most 3, leaks exactly 0, forgotten facts recalled exactly 0, query errors
  exactly 0, structure breaks 0, duplicates 0, mean context tokens at most 290.
- **Persona offline suite** (`crates/agentos-server/tests/persona_behaviour.rs`) runs the
  real `handle_socket_message` and `run_discord_chat` over a fake Discord socket and a
  scripted model. It also fails when the gateway's wording drifts from the live
  scenarios' copy of it.
- **Persona live suite** (six scenarios): `.github/workflows/persona-evals.yml`, by hand
  or Mondays 03:17 UTC, never on pull requests, one paid run at a time, uses the newest
  released binary, fails unless every trial passes. Skips with a notice without
  `AGENTOS_OPENCODE_GO_API_KEY`. The `llm_judge` rubric is advisory; rule-based graders
  gate.
- **Chat scenarios** (`57e873b`): a manifest can set `task.history`,
  `environment.tools: "none"`, `environment.maxOutputTokens` and the `output_matches`
  grader.
- **CI guards.** Test job cut at 20 minutes. Property test defects found in PR #24: 4;
  model defects: 2; all fixed.

## Configuration

Run locally: `cargo test -p agentos-memory --test memory_quality -- --nocapture`;
`cargo test -p agentos-server --test persona_behaviour`;
`TLA2TOOLS=/path/to/tla2tools.jar scripts/check-permission-model.sh`;
`agentos eval run --suite persona-live --trials 1` (needs the key). MemoryOS run of the
memory eval: `AGENTOS_MEMORYOS_URL`, `AGENTOS_MEMORYOS_API_KEY`. Guide:
`docs/guides/evaluation.md`; model: `docs/verification/README.md`.

## Failure modes

- **A change to `broker.rs` that alters the flow** needs the model updated, or the
  workflow fails.
- **Grant race has no deterministic Rust test.** It was a timing window; the model
  covers it.
- **The MemoryOS path of the memory eval has not been run.** It asserts only leaks,
  forgotten facts and errors.
- **Live suite drift.** It downloads the newest release, so it works only once a release
  contains the suite and the scenario features. One manual live run passed (PR #31).
- **A hung test** (a supervisor test blocked the only runtime thread while holding the
  store lock) held main for 100 minutes on 2026-11-15 (`c679e96`, `fec0f7d`).
- **Open memory limits:** paraphrase with no shared words, Indonesian word forms,
  credentials recalled.

## Source pointers

- `crates/agentos-server/tests/`: `gateway_inbox_properties.rs`,
  `gateway_outbox_properties.rs`, `gateway_budget_properties.rs`,
  `reminder_backoff_properties.rs`, `persona_behaviour.rs`.
- `crates/agentos-memory/tests/memory_quality.rs`.
- `crates/agentos-eval/` (harness), `benchmarks/persona-live/`, `benchmarks/memory-quality/`.
- `docs/verification/`, `scripts/check-permission-model.sh`, `.github/workflows/`.

## Related

[Permissions and approval cards](permissions-and-approval-cards.md), [Memory](memory.md),
[Discord gateway](discord-gateway-and-personas.md), [Durable turns](durable-turns-and-restarts.md), ADR 0050.
