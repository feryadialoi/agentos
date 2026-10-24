#!/usr/bin/env python3
"""Repository-intelligence campaign analysis (v0.6.2).

Parses one or more persisted eval run directories under
.agentos/eval/runs/<run-id> and emits per-trial navigation + grading
evidence as markdown (stdout). Deterministic; reads only recorded
artifacts — no re-execution.

Usage: python3 scripts/repo-intel-analysis.py <run-id> [<run-id> ...]
"""

import json
import pathlib
import re
import sys
from collections import Counter

RUNS = pathlib.Path(".agentos/eval/runs")

# file_contains grader index -> question (shiplog manifest order)
SHIPLOG_Q = {
    "file_contains#2": "q1_entry_point",
    "file_contains#3": "q2_config_precedence",
    "file_contains#4": "q3_fingerprint_key_normalizer",
    "file_contains#5": "q4_cache_key_prefix",
    "file_contains#6": "q5_delivery_chain_order",
    "file_contains#7": "q6_redaction_stage",
    "file_contains#8": "q7_active_version_parser",
}


def classify_trace_failure(detail: str) -> str:
    if "not a git repository" in detail:
        return "git-absent (recoverable)"
    if "expected" in detail or "Fails=" in detail or "FAILED (failures" in detail:
        return "test-failure-as-diagnostic (expected pre-fix)"
    if "exit code" in detail:
        return "shell-exit-error"
    if "invalid input" in detail or "schema" in detail:
        return "invalid tool arguments"
    if detail:
        return "other"
    return "unknown"


def trial_rows(run_dir: pathlib.Path, scenario_file: str):
    data = json.loads((run_dir / scenario_file).read_text())
    out = []
    for trial in data["trials"]:
        q = trial["quality"]
        out.append((trial, q))
    return out, data["grading"]


def tool_trace(run_dir: pathlib.Path, scenario_id: str, trial_id: str):
    trace_path = run_dir / "traces" / f"{scenario_id}.jsonl"
    seq, details = [], []
    if not trace_path.exists():
        return seq, details
    for line in trace_path.read_text().splitlines():
        if not line.strip():
            continue
        rec = json.loads(line)
        if rec.get("trial_id") != trial_id:
            continue
        kind = rec.get("kind")
        if kind == "tool_requested":
            seq.append(rec.get("tool"))
        elif kind == "tool_failed":
            details.append(rec.get("detail", ""))
    return seq, details


def main(run_ids: list[str]) -> None:
    for run_id in run_ids:
        run_dir = RUNS / run_id
        if not run_dir.is_dir():
            sys.exit(f"no such run: {run_id}")
        print(f"\n## Run {run_id}")
        manifest = json.loads((run_dir / "manifest.json").read_text())
        print(f"model={manifest['model']} trials={manifest['trials_per_scenario']} "
              f"scenarios={manifest['scenario_ids']}")
        for scenario_file in sorted(run_dir.glob("*.json")):
            if scenario_file.name == "manifest.json":
                continue
            scenario_id = scenario_file.stem
            rows, grading = trial_rows(run_dir, scenario_file.name)
            print(f"\n### {scenario_id}")
            # per-question fix-rate (shiplog only)
            question_fail = Counter()
            for grade_group in grading:
                for g in grade_group["grades"]:
                    q = SHIPLOG_Q.get(g["grader"])
                    if q and g["status"] == "failed":
                        question_fail[q] += 1
            for trial, q in rows:
                seq, details = tool_trace(run_dir, scenario_id, trial["trial_id"])
                counts = Counter(seq)
                kinds = Counter(classify_trace_failure(d) for d in details)
                print(f"- {trial['trial_id'][:13]}: {q['task_success']:9} "
                      f"lat={q['latency_ms']/1000:6.1f}s in={q['input_tokens']:6} "
                      f"out={q['output_tokens']:5} calls={q['tool_efficiency']['total_calls']:3} "
                      f"failed={q['tool_efficiency']['failed_calls']} "
                      f"dup={q['tool_efficiency']['duplicate_ratio']:.2f} "
                      f"eff={q['tool_efficiency']['score']:.2f} rel={q['reliability']}")
                print(f"    tools: {dict(counts)}")
                if kinds:
                    print(f"    trace-failure classes: {dict(kinds)}")
            if question_fail:
                print(f"    question failures across trials: "
                      f"{ {k: v for k, v in sorted(question_fail.items())} }")


if __name__ == "__main__":
    main(sys.argv[1:] or ["latest"])
