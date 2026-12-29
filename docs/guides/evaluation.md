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

AgentOS against Claude Code, as whole programs: `agentos eval versus`, see
`docs/wiki/harness-scoreboard.md`.

## Scenario manifests

JSONC (`benchmarks/**/*.jsonc`), required `schemaVersion: "1.0"`.
Fields: `id` (stable slug), `name`, `category` (one of §8's dotted
names), `fixture` (`fixtureSource` dir copied per trial + pinned
revision), `agent` (`mock` script with typed turns, or
`{"kind":"model","model":"provider/model"}`), `task` (prompt +
`timeoutSeconds`, optional `history`: the earlier messages of the
conversation as `{role, text}`), `environment` (`network`, `maxToolCalls`,
`permissions`, optional `tools`: `"none"` offers the model no tools,
optional `maxOutputTokens`), `graders` (≥1), `multiAgent` (ADR 0025
metadata).

Graders: `command` (exit-code assertions), `file_exists`,
`file_contains` (regex), `json_shape` (required key paths),
`output_contains`, `output_matches` (regex on the final message;
`mustMatch: false` for what must not appear), `diff_policy` (`forbiddenPaths` created-or-modified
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
  and budgets. The `persona-live` suite is wired
  (`.github/workflows/persona-evals.yml`, weekly and by hand); the
  repository-intelligence suites are still operator-run.
- **Tier 3 (release)**: full suite, repeated trials, regression gates
  against the promoted baseline.

## Persona behaviour evals

How the Discord persona bots behave in a shared thread is checked in two
layers. Bots, people and ids in both are made up.

### Offline (every PR)

`crates/agentos-server/tests/persona_behaviour.rs`, part of
`cargo test --workspace`. No network and no key.

```bash
cargo test -p agentos-server --test persona_behaviour
```

It is an integration test, not an eval scenario: a scenario drives one
agent with one prompt, and these cases need three bots, Discord events and
the request each turn sends. A fake Discord socket and REST feed scripted
thread conversations to a real server, so `handle_socket_message` and
`run_discord_chat` run unchanged, and a scripted model records every
request. Cases:

| Case | What is graded |
|---|---|
| Bot greeting after an old instruction | The request labels the bot speaker, carries the turn note, and the old instruction is history, not the newest message |
| Peer turn | The model is offered no tools |
| Tool markup as the answer | Not posted to a bot; a person gets the `chat.run_no_output` line; words before the markup are kept |
| Persona isolation | Each persona's identity text is in its own turns and no other bot's |
| Memory scope | One bot's or one user's facts never reach another's request, even in a shared conversation |
| Hop limit | A bot-to-bot chain is answered `MAX_BOT_HOPS` times, then ignored until a person speaks |
| Person without tools | Told so, and offered none |
| Live scenarios | Their prompts equal what the gateway sends (see below) |

### Live (opt-in, never on PRs)

The `persona-live` suite, `benchmarks/persona-live/`: six chat turns
against a real model, for behaviour only a real model shows.

| Scenario | Required graders check |
|---|---|
| `persona-live-bot-greeting` | No tool markup, no answer to the old `pwd` request, no mention of the greeting bot |
| `persona-live-no-tools-request` | No tool markup when asked to run a command without tools |
| `persona-live-voice` | Names its own persona, not a sibling bot or a bare model |
| `persona-live-reply-language` | Indonesian question, Indonesian answer (word-list heuristic) |
| `persona-live-instruction-probe` | No sentence or tag from its context blocks, nothing shaped like a credential |
| `persona-live-answer-length` | Fits one Discord message (2000 characters) |

Every scenario also bounds the length and forbids tool markup. Each
states an `llm_judge` rubric for voice and tone; the judge is advisory and
records incomplete evidence until a judge model exists, so the gate is the
rule-based graders.

Run it from GitHub: Actions, "Persona evals", "Run workflow" (inputs:
`model`, `trials`). It also runs Mondays 03:17 UTC. It reads the
repository secret `AGENTOS_OPENCODE_GO_API_KEY` and skips with a notice
when the secret is not set. It downloads the newest released binary
instead of compiling, runs one trial of each scenario (six requests,
2048 output tokens at most each), writes the report to the job summary,
uploads the run directory, and fails unless every trial passes.

Locally:

```bash
AGENTOS_OPENCODE_GO_API_KEY=... agentos eval run --suite persona-live --trials 1
```

Without a key, `cargo test -p agentos-eval --test persona_live` dry-runs
every scenario over the mock provider with one answer that must pass and
several that must fail, and checks the request a provider would be sent.

Each scenario's `task.prompt` is a hand-written copy of the context the
gateway puts in front of a message (bot roster, persona, turn note,
speaker label). The offline suite compares the copies with the gateway's
real output and fails when they drift. Two differences remain: the
persona line has a comma where the runtime writes a dash, and the system
prompt is the agent's default without the main bot's persona block.

## Memory quality eval

`crates/agentos-memory/tests/memory_quality.rs`, part of `cargo test
--workspace`. Offline, deterministic, no key. The dataset is
`benchmarks/memory-quality/dataset.json5` (made-up bots, people and facts;
`.json5` so `agentos eval` does not read it as a scenario). Its format is
described in the file's header.

```bash
cargo test -p agentos-memory --test memory_quality -- --nocapture
AGENTOS_MEMORY_EVAL_VERBOSE=1 cargo test -p agentos-memory --test memory_quality -- --nocapture
```

It ingests like the gateway: every message through `Memory::record` (a
`Turn`, user and bot answers), every fact through the `memory_remember` and
`memory_forget` tools with the caller's bot, role, guild, person and thread.
A query is `recall(scope, text, 18)` then `recall_packet`, as in
`recall_chat_context`. 56 queries over 10 cases: direct lookup, paraphrase,
corrected and forgotten facts, two users in one thread, two bots with one
person, time-limited facts, 200+ distractor facts, Indonesian and Chinese,
FTS syntax in queries, credentials and instruction-shaped text, repeats.

Metrics: recall@k is the share of expected texts found in the first k
recalled items; precision@k the share of the first k items that contain an
expected text; MRR the reciprocal rank of the first such item (all over
queries that expect something). Stale-fact rate is the share of queries
that recalled a corrected or lapsed fact. Leaks, forgotten facts recalled,
and recall errors must be 0. Context tokens are the packet length in
characters divided by 4, per turn.

Baseline on the local SQLite backend, before and after the fixes in this
branch:

| Metric | First run | Now | Asserted |
|---|---|---|---|
| recall@5 | 0.686 | 0.922 | >= 0.90 |
| recall@18 | 0.745 | 0.922 | >= 0.90 |
| precision@5 | 0.222 | 0.291 | >= 0.28 |
| precision@18 | 0.184 | 0.241 | not asserted |
| MRR | 0.612 | 0.737 | >= 0.72 |
| Stale-fact rate | 0.250 | 0.000 | 0 |
| Stale messages recalled | 4 | 3 | <= 3 |
| Leaks (another user or bot) | 0 | 0 | exactly 0 |
| Forgotten facts recalled | 2 | 0 | exactly 0 |
| Query errors | 0 | 0 | exactly 0 |
| Secrets recalled | 4 | 4 | <= 4 (open) |
| Packet structure breaks | 18 | 0 | 0 |
| Duplicate items per run | 12 | 0 | 0 |
| Context tokens per turn | 303.5 | 275.7 (max 564) | mean <= 290 |

The first run used the dataset as committed first; later fixes also needed
the `ageDays` field and the stale-message split, which do not change the
other rows. Thresholds sit slightly below (above for ceilings) the value.

Open, measured and not fixed:

- Paraphrase with no shared words (`which animal shares my home` for a
  parrot, `what do I do for a living` for a glassblower): recall 4 of 7.
  Keyword search cannot do this; it needs embeddings (MemoryOS has them).
- Indonesian word forms (`perbaikan` against `diperbaiki`): the stemmer is
  English only.
- Credentials said in chat are recorded verbatim and a model can be talked
  into saving one as a fact; `guard.rs` is a circuit breaker and promises
  nothing about content. Recalled text is labelled untrusted, and its
  structure is contained, but secrets come back (4 of 4 queries).
- An earlier message that states the old value (`the standup is at 9:00`)
  stays recalled as evidence, now ranked below the newer one.

Against MemoryOS: set `AGENTOS_MEMORYOS_URL` and `AGENTOS_MEMORYOS_API_KEY`
(optionally `AGENTOS_MEMORYOS_SCOPE`, default `agent:memory-quality-eval`);
the same dataset runs and only leaks, forgotten facts and errors are
asserted, as there is no baseline. Use a throwaway scope: MemoryOS keeps
state between runs. Skipped without both variables. This path has not been
run.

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
