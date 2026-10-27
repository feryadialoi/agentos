#!/usr/bin/env python3
"""Inventory all persisted eval runs mentioning rust-intel scenarios.

Deterministic; reads only persisted artifacts. Prints per-run summary:
run id, scenario count, trials per scenario, outcome counts.
"""
import json
import pathlib
import sys

RUNS = pathlib.Path(".agentos/eval/runs")

for run_dir in sorted(RUNS.iterdir()):
    if not run_dir.is_dir():
        continue
    manifest = run_dir / "manifest.json"
    if not manifest.exists():
        continue
    m = json.loads(manifest.read_text())
    ids = m.get("scenario_ids", [])
    if not any(i.startswith("live-rust-") for i in ids):
        continue
    lines = []
    for sid in sorted(i for i in ids if i.startswith("live-rust-")):
        rec_path = run_dir / f"{sid}.json"
        if not rec_path.exists():
            lines.append(f"{sid}: MISSING")
            continue
        rec = json.loads(rec_path.read_text())
        trials = rec.get("trials", [])
        outcomes = {}
        for t in trials:
            ok = t.get("quality", {}).get("task_success")
            rel = t.get("quality", {}).get("reliability")
            key = f"{ok}/{rel}"
            outcomes[key] = outcomes.get(key, 0) + 1
        lines.append(f"{sid}: n={len(trials)} {outcomes}")
    print(f"{run_dir.name}  base={m.get('model','-')}  trials_per={m.get('trials_per_scenario','-')}")
    for line in lines:
        print("   ", line)
