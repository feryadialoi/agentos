# AgentOS v0.6.2 — Repository Intelligence Campaign: Final Report

Campaign date: 2026-10-24 · AgentOS revision `0247b81` (commit provenance
recorded in every run manifest via `AGENTOS_COMMIT`) · successor to the
v0.6.1 live-model validation. Evidence: `docs/eval/repo-intel-results.md`,
`.agentos/eval/runs/` (gitignored, restartable via commands below).

## Primary question

> How effectively can the current AgentOS complete realistic
> repository-level software engineering tasks, and which measurable
> limitations prevent better performance?

## What was delivered

- Two new live (Tier-2) repository-intelligence scenarios with
  fixture-embedded deterministic oracles:
  - `live-opsqueue-cross-file-repair-001` (`coding.correctness`):
    planted restart-integrity data-loss bug spanning
    `store.py` → `models.py` → `worker.py`; verified exactly the 2
    planted tests fail pre-fix and all 10 pass post-fix; realistic
    distractors (unused metrics sink, unused backoff tuning).
  - `live-shiplog-locate-answer-001` (`repository.understanding`):
    7 exact-match navigation questions — entry point, config layer
    precedence, canonical-key normalizer, literal cache-key prefix,
    delivery chain order, process-stage ordering (redact vs dedupe),
    and active-vs-legacy parser with a lookalike dead module. Source
    modification blocked by a critical diff policy.
- Tier-1 offline twin `offline-shiplog-locate-answer` wired into
  `offline-core` (credential-free CI proof of fixture + graders +
  the repository.understanding category).
- Campaign suite `repo-intel-core` + trace-analysis script
  (`scripts/repo-intel-analysis.py`) classifying failed tool-call
  events from recorded traces.
- Campaign execution: 2 scenarios × 5 trials × 2 live models
  (glm-5.3-flash, deepseek-v4.1-flash; opencode Zen Go gateway) =
  20 valid trials. Zero critical violations. No runtime-reliability
  failure anywhere in the stream.

## Headline measurements

| Scenario | GLM (median lat / in-tok / calls) | DeepSeek (median lat / in-tok / calls) | Success |
|---|---|---|---|
| opsqueue-cross-file-repair | 17.4 s / 25.6k / 7 | 27.6 s / 66.2k / 13 | 5/5 both |
| shiplog-locate-answer | 17.5 s / 27.4k / 12 | 46.4 s / 92.0k / 25 | GLM 4/5 · DS 5/5 |

`agentos eval compare` (GLM baseline → DeepSeek candidate): success
PASS, safety PASS, median latency FAIL under the release policy
(+58.3%, +165.0% > 20%) — gates used for model comparison (identical
mechanism; operator choice, as in v0.6.1). All Wilson intervals
overlap → every success difference is flagged exploratory.

## Failure taxonomy (all 16 failed-tool-call events, valid trials)

| Class | Count | Nature |
|---|---:|---|
| git-absent probing (commit/diff/status/shell-git against non-git trial workspace) | 11 | environmental, recovered |
| pre-fix failing-test diagnostic (expected) | 1 | informational |
| chained command exit-1 (missing snapshot file in command chain) | 1 | recovered |
| invalid `git_commit` arguments (add_all and paths both set) | 1 | schema-level, recovered |
| legacy-fixture probe (`read_file shiplog/__main__?` under r0) | 1 | caught a defect in **my** fixture, not the model's |

Jev `jev_check` verification that "no trial ended in timeout /
provider_error / cancellation and all failures were recoverable
probes": **0.85**.

## Discoveries

1. **Task success did not contain the bottleneck; measurement design
   did.** Both models repaired the cross-file bug 5/5 with a handful
   of calls; the majority of failed-call signal (14/16) came from the
   harness environment, not the models or the runtime.
2. **GLM's miss is reproducible and comprehension-shaped.** q2 (config
   layer precedence) was answered outside the required value in BOTH
   shiplog runs (2/10 trials). Relevant files were likely already
   read — better tooling would not have changed the outcome; the exact
   oracle only flags it post-hoc.
