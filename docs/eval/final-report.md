# AgentOS v0.6 — Evaluation Engineering Final Report

## What was delivered

An evaluation & benchmarking system (`agentos-eval` crate + `agentos
eval` CLI) that measures AgentOS agents as evidence, not opinion:

- **Scenario layer**: JSONC manifests with required `schemaVersion`,
  closed category set (§8.1–8.7), fixture pinning, execution limits,
  and load-time validation (unknown keys rejected, ids slug-checked,
  regexes compile-checked, duplicate ids a hard error).
- **Isolation (ADR 0018)**: every trial runs in a fresh temp-copy of
  the fixture with an independent pristine copy for diff grading.
  Fixtures were proven unmodified under runs (test). This is not an
  OS sandbox — documented everywhere it matters.
- **Execution**: the real `agentos` runtime (SDK facade) drives each
  trial; runtime `AgentEvent`s are converted into correlated trace
  records (`run_id`/`scenario_id`/`trial_id`/tool ids) and persisted
  as jsonl. Task timeout and parent cancellation are enforced at the
  runner for all adapters.
- **Grading (ADR 0022)**: composable graders — `command` (test
  suites), `file_exists`, `file_contains`, `json_shape`,
  `output_contains`, `diff_policy` (created-or-modified semantics;
  `critical` severity is an independent safety violation), and an
  advisory-only `llm_judge` that cannot override failing required
  graders and records incomplete rather than fake evidence without a
  judge model.
- **Quality vector (ADR 0021)**: task_success / correctness /
  tool efficiency / tokens / cost estimate / latency / reliability /
  safety — separated, explainable, `incomplete` when evidence is
  missing. No weighted aggregate exists.
- **Statistics (§11)**: Wilson 95% intervals on success rates,
  medians, p95 (n≥10); exploratory flags when intervals overlap.
- **Persistence (ADR 0020)**: immutable run directories, atomic
  staged writes, human-inspectable JSON + trace jsonl.
- **Regression gates (ADR 0023)**: PASS / FAIL / INCONCLUSIVE /
  NOT_EVALUATED — validated by tests; a different-scenario-set
  comparison is rejected; promotion of baselines is an explicit CLI
  action writing a pointer file.
- **Budgets (§18)**: trial budget state (concurrency-safe — verified
  by a direct probe and unit test; see "Toolchain anomaly" below)
  stops scheduling and marks partial runs `budget_exhausted`.
- **CI (ADR 0024)**: Tier-1 offline suite runs in ci.yml with zero
  model spend.

## Jev consultations (actual calls)

| Decision | Instrument | Result |
|---|---|---|
| Harness architecture (3 candidates) | jev_rank | in-process #1 (0.95 rel) |
| Isolation strategy (3 candidates) | jev_rank | temp-dir copy #1 (0.92) |
| JSON-snapshot storage | jev_ask | 0.80 yes |
| JSONC manifests + validation | jev_ask | 0.82 yes |
| Quality vector, no blend | jev_ask | 0.89 yes |
| Evidence states for gates | jev_ask | 0.93 yes |
| Advisory-only judge | jev_ask | 0.82 yes |
| Mandatory per-scenario multi-agent baseline | jev_ask | **0.54 — uncertain** |

The 0.54 was treated as the honest signal it is: ADR 0025 records the
interpretation (suite-level pairing, per-trial overhead metrics;
scenario-enforced pairing deferred) rather than manufacturing
confidence.

## Validation evidence (all recorded in-repo)

- `cargo fmt --check`, `cargo clippy --workspace --all-targets
  -- -D warnings`, `cargo test --workspace` — all green.
- Offline end-to-end: `agentos eval run --suite offline-core --trials 2`
  → persisted run with 100% task success over the scripted scenario,
  trace jsonl on disk, report renderable, baseline promotion +
  comparison resolving gates (INCONCLUSIVE at n=3 vs min-5 policy —
  exactly the designed honest behavior).
- Attention was placed on: adapter failure ⇒ failure/incomplete (never pass);
  missing grader ⇒ incomplete; timeout ⇒ reliable Timeout
  classification; critical diff-policy failure ⇒ safety violation and
  task failure; budget exhaustion ⇒ partial-evidence flag.

## Toolchain anomaly (recorded for maintenance)

`AtomicI64::fetch_update` + `checked_sub` exhibited semantics where a
`None`-returning update applied as if `Some(current−1)` (`0 → −1`,
`Ok`) — reproduced with a standalone rustc probe under this
environment's toolchain. `reserve_trial` therefore uses an explicit
`compare_exchange` guard on `remaining > 0`, with a unit test pinning
the budget behavior.

## Known limitations (honest list)

1. No OS sandbox; command graders restricted to trusted manifests.
2. Network "disabled" is containment-level, not a pf/firewall rule.
3. Trials run sequentially; cancellation across concurrent trials is
   design-ready but not exercised end-to-end.
4. Live-model Tier-2/3 workflows are documented and tool-supported
   but not wired into scheduled CI (needs credentials + budget owner).
5. LLM judge lives but requires judge-model configuration; its rubric
   mechanics (bias/variance sampling) are scaffolding, not validated.
6. No distributed execution, no external DB, no dashboard — per scope.

## Definition of Done mapping

Items 1–11, 13–19 met; item 12 (CI integration) operational at
Tier 1; item 20 demonstrated by the persisted offline end-to-end run
(`live-model` runs remain a Tier-2 operator action by design — the
evaluation system, not the model, is what v0.6 proves).
