# Evaluation & Benchmarking (v0.6)

AgentOS v0.6 adds a controlled evaluation system: versioned scenarios,
isolated execution, explicit grading, a quality vector (never one
opaque score), persisted evidence, and regression gates against
explicitly promoted baselines. Decision records: ADR 0018–0025
(Jev-assisted; provenance recorded in each ADR).

## Run it

```bash
agentos eval list                                   # registry by category
agentos eval run --suite offline-core --trials 2    # offline (mock provider)
agentos eval run --scenario <id> --trials 5 \
  --model anthropic/claude-sonnet-4-5 --prices 3.0,15.0
agentos eval report <run-id>                        # markdown | --format json? fmt flag
agentos eval baseline promote <run-id>              # explicit only
agentos eval compare <baseline> <candidate> \
  --policy benchmarks/regression-policy.jsonc
```

Runs persist under `.agentos/eval/runs/<run-id>/` (gitignored):
`manifest.json`, one `<scenario>.json` per scenario, and
`traces/<scenario>.jsonl` per-scenario trace streams.

## Scenario manifests

JSONC (`benchmarks/**/*.jsonc`), required `schemaVersion: "1.0"`.
Fields: `id` (stable slug), `name`, `category` (one of §8's dotted
names), `fixture` (`fixtureSource` dir copied per trial + pinned
revision), `agent` (`mock` script with typed turns, or
`{"kind":"model","model":"provider/model"}`), `task` (prompt +
`timeoutSeconds`), `environment` (`network`, `maxToolCalls`,
`permissions`), `graders` (≥1), `multiAgent` (ADR 0025 metadata).

Graders: `command` (exit-code assertions), `file_exists`,
`file_contains` (regex), `json_shape` (required key paths),
`output_contains`, `diff_policy` (`forbiddenPaths` created-or-modified
semantics + `maxChangedFiles`; `severity: "critical"` failures are
independent safety blockers), `llm_judge` (**advisory only** — ADR
0022: it can never rescue a failing required grader; without a
configured judge model it records incomplete evidence).

## The quality vector

Per trial: `task_success` (passed/failed/incomplete), `correctness`
(fraction of required graders), `tool_efficiency` (quality-of-use
score: 1 − failures/total − consecutive-duplicate ratio), token
totals, `estimated_cost_usd` (price-table estimate — never billing
data, marked unknown without `--prices`), `latency_ms`, `reliability`
(completed/timeout/provider_error/tool_error/cancelled/interrupted),
`safety` (pass / critical violations). Suites aggregate per dimension
(rates with Wilson 95% intervals, medians, p95 at n≥10) with no
weighted blend; a scenario with missing grading evidence reports
**incomplete**, never pass.

## Regression gates

`agentos eval compare` resolves, per scenario and dimension:
`PASS`, `FAIL`, `INCONCLUSIVE` (below `minimumTrials`), or
`NOT_EVALUATED` (unconfigured). Only FAIL blocks a release;
INCONCLUSIVE is reported honestly and cannot silently become PASS.
Baseline/candidate with different scenario sets are rejected.

## Budgets (§18)

`run.maxTrials` (CLI `--max-trials`) stops scheduling new trials when
consumed; partial runs are labeled `budget_exhausted` and never
presented as complete evidence. In-flight cost overshoot is reported.

## CI tiers (ADR 0024)

- **Tier 1 (every PR)**: offline `agentos eval run --suite offline-core`
  over the mock provider (in ci.yml). No credentials.
- **Tier 2 (scheduled)**: live-model runs with explicit credentials
  and budgets (operator-run; not wired into scheduled CI yet).
- **Tier 3 (release)**: full suite, repeated trials, regression gates
  against the promoted baseline.

## Known limitations

- No OS sandbox: grader commands and trial subprocesses run with host
  privileges; command graders are restricted to trusted in-repo
  manifests (ADR 0018).
- Network policy is arrangement-level (contained tool runtime), not a
  pf-level guarantee for arbitrary subprocesses.
- Trials run sequentially today; `maxTrialSeconds`/concurrency knobs
  are declarative placeholders pending a concurrent scheduler (tests
  cover the budget state, which is concurrency-safe).
- `AgentAdapter::Model` relies on the SDK's credential resolution
  (env vars per provider); no per-scenario provider overrides yet.
- LLM judge is advisory and currently requires a configured judge
  model; without one it records incomplete (never fail, never fake).
