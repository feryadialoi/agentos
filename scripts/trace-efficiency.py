#!/usr/bin/env python3
"""Trace-efficiency baseliner (v0.7).

Parses persisted eval run directories (.agentos/eval/runs/<run-id>) and
emits per-trial execution-efficiency evidence on stdout:

- tool call count, tool failures, total tool output bytes;
- total input/output tokens (provider-reported usage);
- input-token-per-tool-call ratio (turn-quadratic resend indicator);
- concrete redundancy attribution from v0.7 traces, which carry a
  bounded tool-input echo per tool_requested record: identical repeated
  arguments of the same tool (e.g. re-reading the same path), and
  consecutive same-tool repeats.

Deterministic; reads only persisted artifacts — never re-executes.

Usage: python3 scripts/trace-efficiency.py <run-id> [<run-id> ...]
"""

import json
import pathlib
import sys
from collections import Counter, defaultdict

RUNS = pathlib.Path(".agentos/eval/runs")


def parse_args(argv):
    if not argv:
        print(__doc__)
        sys.exit(2)
    return argv


def parse_echo(echo):
    """Raw tool-input echo serialized at call time; may be an ellipsis-marked
    truncation (not complete enough for attribution)."""
    if not echo:
        return None
    raw = echo.strip()
    if raw.endswith("…"):
        return None
    try:
        value = json.loads(raw)
    except (json.JSONDecodeError, ValueError):
        return None
    return value if isinstance(value, dict) else None


def suitability_key(name, args):
    """Args that distinguish one call from another for reuse analysis."""
    if name == "read_file":
        return args.get("path")
    if name in ("write_file", "edit_file"):
        return None  # side-effecting; never "reused"
    if name in ("grep",):
        return json.dumps(args, sort_keys=True)
    return None


def analyze(run_id):
    run_dir = RUNS / run_id
    manifest = json.loads((run_dir / "manifest.json").read_text())
    trials = defaultdict(lambda: {"tools": [], "out_bytes": 0, "n_req": 0, "n_fail": 0})
    for trace_file in (run_dir / "traces").glob("*.jsonl"):
        for line in trace_file.read_text().splitlines():
            e = json.loads(line)
            key = (e.get("scenario_id"), e.get("trial_id"))
            t = trials[key]
            kind = e.get("kind")
            if kind == "tool_requested":
                t["n_req"] += 1
                t["tools"].append((e.get("tool"), e.get("detail")))
            elif kind == "tool_completed":
                detail = e.get("detail") or ""
                if "out=" in detail:
                    t["out_bytes"] += int(detail.split("out=")[-1].rstrip("B"))
            elif kind == "tool_failed":
                t["n_fail"] += 1

    verdicts = {}
    for result_file in run_dir.glob("*.json"):
        if result_file.name == "manifest.json":
            continue
        data = json.loads(result_file.read_text())
        for trial in data.get("trials", []):
            q = trial.get("quality", {})
            verdicts[trial.get("trial_id")] = trial

    rows = []
    for (scenario_id, trial_id), t in sorted(trials.items()):
        tokens_in = tokens_out = None
        success = None
        trial = verdicts.get(trial_id)
        if trial:
            q = trial.get("quality", {})
            tokens_in = q.get("input_tokens")
            tokens_out = q.get("output_tokens")
            success = q.get("task_success")

        # Redundancy attribution over carries-args tools.
        seen_args = {}
        duplicate_reuse = 0
        consecutive = 0
        last_tool = None
        for name, echo in t["tools"]:
            if not echo:
                last_tool = name
                continue
            args = parse_echo(echo) or {}
            key = suitability_key(name, args)
            if key is not None:
                if seen_args.get((name, key)):
                    duplicate_reuse += 1
                seen_args[(name, key)] = True
            if name == last_tool:
                consecutive += 1
            last_tool = name

        per_tool = (tokens_in / t["n_req"]) if (tokens_in and t["n_req"]) else None
        rows.append({
            "run": run_id,
            "model": manifest.get("model"),
            "scenario_id": scenario_id,
            "trial_id": trial_id,
            "success": success,
            "tool_calls": t["n_req"],
            "tool_failures": t["n_fail"],
            "tool_output_bytes": t["out_bytes"],
            "input_tokens": tokens_in,
            "output_tokens": tokens_out,
            "input_tokens_per_tool_call": round(per_tool, 1) if per_tool else None,
            "duplicate_same_args": duplicate_reuse,
            "consecutive_same_tool": consecutive,
        })
    return manifest.get("model"), rows


def main():
    all_rows = []
    model = None
    for run_id in parse_args(sys.argv[1:]):
        _model, rows = analyze(run_id)
        all_rows.extend(rows)

    print(f"{'scenario':<34}{'succ':<9}{'tools':>6}{'fail':>5}{'toolKB':>8}"
          f"{'in_tok':>8}{'out_tok':>8}{'in/tool':>9}{'dup':>5}{'run-on':>7}")
    for r in all_rows:
        print(f"{r['scenario_id']:<34}{str(r['success']):<9}"
              f"{r['tool_calls']:>6}{r['tool_failures']:>5}"
              f"{r['tool_output_bytes'] // 1024:>8}"
              f"{r['input_tokens'] or 0:>8}{r['output_tokens'] or 0:>8}"
              f"{str(r['input_tokens_per_tool_call']):>9}"
              f"{r['duplicate_same_args']:>5}"
              f"{r['consecutive_same_tool']:>7}")

    totals = defaultdict(Counter)
    for r in all_rows:
        c = totals[(r["scenario_id"], r["model"])]
        c["trials"] += 1
        c["input_tokens"] += r["input_tokens"] or 0
        c["tool_calls"] += r["tool_calls"]
        c["duplicate_same_args"] += r["duplicate_same_args"]
    print("\nper-scenario totals (scenario | model):")
    for (scenario_id, m), c in sorted(totals.items()):
        print(f"  {scenario_id} | {m}: trials={c['trials']} input_tokens={c['input_tokens']} "
              f"tool_calls={c['tool_calls']} duplicate_same_args={c['duplicate_same_args']}")


if __name__ == "__main__":
    main()
