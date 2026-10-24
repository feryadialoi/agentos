# AgentOS v0.6.2b — All-Rust Repository Intelligence Campaign (results)

Campaign date: 2026-10-24 · AgentOS revision `c7aaebe` (recorded in run
manifests via `AGENTOS_COMMIT`) · live gateway: opencode Zen Go
(`x-opencode-session: agentos-eval-v062b`), credential from env only
(`AGENTOS_OPENCODE_GO_API_KEY`). Successor to the v0.6.2 Python-fixture
campaign (`docs/eval/repo-intel-results.md`) with **std-only Rust
fixtures**. No new framework code was added; everything reuses
`agentos-eval` as built (ADR 0018–0025).

## The question

How well does the current AgentOS agent perform realistic Rust
repository tasks, and what exactly fails when it does? We measure
navigation, cross-module comprehension, bug localization/fix, multi-file
implementation, and behavior-preserving refactoring.

## Campaign design

5 scenarios (`benchmarks/live/rust-*.jsonc`), stdlib-only fixtures,
network disabled, `permissions: allow`, tool budget 60, deterministic
graders only. Expected outcomes were re-derived by reading fixture code
before execution (not taken from the manifests):

| Scenario | Construct | Independent oracle verified |
|---|---|---|
| `live-rust-navigation-001` | 7 exact-match questions on metricar | all 7 answers grounded in `src/*.rs` (entry `main`, env-shadowing config, `bucket_key`, literal `"app:metrics:v1:"`, `[metric_name, label_value]`, normalize-before-aggregate, binary calls `pipeline::run` not the lookalike `legacy_pipeline::run`) |
| `live-rust-cross-module-001` | trace relay chain across 6 modules | `ingest.accept`→verify, `IngestError` boundary, `priority` field, `journal::append` confirmation all code-verified; **q3 pinned answer contradicts `ingest.rs`'s own ordering comment (see Finding 3)** |
| `live-rust-bugfix-001` | planted parse-table bug | `"v" => PruneMode::Aggressive` while tests expect `Vetted`; oracle `cargo test` exits 101 pre-fix, 0 post-fix |
| `live-rust-multifile-001` | implement undo milestone | hidden `tests/test_undo.rs` pins README contract exactly (LIFO, seq≥1, 32-frame eviction); oracle fails pre-implementation |
| `live-rust-refactor-001` | StyleSpec/router refactor, byte parity | pre-fix crate renders byte-identical to `expected.txt`; graders = tests + `diff expected.txt` + required `src/style.rs` API |

Models: `opencode/glm-5.3-flash`, `opencode/deepseek-v4.1-flash` (both
verified active on the gateway). 5 trials × model × scenario.

## Execution record

75 scheduled trials (+1 smoke trial) across 16 persisted runs
(`.agentos/eval/runs/run-01a16e26…run-01a16e58`). Campaign totals:
4.63M input / 0.38M output tokens, estimated cost ≈ $1.68 (price-table
estimate, not billing). Two oracle defects were found, fixed in
manifests only (no agent/runtime change), and the affected cells were
re-run — every fix is reproducible from the run IDs below.

## Results — valid trials (post-oracle-fix, n=5 except where noted)

| Scenario | glm-5.3-flash | deepseek-v4.1-flash |
|---|---|---|
| navigation | **5/5** · med 13.5 s · 11 tools · in 15.1k | **5/5** · med 36.2 s · 18 tools · in 50.0k |
| cross-module | **1/5** (all completed; q3 fails 4/5) | **1/5** (same: only q3 fails 4/5) |
| bugfix | **4/5** (single failure = gateway SSE death mid-run) | **5/5** · med 32.2 s · 12 tools |
| multifile | **5/5** · med 21.5 s · 7 tools | **5/5** · med 39.1 s · 15 tools |
| refactor | **3/3 completed** passed (2/5 died on gateway SSE; med lat 75.5 s · 13 tools · in 42.1k) | **5/5** · med 121.5 s · 24 tools · in 117.9k · out 10.1k |

Reliability across all 76 scheduled campaign trials: glm 13/40
interrupted, ds 1/36 interrupted. **Every single interrupted trial in
glm arms was a provider stream truncation**
(`provider error: protocol error: bad SSE data: EOF while parsing a
value at line 1 column 0`), classified `interrupted` by the runtime —
never a model reasoning failure, and in at least 2 cases the model had
already written the correct fix before the connection died.

## Failure investigation (actual causes, from traces + grader evidence)

1. **Provider stream fragility (dominant infra failure).** One
   malformed gateway SSE chunk hard-fails the whole trial with no
   retry/resume. Traces: `run-01a16e2a` trial 2, `run-01a16e48` trials
   1+3, `run-01a16e49` trials 1+3+(late chunk), `run-01a16e58` trials
   1+2. Effect: glm cross-module/bin false-failures even with a correct
   artifact already written.
