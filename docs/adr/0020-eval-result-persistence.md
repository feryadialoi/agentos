# ADR 0020 — Result persistence: append-only JSON artifacts on disk

(Jev-assessed: 0.80)

## Context

Evaluation results are write-once, must stay immutable for baseline
comparison, and must remain human-inspectable (glanceable diffs in
reviews, no tooling mandatory to read them).

## Alternatives

SQLite adds query power and transactionality, but results are never
random-access-updated after the run closes, and composites (manifest +
scenario JSON + jsonl traces) diff better in git and survive corruption
locally (one bad file shouldn't take out the whole store).

## Decision

- One directory per run under `.agentos/eval/runs/<run_id>/`:
  - `manifest.json` — run identity (ID, timestamp, model, agentos
    commit via env-reported revision, limits, scenario list, trials);
  - `<scenario_id>.json` — per-scenario aggregate + per-trial records
    (quality vector, usage, tool stats, failure classification,
    grade evidence summaries);
  - `traces/<trial_id>.jsonl` — structured trace events per trial.
- Writes are staged to temp files and renamed into place (the project's
  existing atomic-write convention); completed runs are considered
  immutable and `baseline promote` only copies a pointer file, never
  rewrites history.
- Cost figures, where present, are *estimates* derived from recorded
  token usage and a declared price table; missing usage data is
  reported as `unknown`, never fabricated.

## Consequences

- Baselines are plain files → reviewable, copyable, checksummable.
- Cross-run querying is done by loading JSON in the compare command;
  no SQL unless run counts demand it (revisit criteria below).

## Revisit criteria

Persistence of thousands of runs, or queryable server-side eval APIs.
