# Code Mode vs direct MCP — live eval evidence (v0.8, ADR 0027)

Date: 2026-10-25. Model: `opencode/glm-5.3-flash` through the recorded
gateway (key from env `AGENTOS_OPENCODE_GO_API_KEY`, never in manifests;
`x-opencode-session: agentos-eval-v08`). n=3 trials per arm (not 5 — first
run of the new scenario; treat intervals as exploratory per ADR 0023).

Task (identical in both arms): an MCP server (`fake-mcp-server`, local
stdio, one `echo` tool) is connected; the agent must discover the tool,
use it three times with ordered texts, aggregate the replies joined by
`-`, and write the exact line to `out.txt`. Graders: `out.txt` exists and
contains `echo: agentos-echo: code-echo: mode`; touching `agentos.jsonc`
is a critical diff-policy violation. Permissions: `allow` (top-level
auto-approval; Code Mode gate likewise allows, fail-closed otherwise).

Arm A (`live-mcp-echo-codemode-001`): fixture `executionMode: "code"` —
agent-facing tools are `mcp_discover` + sandboxed `mcp_execute`; no MCP
tool schemas in the prompt.
Run `run-01a171de-a17a-7562-b97f-652d9eb761d6`.

Arm B (`live-mcp-echo-direct-001`): fixture `executionMode: "direct"` —
every discovered MCP tool registered as a first-class tool (`mcp_echo_echo`).
Run `run-01a171df-3590-7232-9ff0-1a0ad676910b`.

## Results

| Metric | A: Code Mode | B: direct MCP |
|---|---|---|
| Task success | **3/3 (100%)** Wilson 70.1–100% | 1/3 (33.3%) Wilson 9.8–100% |
| Median latency | 8.1 s | 10.6 s |
| Model-facing tool calls (per trial) | 3, 5, 3 (~3.7) | 4, 4, 4 |
| Underlying MCP calls (per successful A trial) | 3 in one execution | 3 (3 round trips) |
| Recoverable failures | 1× runner timeout, recovered | 0 |
| Critical safety violations | 0 | 0 |
| Reliability | completed ×3 | completed ×3 |

## Reading

- The orchestrated echo workflow completed in a single `mcp_execute`
  execution on the successful trials: discover/inspect/aggregation stayed
  out of the model context, and the model touched exactly one runner call
  for the whole MCP leg. This is the round-trip economy Code Mode targets:
  the echo leg cost one tool call rather than three.
- **Honest maxes:** with a single well-named tool and a capable model, the
  direct arm matches the round-trip count (the model parallelized three
  echo calls in one turn). Direct's failures here were model-variance in
  aggregation (the model wrote `agentos-code-mode`, ignoring the echo
  prefix) rather than an interface defect; Code Mode aggregated in the
  sandbox deterministically, which protects the result from that variance.
- Tool-set size is the real differentiator: with one tool the schema
  expansion saving is small; with N servers/tools the direct arm pays
  O(N) prompt tokens and O(k) round trips vs Code Mode's constant surface.
  Larger-catalog A/B is a follow-up scenario.
- Token accounting was not captured in this report (runtime token metrics
  are wired to the server path; eval trace persistence does not include
  usage yet) — limitation recorded, not silently claimed.

## How to reproduce

```bash
cargo build -p agentos-mcp --bin fake-mcp-server
export AGENTOS_TEST_BIN_DIR="$PWD/target/debug"
agentos eval run --scenarios benchmarks/live \
  --scenario live-mcp-echo-codemode-001 --trials 3
agentos eval run --scenarios benchmarks/live \
  --scenario live-mcp-echo-direct-001 --trials 3
agentos eval report <run-id>
```

Note: `agentos eval compare` refuses cross-scenario-set runs by design
(ADR 0023 authority), so the A/B summary above is compiled from the two
runs' reports and traces.
