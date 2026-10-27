#!/usr/bin/env python3
"""Verify docs/eval/repository-intelligence-results.md claims against
persisted run artifacts under .agentos/eval/runs/.

Deterministic; reads only persisted artifacts — never re-executes.
For a given live-rust-<construct>-001 scenario, prints one aggregate
line per persisted run directory containing that scenario.
"""
import json
import pathlib
import statistics
import sys

RUNS = pathlib.Path(".agentos/eval/runs")


def summarize(trials):
    done = [t for t in trials if t["quality"].get("reliability") == "completed"]
    ok = [t for t in done if t["quality"].get("task_success") == "passed"]
    lat = sorted(t["latency_ms"] for t in done if t.get("latency_ms"))
    calls = sorted(t["quality"]["tool_efficiency"]["total_calls"] for t in done)
    toks_in = sorted(t["quality"].get("input_tokens", 0) for t in done)
    outs = sorted(t["quality"].get("output_tokens", 0) for t in done)
    extras = len(trials) - len(done)
    failed_policy = [
        t for t in trials
        if t["quality"].get("reliability") == "completed"
        and t["quality"].get("task_success") not in ("passed", None)
    ]
    return (
        f"{len(ok)}/{len(done)} passed"
        f" (+{extras} non-completed, {len(failed_policy)} completed-failed)"
        f" med {statistics.median(lat) / 1000:.1f}s"
        f" sum {sum(lat) / 1000:.1f}s"
        f" tools {statistics.median(calls)}"
        f" in {statistics.median(toks_in) / 1000:.1f}k"
        f" out {statistics.median(outs) / 1000:.1f}k"
    )


def main():
    scenario = sys.argv[1] if len(sys.argv) > 1 else "live-rust-refactor-001"
    for run_dir in sorted(RUNS.iterdir()):
        record_path = run_dir / f"{scenario}.json"
        if not record_path.exists():
            continue
        record = json.loads(record_path.read_text())
        print(run_dir.name[:29], summarize(record.get("trials", [])))
    return 0


if __name__ == "__main__":
    sys.exit(main())
