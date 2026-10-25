# Landing Page Planning — Content Plan

> Section-by-section copy outline for the AgentOS landing site home
> page. Derives from §Page Sections and §Content Requirements in
> [`PLAN-STRUCTURE.md`](PLAN-STRUCTURE.md); wireframe/layout notes live
> in `design-outline.md`, requirements in `requirements.md` (FR-2, FR-3,
> FR-4, FR-6). Headings below use the generic content slots (hero,
> features, social proof, pricing, FAQ, CTA, footer) and map each to
> the §Page Sections inventory it covers — so this doc stays mergeable
> with the other `PLAN-*.md` docs. Nothing here changes the AgentOS
> runtime or `agent-studio/`.

Rules applying to every section (from §Content Requirements):

- **Traceability:** every factual claim carries a source link; an
  unlinkable claim is deleted in review, not softened (FR-3).
- **Code samples:** copy-pasteable, drawn from the README, `examples/`,
  or `agent-studio` setup, verified by actually running the flow (FR-4).
- **Honest-gap policy:** a documented deferral is stated in the same
  breath as the feature it qualifies, or the feature is not shown.
- **Tone:** plain technical prose, second person, no superlatives.
- **Self-containment:** every section survives being screenshotted
  alone, with its evidence links visible.

## Hero

*§Page Sections item 1.*

- **Purpose:** one screenful to tell a Rust developer what this is and
  hand them the first command.
