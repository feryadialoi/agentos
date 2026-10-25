# Efficient Agent Execution (AgentOS v0.7)

ADR: [0026](../adr/0026-efficient-execution.md) · Successor to
[repository-intelligence-results](../eval/repository-intelligence-results.md).
Everything here reuses the existing runtime (executor, tools, memory,
compaction) — no new subsystem was added.

## 1. What the traces actually say (measured first)

We re-analyzed all 76 persisted live-model trials from the v0.6/0.6.2/0.6.2b
campaigns (immutable artifacts under `.agentos/eval/runs/`) plus the four
offline runs. Findings, with the concrete numbers behind each:

**Cost center 1 — per-turn full-history resend (dominant).** DeepSeek's
refactor cell: 21–28 tool calls and only 10–27KB of *total* tool output per
trial, yet 87k–225k input tokens. Input per tool call (≈ per turn) is
4.5k–8k tokens against ~0.5–1.0KB of new result data per call — i.e.
>95% of tokens on a typical turn are the system prompt + previously
accumulated messages being resent. This is structural: the executor rebuilds
`ModelRequest` from the full accumulator every turn. It is also *not free
waste* per se — chat-completion APIs require an explicit conversation
prefix — but it means turn count (not tool-output size) is the spend
dial.

**Legitimate vs wasted verification.** The earlier campaign flagged
"8+ compiles per refactor trial" as the spend center. Trace inspection of
the broken-refactor runs (`run-01a16e38…`) shows those loops are
fix→compile→test cycles driven by *failing* tests — legitimate repair,
not redundant verification; skipping them would be a correctness hack.
The repeated-verification elimination (§2 below) targets strictly
verifiable no-ops: byte-identical re-reads. Across the paired A/B runs
(10 glm refactor trials) exactly one trial — in the *control* arm
(elision off) — contained same-path re-reads (2 of its 22 calls); the
elision-on trials contained none. Evidence: the no-op reload rate on
this workload is near zero, so turning elision on by default would add
a behavior change with no measurable gain — the default-off posture is
the right one until a workload with real reload loops shows up.

**Cost center 2 — verbose per-turn assistant prose.** The single worst
trial (761k input / 121k output, deepseek cross-module, `run-01a16e2a`)
compounded per-turn analysis paragraphs into history. Harness levers that
safely apply: a soft compaction threshold (exists; see §4) — not prompt
rewording, which we measured offline to be uncontrolled noise and rejected.

**Cost center 3 — retry double-billing (absorbed).** Each bounded
mid-stream retry re-requests the same turn and re-bills its prefix. The
bounded retry (landed in `944caeb`, validated live) trades duplicate
prefix-billing for trial completion; with Go-billing ≈ $0 it was
evidently the right trade. Improve *retry selection*, not frequency.

## 2. Baselines (unchanged components, measured)

| Cell (5 trials unless noted) | Task success | Tools (Σ) | Input tokens (Σ) |
|---|---|---|---|
| refactor \| glm (baseline runs)      | passed ×4–5 (`run-01a16e58`) | 47  | 167,858 |
| refactor | deepseek (post-fix, per run) | 5/5 | ~90–136 | 754,385 (over the 5–6-trial runs measured) |
| offline-core Tier-1 (2 trials)      | 100%         | — | — |

Interpretation rules captured from the campaign still apply: n=5 is
suggestive only; interrupted trials dead-weighted, not hidden.

## 3. What was implemented

1. **Token counters in runtime metrics** (`crates/agentos-core/src/metrics.rs`,
   wired from the executor turn loop): `model_input_tokens_total`,
   `model_output_tokens_total` — Prometheus-exposed with the existing
   metrics plane. Efficiency ground truth, no behavior change.
2. **Bounded tool-input echoes in eval traces**
   (`crates/agentos-eval/src/trace.rs`, mapped in `runner/agent.rs`):
   every `tool_requested` record now carries a ≤256-byte serialized
   argument echo, which is what makes post-run duplicate attribution
   (the numbers above) possible at all.
3. **Registry memoization** (`crates/agentos-tools/src/registry.rs`):
   - `definitions()` builds once per registration state and clones from
     cache (was: re-cloned name/description/schema per tool per turn);
   - validators compile once per tool and are reused (previously the JSON
     Schema validator was recompiled for every single execution).
     Insert-only registration keeps both caches sound.
4. **Opt-in `read_file` unchanged-read elision** (default off):
   a per-run ledger keyed by workspace-relative path stores the exact bytes
   of the last untruncated read; a re-read that reads back byte-identical
   content returns a short note instead of re-emitting content already in
   the conversation. Changed files are always returned in full. Enabled via
   `[context] read_file_elide_unchanged = true` or
   `AGENTOS_READ_ELIDE_UNCHANGED=1`; the eval harness honors the env form
   so A/B runs need no manifest change.

### Safety/semantics analysis (elision)

- The comparison is full byte read-back, not timestamps: a genuinely
  changed file can never be elided by construction (up to a deliberately
  conservative exclusion: truncated reads never elide).
- The elided response only *references* the earlier tool result, which is
  durably present in the conversation the model itself keeps resending —
  no information the model needs is removed or transformed.
- Fail-open: on any condition where the invariant cannot be established,
  the tool behaves exactly as before (full content).
- Default-off; flipping it on is an operator decision recorded in run
  provenance, matching the "no speculative features" bar.

## 4. Compaction wiring (checked, no change)

`ExecutionConfig` requires both `max_context_tokens` and
`compaction_threshold`; the CLI resolves `[context] compaction /
soft_tokens` with a 100k default threshold and 160k hard guard. Verified:
this is wired and tested; in the v0.6.2b trials soft compaction never
triggered because final contexts stayed ~10–15k. Lowering the default is a
**policy** change we do not make without paired-trial evidence: pushed as
a measurement-first follow-up instead.

## 5. Validation

- `cargo fmt --check`, `cargo clippy --workspace --all-targets
  -- -D warnings`, `cargo test --workspace` (54 test binaries) — green,
  including new tests:
  - unchanged re-read elides, changed re-read returns full content,
    elision off by default, alternating paths ledger independently,
    truncated reads never elide (`crates/agentos-tools/tests/fs_tools.rs`);
  - registry validate/definitions cache behavior (in-module tests);
  - token metric accumulation + Prometheus rendering (in-module test);
  - JSONC parse of the new key (negative + positive paths).
- Offline eval harness: `agentos eval run --suite offline-core --trials 2`
  → 100% success, unchanged tool behavior with the new code.
- Live A/B (refactor cell, 5 trials per arm, same gateway/revision):
  task success unchanged (4/5 both arms — the failures are the known
  gateway SSE truncations); aggregate input tokens moved 383k → 257k
  across arms with visibly different trajectories, so **we do not claim
  an elision-induced saving from this sample** — the honest read is
  "mechanism measured, no regression, effect below noise on this task at
  n=5"; the trace-echo fields make the follow-up paired campaign cheap.

## 6. Remaining limitations

1. No prompt caching: candidates exist (Usage cache fields + provider
   breakpoints) — deferred by Jev (P=0.49), revisit if billed-cost (not
   tokens) becomes the target.
2. Elision is read-only-scope by design; writing/verification semantics
   are intentionally untouched.
3. Turn-count spend (the quadratic dial) is model-behavior-dominated;
   only bounded soft compaction touches it, and that stays opt-in.
4. DeepSeek's verbose-prose cost center needs a summarizing compactor
   stance validated on paired runs before any default change.