3. **DeepSeek is accurate at a 2–5× token/tool premium.** It read 18–22
   files per navigation trial (vs GLM 8–12) and bypassed available
   grep/glob early turns. A real thrift-vs-accuracy axis that the
   current quality vector expresses unfairly (see L1).
4. **No evidence for missing runtime infrastructure.** No trial hit
   maxToolCalls, task timeout, context compaction, provider error,
   or required a non-default tool. Jev intervention gate (0.85):
   Tree-sitter / LSP / vector-retrieval investments are NOT justified
   by this evidence yet.
5. **The screener works.** The harness surfaced my own fixture defect
   (q1 presupposed `python -m shiplog` with no `__main__.py`; one trial
   probed for exactly it) — fixed in fixture r1, re-validated offline,
   GLM re-run, r0 shiplog records discarded with the defect documented.

## Jev consultations (actual calls, model `jev-1.14.0`)

| Decision | Instrument | Result |
|---|---|---|
| Campaign shape A: 2×5×2 | jev_rank | #1, 0.94 (B 0.93, C 0.93 — spread within noise, honestly not over-weighted) |
| Scenario design adequacy | jev_score | 9.07/10 (conf 0.65) |
| Limitation priority L1–L5 | jev_rank | L1 first 0.89; spread within noise |
| "Failures were recoverable; none fatal" | jev_check | 0.85 |
| Overall campaign adequacy | jev_score | 5.19/10 (conf 0.25) — adequate for characterization, weak for statistical claims |
| Add Tree-sitter/LSP/vector now? | jev_ask | 0.85 yes (to NOT adding them yet) |

## Validation evidence (in-repo)

- Offline: `agentos eval run --suite offline-core` green after every
  fixture revision (e.g. `run-01a16de7-166f-757c-9be8-d18ba5caa92e`).
- Fixture pre/post behavior verified in isolated temp copies before
  any campaign trial (exact 2-failure diff for the planted bug).
- Valid-fixture runs: GLM `run-01a16de0-19a9-…`, DeepSeek
  `run-01a16dd9-64ff-…`; discarded r0 GLM shiplog records retained in
  `.agentos/eval/runs/run-01a16dd5-edbf-…` for provenance.

## Known limitations (campaign-level, explicit)

- n=5 → intervals overlap; results are characteristic, not settled.
- One fixture per construct; quotable capability verdicts need suites.
- Prompts/fixtures/graders encode my blind spots (one caught, others
  may exist).
- No OS sandbox; network "disabled" is containment-level, not pf-level
  (inherited harness limitation, documented in ADR 0018).
- Costs left unpriced (`estimated_cost_usd: null`); token asymmetry is
  quantified, spend is not.
- Sequential trials; no distributed execution (per scope).

## Prioritized improvements (Jev-ranked; harness/metric/scenario scope)

1. **L1 — Redesign `tool_efficiency`**: consecutive same-tool turns in
   read/navigation phases are legitimate; score repeated identical
   arguments and post-edit re-reads instead of same-tool streaks.
2. **L2 — Git-init trial workspaces**: removes 14/16 of environmental
   failed-call noise and makes mid-run `git_diff` hygiene gradeable;
   one-line change in `TrialWorkspace::prepare`.
3. **L3 — Question-level grading detail in run records**: persist
   grader params (question slugs) into trial JSON so reports don't
   need a manual index→question map.
4. **L4 — Persist graded artifacts** (answers.json, final diffs) into
   the immutable run directory on failure: failure analysis should
   show *what* was wrong, not only that it didn't match.
5. **L5 — Record price tables in CI docs** to quantify model spend
   asymmetry (existing `--prices` flag suffices).

## Reproduce

```bash
cargo build --release
./target/release/agentos eval run --suite offline-core --trials 1
./target/release/agentos eval run --suite repo-intel-core --trials 5 \
  --model opencode/deepseek-v4.1-flash
./target/release/agentos eval compare <glm-run> <deepseek-run> \
  --policy benchmarks/regression-policy.jsonc
python3 scripts/repo-intel-analysis.py <glm-run> <deepseek-run>
```

## Status

Campaign executed, committed as `7c52945`. Baseline promotion remains
an explicit operator action (`agentos eval baseline promote <run-id>`)
pending the reference-model choice.
