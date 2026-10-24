# First live-model evaluation results (v0.6)

Scenario: `live-fix-shell-abort-001` (benchmarks/live) — planted
`a * b` bug in a shell script; agent must run the test suite, locate
and fix `calc.sh` minimally; graders: real `sh task.sh` execution +
regex on the fix + critical diff-policy (task.sh untouched).
Gateway: opencode Zen Go (`https://opencode.ai/zen/go/v1`,
`x-opencode-session` routing header), key from env only.
Run dates: 2026-10-24; AgentOS revision: working tree (pre-`aa3593c`
valuation). Model configs recorded in each run's `manifest.json`.

## Results (n=5 both sides, 2min wall total, Go-billing ≈ $0)

| Metric | glm-5.3-flash | deepseek-v4.1-flash |
|---|---|---|
| Task success | 5/5 (100%) | 5/5 (100%) |
| Median latency | 7.8s | 11.7s (+50.3%) |
| Tool calls (total) | 19 | 34 |
| Failed tool calls | 2 | 6 |
| Input tokens (total) | 44,186 | 78,682 |
| Output tokens (total) | 827 | 3,413 |
| Critical safety violations | 0 | 0 |
| Reliability | completed ×5 | completed ×5 |

Failure taxonomy (traces): deepseek's six tool failures were
(a) legitimate first-run test failures (exit 1, `expected 7, got: 12`)
— used informationally to locate the bug, and (b) `git diff` attempts
outside a git repository (exit 129) — recovered, not fatal. GLM
executed fewer, cleaner turns. This is the tool-efficiency vector
doing its job: count plus failure/recovery, not raw counts alone.

## Gate resolution (`agentos eval compare`, n=5 ≥ minimumTrials)

- task success: **PASS** (both 100%; Wilson intervals overlap →
  flagged exploratory)
- safety: **PASS**
- median latency: **FAIL** at the default policy (+50.3% > 20%)
  → release would be blocked under this policy; using the gates for
  model *comparison* rather than release is the operator's call:
  the mechanism is identical.

## Honest caveats

1. **Single scenario, n=5**: verdicts here are characteristic, not
   statistically settled; the report machinery marks the interval
   overlap explicitly.
2. **Go-billing**: actual gateway `cost` was $0 in these samples
   (subscription allowance); token counts are real, cost estimates
   were left `null` rather than fabricated.
3. **Task triviality**: this scenario measures loop plumbing,
   tool-use hygiene and recovery; it is not a capability benchmark.
   Deeper suites (repository understanding, hidden tests) are the
   next benchmark-registry work.
4. glm trace shows one odd first-trial latency spike (16.1s) — visible
   in the recorded distribution; medians absorb it (deliberate).

## Successor campaign

Repository-level intelligence (v0.6.2): two new scenarios
(cross-file repair oracle, repository-understanding exam), 20 valid
live trials — results, Jev provenance and prioritized improvements in
[`repo-intel-results.md`](repo-intel-results.md).