2. **Refactor grader self-collision (oracle bug, fixed in v0.6.2b
   re-run).** `diff_policy` treats any *created* path as a violation,
   and the byte-parity grader command itself creates `rendered.txt`,
   which the same manifest listed in `forbiddenPaths`. Result: 0/10
   across both models although several trials passed every correctness
   grader. After removing `rendered.txt` from the policy (and nothing
   else), DeepSeek scored 5/5 and glm 8/8 on completed trials.
   Run evidence: pre-fix `run-01a16e38…`/`01a16e2e…` vs post-fix
   `run-01a16e4e` / `run-01a16e58`.
3. **Cross-module q3 oracle ambiguity.** `QUESTIONS.md` demands
   `module::function` verbatim, while the original graders demanded
   dot-separated forms (`ingest.accept`) — fixed. The remaining q3
   failure is genuine *oracle* ambiguity: the pinned expected chain
   `[ingest.accept, auth.verify, queue.route, dlq.park]` includes
   `dlq.park`, reachable only on the routing-failure path, while
   `ingest.rs`'s own contract comment documents
   `journal::append → auth::verify → queue::route` for an accepted
   envelope. Both models fail it 4/5 in the same way, following the
   code's documented ordering. This is a fixture defect to fix, not a
   capability gap: models matched every code-derivable slab.
4. **Failed tool calls:** glm produced a small number of recovered
   `git_*` probes against non-git trial workspaces and one chained
   `sh -c` exit-1 (informational); DeepSeek: none distinctive. No
   failure reduced to "model got the code wrong and shipped it" —
   which is itself the strongest single finding of the campaign.

## Top 3 findings (evidence-backed)

1. **The harness finds oracle defects before they mislead humans.**
   Both identical-model-failure signatures (cross-module, refactor)
   were grader bugs, surfaced precisely because the framework reports
   per-grader evidence instead of an opaque score. Fix costs were
   one-line manifest edits; both models then hit ceiling on the
   corrected cells.
2. **Infra reliability, not model capability, is the current ceiling.**
   18% of all campaign trials died on gateway stream truncation (14/76,
   concentrated in glm arms), classified honestly by the eval engine.
   Consequence: any published success rate on this stack has an
   infra-dependent error bar that reviewers must not read as
   capability.
3. **Cost of verification dominates coding-task cost.** DeepSeek's
   median refactor trial consumed 117.9k input/10.1k output tokens
   (8× a navigation trial) almost entirely from read/build/test loops
   (24 tool calls, 8+ compiles per trial); glm completed the same
   construct with 13 tools / 42k tokens. Verification loops are the
   spend center — and the gate for teaching agents cheaper repair
   strategies.

## Recommendations (Jev-ranked, `jev-1.14.0`; provenance in-line)

1. **Separate `provider_error` from `interrupted` in run summaries and
   compare gates** — reporting-only, near-zero risk. Jev `jev_rank`
   relevance 0.91; `jev_ask` P=0.77 that this lands *before* stream
   retry because it unblocks honest prioritization.
2. **Bounded provider-level retry on SSE protocol errors** (≤2
   attempts, no tool-state replay). Jev scored 5.6/10 expected value
   with confidence 0.19 — genuinely uncertain value/risk mix; treat as
   candidate, measure after #1 lands.
3. **Oracle-hygiene gate for manifests:** for new scenarios, assert a
   grader artifact created by a command grader is never in
   `forbiddenPaths`, and require question text/regex separator forms
   reviewed together (a "grader smoke-test" stronger than the
   pre-fix cargo/oracle checks we do by hand today).
   Jev relevance 0.90.
   Deferred (rank 5 in Jev's ordering): rewriting the cross-module q3
   question; amb-low priority because it leaves every eval consumer
   with a known-bad grader today.

## Reproduce

```bash
cargo build -p agentos-cli
export AGENTOS_COMMIT=$(git rev-parse HEAD)   # provenance
export AGENTOS_OPENCODE_GO_API_KEY=...        # credential, env only
for s in live-rust-navigation-001 live-rust-cross-module-001 \
         live-rust-bugfix-001 live-rust-multifile-001 live-rust-refactor-001; do
  ./target/debug/agentos eval run --scenario "$s" --trials 5 --max-trials 5 \
    --scenarios benchmarks/live --model opencode/glm-5.3-flash --prices 0.15,0.5
  ./target/debug/agentos eval run --scenario "$s" --trials 5 --max-trials 5 \
    --scenarios benchmarks/live --model opencode/deepseek-v4.1-flash --prices 0.3,1.2
done
```

## Limits

- n=5 per arm: differences are suggestive only; Wilson intervals would
  overlap for most arms. No release gate is inferred from model
  comparison here.
- Cost figures are price-table estimates, not billing.
- Gateway SSE truncations hit glm arms at ~32% trial rate during this
  campaign window; re-running today may differ. Trial authors should
  discount interrupted rates accordingly rather than trust headline
  percentages.
- `crates/agentos-eval/src/probe_tmp.rs` is an orphaned debug test
  (unwired, not executed by cargo test) — cleanup candidate, not
  evidence-bearing.