- **H1:** `Rust-native coding agent SDK and runtime` (§Page Sections
  value proposition, README's own words).
- **Sub-proposition (1–2 sentences):** embed autonomous coding agents
  in your application via the SDK, run them from the terminal with the
  CLI, or operate them through the HTTP server — an independent
  implementation with no Node.js or Python in the core.
- **Primary CTA:** `Run the quickstart` → `/quickstart`.
- **Secondary CTA:** `Read the source` → repository.
- **Evidence anchor:** README intro + architecture overview link
  (`docs/architecture/overview.md`) as the hero's claim source line.
- **Honesty note:** no product screenshots that don't exist yet; no
  superlatives; the independence claim links the README statement it
  paraphrases.

## Features

*Covers §Page Sections items 2–5: proof strip (status facts), three
ways to run it, design properties, autonomous teams. These are the
differentiators §Goals lists: permission-separated design, durable
sessions, streaming-first events, autonomous team workflows, Agent
Studio.*

### Features — status facts (proof strip)

- **Purpose:** status snapshot, in the README's vocabulary — no
  invented numbers.
- **Cells (4):**
  1. `Phases 0–6 — done` → README milestone table.
  2. `v0.6–v0.11 — shipped through v0.11` with "core complete" wording
     for v0.10/v0.11 → README milestone table + `plans/progress.md`.
  3. `Rust-only core` — runtime, orchestration, tools, providers, SDK,
     CLI all Rust; no Node.js or Python in the core → README intro.
  4. `MIT licensed` → `LICENSE`.
- **Honesty note:** v0.10/v0.11 say "core complete" and link their
  deferral lists (`plans/v0.10-autonomous-team.md`,
  `plans/v0.11-agent-studio.md`) — README vocabulary exactly; no user
  counts, no invented benchmarks.

### Features — three ways to run it

- **Purpose:** answer "how do I actually run this" in one screen, with
  real commands and code, one card per mode.
- **Card 1 — SDK:**
  - Copy: embed an agent in any Rust application; register providers
    explicitly, route by prefix, stream events.
  - Sample: the `Agent::builder()` block from the README SDK section
    (5–10 lines, includes `.with_named_provider(...)` and
    `.model("ollama/qwen3-coder")`), annotated "from the README SDK
    section; verified against `examples/basic-agent`".
  - Link: `/quickstart#sdk`.
- **Card 2 — CLI:**
  - Copy: one prompt per invocation, non-interactive; continue work
    across invocations with `--session`.
  - Sample: `agentos run --model anthropic/claude-sonnet-4-5 "Explain this repository"` plus the
    `--session` continuation line, annotated with the
    `ANTHROPIC_API_KEY` prerequisite.
  - Link: `/quickstart#cli`.
- **Card 3 — Server mode:**
  - Copy: HTTP + SSE control surface; executions are server-owned —
    they queue under bounded limits, survive client disconnects, and
    persist durably across restarts.
  - Sample: `agentos serve --port 4096 --api-key $SECRET` + the
    `/health/ready` curl from the README server section.
  - Link: `docs/guides/server.md` (canonical long-form doc).
- **Honesty note per card:** prerequisites stated inline (stable
  toolchain; `ANTHROPIC_API_KEY` for the anthropic example; an API key
  for serve). Every sample verified by execution at M2 (FR-4), with a
  run log.

### Features — design properties

- **Purpose:** the five properties that differentiate the runtime,
  each with its evidence link in the same breath (FR-5).
- **Rows (title — one sentence — evidence link):**
  1. **Streaming first** — responses stream as typed events; dropping
     the stream cancels the underlying run →
     `docs/architecture/overview.md`.
  2. **Permission-separated by design** — tool execution is separate
     from policy and human approval; the default approval handler
     *denies* → `docs/architecture/overview.md` + ADRs 0004–0006.
  3. **Durable sessions** — SQLite-backed persistence behind a
     swappable `SessionStore`; persistence failures never corrupt a
     model-visible conversation → ADR 0007.
  4. **Context budgeting** — approximate token accounting fails the
     run fast instead of silently overflowing the context window →
     ADR 0008.
  5. **Workspace containment** — path traversal and symlink escapes
     rejected; atomic mutating writes →
     `docs/architecture/overview.md`.
- **Required honesty element:** a same-size **"Not a sandbox"** note:
  external processes run with host privileges; OS-sandbox backends are
  planned and documented as a gap → `docs/security/threat-model.md`.

### Features — autonomous teams

- **Purpose:** the v0.10/v0.11 story for team operators, with only
  real artifacts.
- **Lead sentence:** declarative teams, validated DAG plans, per-task
  isolated git worktrees, evidence-backed gates, deterministic
  supervision, durable approvals — layered on the same permission
  engine.
- **Body copy beats:**
  - declarative team config (JSONC) with per-agent
    model/isolation/permission grants;
  - validated plan: DAG + acceptance criteria before any agent runs;
  - per-task worktrees merged into an integration branch
    (conflict → bounded rework);
  - evidence-backed gates (shell + reviewer) and a deterministic
    supervisor with stall/deadline/rework budgets;
  - Agent Studio as the operating UI: Mission Control, live React
    Flow dependency graph over SSE, approval inbox.
- **Sample:** the `agentos team run/status/events/approve` CLI block
  from the README, annotated "same durable store, no server required";
  optionally the `/api/v1/workflows` curl trio.
- **Evidence links:** `docs/architecture/autonomous-team-workflows.md`,
  ADRs 0031–0034, `docs/eval/autonomous-team-results.md`.
- **Honesty note:** status = "core complete" with remaining deferrals
  itemized in `plans/v0.10-autonomous-team.md` / v0.11 plan; DAG and
  Studio imagery only if actually captured (see `design-outline.md`
  §Visual Assets).

## Social proof

*Covers §Page Sections item 6: evidence strip — the honest substitute
for testimonials. §Target Audience says this audience is "hostile to
marketing fluff"; fabricated quotes or user counts are forbidden, so
social proof here means verifiable, linked evidence.*

- **Purpose:** show where the numbers and failure claims live, with
  one-line honest framing.
- **Entries (two-column pointer list):**
  - Eval: `docs/eval/final-report.md` — v0.6 eval engineering: engine,
    graders, quality vector, regression gates, CI tiers.
  - Eval: `docs/eval/autonomous-team-results.md` — v0.10 team vs
    single-agent baseline, 2-arm design.
  - Eval: `docs/eval/repo-intel-results.md` — v0.6.2 repository
    intelligence campaign, 20-trial live design, failure taxonomy.
  - Reliability: `docs/reliability/runbook.md` — operational drills.
  - Reliability: `docs/reliability/failure-modes.md` — each scenario
    mapped to its proving test.
  - Reliability: `docs/reliability/retry-matrix.md` — defined retry
    and idempotency behavior.
  - Security: `docs/security/threat-model.md` — local vs remote
    deployment posture, single-token authority, sandbox gaps.
  - Process: ADRs 0001–0034 — every architectural decision recorded
    and reviewable.
- **Framing line (honest, template):** "linked, not summarized: each
  report states what was tested and what was not."
- **Honesty note:** no aggregated scores, no cherry-picked numbers, no
  invented quotes or star counts on the page itself — the strip links
  reports that own their numbers.

## Pricing

*No pricing section exists in §Page Sections, and §Goals lists "no
pricing" (no paid conversion paths) as a non-goal. This subsection
resolves that tension: the site answers "what does it cost?" as a
factual statement, not a conversion path.*

- **Purpose:** preempt the "how much does it cost" question honestly,
  without inventing a pricing page.
- **Copy (one paragraph, on-page near FAQ or as its first question):**
  AgentOS is free and open source under the MIT license. There are no
  paid tiers and no managed service. You bring your own model provider
  and pay that provider's API cost — or run fully local with an
  OpenAI-compatible local server (Ollama example in the README).
- **Links:** `LICENSE`, README configuration section (provider setup).
- **Honesty note:** this is a statement of fact, not a conversion
  path; if the M0 cross-doc review reads it as violating the §Goals
  non-goal, it folds into the FAQ answer (Q1/Q2 below) instead of
  shipping as its own block.

## FAQ

*Proposed amendment to §Page Sections (tracked as FR-2 in
`requirements.md`): an FAQ section between roadmap & gaps and the
final CTA — accepted or folded at the M0 cross-doc review.*

- **Purpose:** answer the repeatable questions of the §Target Audience
  without a docs-hop; static Q/A list with anchors.
- **Q1 — Is it free? What's the license?** MIT; no paid tiers, no
  managed service. → `LICENSE`.
- **Q2 — How much does it cost to run?** The runtime is free; you
  bring your own model provider and pay that provider's API cost. The
  ollama example runs fully local. → README providers/config section.
- **Q3 — Is this a fork or wrapper of an existing coding agent?** No —
  independent implementation; runtime, orchestration, tools,
  providers, SDK, CLI all Rust; no Node.js or Python core. → README
  intro.
- **Q4 — Which providers are supported?** Anthropic and any
  OpenAI-compatible endpoint (OpenAI, OpenRouter, Ollama, custom
  gateways), registered explicitly and routed by prefix. → README
  config section.
- **Q5 — Is the shell tool sandboxed?** No — external processes run
  with host privileges; OS-sandbox backends are planned and documented
  as a gap. → `docs/security/threat-model.md`.
- **Q6 — What's not shipped yet?** Named deferrals only (v0.10/v0.11
  deferral lists, Studio's deferred HTTP surfaces). →
  `plans/v0.10-autonomous-team.md`, `plans/v0.11-agent-studio.md`.
- **Q7 — Can I run a team without the server?** Yes — the `agentos
  team` CLI commands share the durable store, no server required. →
  README autonomous-teams CLI block.
- **Honesty note:** every answer links its source; a question whose
  answer cannot be sourced is dropped, not softened.

## Roadmap & gaps

*§Page Sections item 7.*

- **Purpose:** current state plus named deferrals, in README
  vocabulary.
- **Milestone state table:** mirrored from the README table (Phases
  0–6 and v0.6–v0.11 with done/core-complete wording), linking
  `plans/roadmap.md`.
- **Named deferrals (each links its source):**
  - OS-sandbox shell backends — planned, documented as a gap →
    `docs/security/threat-model.md`.
  - Studio's deferred Knowledge/MCP/Eval HTTP surfaces →
    `plans/v0.11-agent-studio.md`.
  - v0.10 remaining deferrals → `plans/v0.10-autonomous-team.md`.
  - OTLP export + CLI polish routed to Phase 6 successor work →
    README Phase 4 row.
- **Copy rule:** deferrals are stated in the same breath as the
  feature they qualify, never hidden in a footnote.

## CTA

*§Page Sections item 8 (final CTA). Last content block before the
footer; every page ends in a CTA (FR-6).*

- **Purpose:** repeat the primary conversion path after the page has
  made its case.
- **Headline:** `Run it in three commands`.
- **Body:** one sentence — clone or install the CLI, set one provider
  key, run your first prompt; full flow on the quickstart page.
- **Code block:** the quickstart command trio from the README
  (`cargo build --release`, `cargo install --path crates/agentos-cli`,
  first `agentos run` line) — same block as the hero, same source
  label, verified at M2.
- **CTA buttons:** `Run the quickstart` (primary, → `/quickstart`) and
  `Read the source` (secondary, → repository).
- **Honesty note:** the band may be the page's single decorative band;
  the command block inside it is real and copy-pasteable.

## Footer

*Shared shell; FR-7.*

- **Links:** repository (source + issues), MIT license (`LICENSE`),
  docs hub (`/docs` → repo `docs/`), quickstart, contributing entry
  point (§Target Audience contributor persona), roadmap, and the
  version/ref of the site build (FR-7).
- **Meta line:** built from `<ref>`; MIT licensed; no trackers.
- **Honesty note:** no social-proof counters, no newsletter capture,
  no consent banner (NFR-6).

## Per-Section Evidence Table

Consolidated traceability matrix (FR-3) for the M0 cross-doc review and
the M2 link-check:

| Section | Claim | Source |
|---|---|---|
| Hero | value proposition + independence | README intro |
| Hero | architecture pointer | `docs/architecture/overview.md` |
| Features (status facts) | Phases 0–6 done; v0.6–v0.11 shipped | README milestone table, `plans/progress.md` |
| Features (status facts) | core-complete wording v0.10/v0.11 | `plans/v0.10-autonomous-team.md`, `plans/v0.11-agent-studio.md` |
| Features (status facts) | Rust-only core; MIT | README intro, `LICENSE` |
| Features (three ways) | SDK sample | README SDK section, `examples/basic-agent` |
| Features (three ways) | CLI sample + prerequisites | README quickstart |
| Features (three ways) | server-owned executions | README server section, `docs/guides/server.md` |
| Features (properties) | five properties | `docs/architecture/overview.md`, ADRs 0004–0008 |
| Features (properties) | not-a-sandbox gap | `docs/security/threat-model.md` |
| Features (teams) | v0.10 story + deferrals | `docs/architecture/autonomous-team-workflows.md`, ADRs 0031–0034, `plans/v0.10-autonomous-team.md` |
| Features (teams) | Studio story + deferrals | `agent-studio/README.md`, `plans/v0.11-agent-studio.md` |
| Social proof | eval + reliability pointers | `docs/eval/*`, `docs/reliability/*`, `docs/security/threat-model.md` |
| Pricing | MIT, no paid tiers, BYO provider | `LICENSE`, README config section |
| Roadmap & gaps | milestone table | README table, `plans/roadmap.md` |
| FAQ | each answer | README, `LICENSE`, threat model, v0.10/v0.11 plans |
| CTA | command trio | README quickstart |
| Footer | license/repo/version | `LICENSE`, repo, FR-7 |

## Copy Review Checklist

Per-section gates for the M2 content review (from §Content
Requirements, restated as checkable items):

- [ ] every factual claim carries a working source link (FR-3)
- [ ] code/command samples verified by execution; run log recorded
- [ ] prerequisites stated inline on every sample
- [ ] no superlatives; plain technical prose, second person
- [ ] honest-gap policy applied: each deferral sits beside its feature
- [ ] each section survives being screenshotted alone
- [ ] status vocabulary matches the README ("done" vs "core complete")
- [ ] images (if any) have alt text + caption naming the source
- [ ] evidence table above fully resolved; link-check clean

## Open Questions

1. FAQ amendment (accept/reject at M0) — affects FR-2, §FAQ above, and
   the design-outline section order.
2. Where the Pricing factual statement lands on-page (own block vs
   FAQ-first question) — M0 cross-doc review against the §Goals
   non-goal.
3. Whether the status-facts strip carries per-phase counts or only the
   aggregate "Phases 0–6 done" cell — visual density call for M1.
4. Exact anchor slugs for `/quickstart#sdk` / `#cli` — owned by
   `PLAN-SITEMAP.md` / M1 implementation.
