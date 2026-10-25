# Landing Page Planning — Requirements

> Functional and non-functional requirements for the AgentOS landing
> site. Derives from §Goals, §Target Audience, §Sitemap, §Page
> Sections, §Content Requirements, and §Milestones in
> [`PLAN-STRUCTURE.md`](PLAN-STRUCTURE.md); section ownership notes in
> §Goals, §Sitemap, §Page Sections, and §Tech Stack remain with their
> owning `PLAN-*.md` docs. Every requirement here is a proposal until
> the M0 cross-doc review passes. Nothing in this document changes the
> AgentOS runtime or `agent-studio/`.

Requirement IDs are stable (`FR-n`, `NFR-n`); amend by adding rows, not
by rewriting meaning. Priorities: **MUST** = blocks the milestone gate,
**SHOULD** = do it unless a recorded decision says otherwise.

## Scope and Sources

This document covers the landing site's required behavior and quality
bar — what the site must do and how well it must do it. It does not
pick the stack (that is `PLAN-TECH.md`), fix the final sitemap
(`PLAN-SITEMAP.md`), or own the copy checklist (`PLAN-CONTENT.md`).

| Source in `PLAN-STRUCTURE.md` | Requirements derived here |
|---|---|
| §Goals | FR-1, FR-6; NFR-3; non-goals section |
| §Target Audience | FR-2, FR-5; NFR-3 |
| §Sitemap | FR-1, FR-7 |
| §Page Sections | FR-2 |
| §Content Requirements | FR-3, FR-4, FR-5, FR-8; NFR-3, NFR-4, NFR-6, NFR-8 |
| §Milestones | Acceptance and verification section |

Audience the requirements are written against (from §Target Audience,
which owns personas and jobs-to-be-done): Rust developers embedding
agents, platform/engineering leads evaluating security and reliability,
autonomous-team operators, and open-source contributors. The explicit
anti-audience — no-code users and managed-SaaS shoppers — is treated in
Non-goals and constraints, not served by features.

## Functional Requirements

### FR-1 — Routes and navigation (MUST)

- The site serves the nine-route tree proposed in §Sitemap: `/`,
  `/quickstart`, `/architecture`, `/capabilities`, `/autonomous-teams`,
  `/docs`, `/examples`, `/roadmap`, `/about` — plus the shared-shell
  404. Final tree and nav ordering are owned by `PLAN-SITEMAP.md`.
- Every subpage is reachable in ≤1 click from the top nav on desktop
  and mobile.
- The home page summarizes each subpage in one section, and every page
  ends in a CTA (no dead ends; FR-6).
- Long-form content from `docs/` is linked, not duplicated: marketing
  pages link to the canonical repo doc as single source of truth.

Acceptance check: route list resolves in a static build; crawl shows no
orphan routes beyond the tree.

### FR-2 — Home page section inventory (MUST)

- The home page renders, in reading order, the eight sections of
  §Page Sections: hero, proof strip, three ways to run it, design
  properties, autonomous teams, evidence strip, roadmap & gaps, final
  CTA + footer.
- This planning round proposes one amendment for the M0 cross-doc
  review: a **FAQ section** between roadmap & gaps and the final CTA.
  Rationale: the §Target Audience evaluators and contributors ask
  repeatable questions (license, provider neutrality, what is *not*
  shipped); answering them on-page removes a docs-hop from the primary
  conversion path. If the review rejects the amendment, the FAQ content
  folds into the roadmap & gaps section instead of shipping as its own
  block.
- Each section is self-contained — it must survive being screenshotted
  alone with its meaning intact (§Page Sections rule).
- At most one decorative band per page; sections are content-first.

Acceptance check: section inventory diffed against §Page Sections;
FAQ amendment recorded as accepted or folded.

### FR-3 — Claim traceability (MUST)

- Every factual claim on any page carries a source link: repo doc, ADR,
  eval report, milestone-table row, or README section.
- Unlinkable claims are deleted in review, not softened (§Content
  Requirements). Reviewers treat an unsupported claim as a bug.
- Status claims use the README milestone vocabulary ("core complete",
  "done", named deferrals) — never stronger than the source.

Acceptance check: M3 honest-gap audit finds zero unsupported claims
(two independent reviewers).

### FR-4 — Code and command samples (MUST)

- All code and command samples are copy-pasteable and match the repo:
  drawn from the README quickstart, `examples/basic-agent`,
  `examples/custom-tool`, or `agent-studio` setup.
- Every sample is verified by actually running the flow before it
  ships: CLI examples against a real provider config; the SDK example
  against `examples/basic-agent`; server examples against a local
  `agentos serve`.
- Samples state their prerequisites inline (toolchain, env var, config
  file) rather than assuming them.

Acceptance check: M2 content checklist records a run log per sample.

### FR-5 — Evidence links (MUST)

- Reliability, security, and evaluation claims link to the canonical
  artifacts: `docs/reliability/runbook.md`,
  `docs/reliability/failure-modes.md`,
  `docs/reliability/retry-matrix.md`,
  `docs/security/threat-model.md`, and `docs/eval/*` reports.
- Each evidence link sits inside the section making the claim, with
  one-line honest framing (§Page Sections: "a section that cannot meet
  this rule is cut, not fudged").
- Known gaps are linked in the same breath as the feature they qualify
  (e.g. the shell-sandbox gap links `docs/security/threat-model.md`).

Acceptance check: link-check pass at M2; spot audit at M3.

### FR-6 — Calls to action (MUST)

- Primary CTA across the site is the quickstart path (`/quickstart`
  and the install commands); secondary CTA is the repository.
- Every page ends in a CTA (§Sitemap: no dead ends).
- CTAs name the concrete action ("Run the quickstart", "Read the
  source") — not vague marketing verbs.

Acceptance check: every route's last section contains a working
in-site link; verified in the M1 route crawl.

### FR-7 — Legal and metadata (MUST)

- Every page carries: MIT license link, repository link, and the
  version/ref the site was built from.
- No third-party trackers; no external font or asset downloads
  required for first paint (mirrors §Content Requirements legal/meta).

Acceptance check: footer inventory matches `content-plan.md` §Footer;
network log at M3 shows no third-party requests.

### FR-8 — Repo integration and build gates (MUST)

- Site tooling lives in its own directory (proposed `site/` or
  `landing/`; final name owned by `PLAN-TECH.md`) and must not enter
  the workspace crates.
- The repo's three dev gates (`cargo fmt --all --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace`) remain unaffected by the site.
- Static output only: the built site runs from any static file server;
  no server process is required at runtime.

Acceptance check: CI run after site introduction shows the three gates
green; `cargo build` untouched by the site directory.

## Non-Functional Requirements

### NFR-1 — Performance (MUST)

- Static output; JavaScript shipped only where a section needs it,
  with a target of near-zero JS on content pages (the §Tech Stack
  decision criteria put static output first for exactly this reason).
- Time-to-first-code-sample on the home page is fast enough that the
  hero and first code sample render without waiting on any
  below-the-fold section (no layout shift from lazy content).
- A Lighthouse-class performance check runs at M3; results recorded
  with the gate evidence, not used as a vanity score.

### NFR-2 — Accessibility (MUST)

- WCAG AA contrast minimums on all text and interactive states.
- Semantic landmarks (`header`, `nav`, `main`, `footer`), a skip link,
  and keyboard-reachable navigation and CTAs.
- Every image has alt text; every diagram/screenshot has a caption
  naming its source (§Content Requirements visual assets).
- Mirrors the Studio a11y pass standard, per §Content Requirements.

### NFR-3 — Tone and honesty (MUST)

- Plain technical prose, second person; no superlatives ("blazing",
  "revolutionary" and their kin are forbidden by §Content
  Requirements).
- Sentences state what the system does and link to proof.
- The honest-gap policy applies everywhere: a deferral (shell sandbox
  backends, Studio's deferred Knowledge/MCP/Eval HTTP surfaces) is
  stated in the same breath as the related feature, or the feature is
  not shown.
- No invented benchmarks, no fabricated user counts, no vaporware
  presented as shipped (§Goals honesty goal).

### NFR-4 — Reviewability (SHOULD)

- Copy is reviewable in PRs as text: content lives in
  markdown/markdown-adjacent source or is trivially diffable, so the
  M2 content review can be a normal code review.
- Section copy is split so one PR can touch one section without
  merge noise in the others.

### NFR-5 — Single source of truth (MUST)

- Where `docs/` already owns a topic, the site links to it and keeps
  at most a one-paragraph summary on-page (§Sitemap rule). Diverging
  copies of the same fact are treated as defects at review.

### NFR-6 — Privacy (MUST)

- No analytics that require consent banners; no third-party trackers
  (§Goals non-goals). If metrics are wanted beyond the §Goals
  measurable proxies, they must be first-party and banner-free, which
  currently means: they don't ship at launch.

### NFR-7 — Portability and hosting (MUST)

- The built site is a static artifact: deployable to any static host,
  cacheable, and runnable locally with a plain file server for review.
- No runtime dependency on `agentos serve` or Agent Studio; the site
  is presentation only (§Goals non-goals).

### NFR-8 — Language and i18n (SHOULD)

- English-only at launch. i18n hooks may exist in the markup but stay
  unpopulated (§Content Requirements accessibility & i18n).

## Non-Goals and Constraints

From §Goals, restated as requirements so they are enforceable at
review:

- **No paid conversion paths and no pricing pages.** (See the
  adjacent note: this planning round still carries a *factual*
  open-source "pricing" statement in `content-plan.md` §Pricing to
  preempt the "how much does it cost" question honestly — a
  statement of fact, not a conversion path. Flagged for the M0
  cross-doc review; if the reviewers read it as a conversion path,
  it folds into the FAQ instead.)
- **No server-side user accounts** on the site.
- **No analytics requiring consent banners** (NFR-6).
- **The site does not replace or proxy `agentos serve` or Agent
  Studio** — it presents and links to them.
- **No orphan routes** beyond the §Sitemap tree without a
  `PLAN-SITEMAP.md` amendment.

## Acceptance and Verification

Requirements map to milestone gates from §Milestones; a gate is
claimed passed only with recorded evidence, in the same standard as
the repo's own milestone table:

| Gate | Verified by | Requirements exercised |
|---|---|---|
| M0 planning pack complete | Cross-doc review: no contradiction sitemap ↔ sections ↔ content | FR-1, FR-2 (inventory + FAQ amendment), NFR-3 |
| M1 site skeleton | Static build green; all routes resolve; three repo gates green | FR-1, FR-6, FR-8; NFR-1, NFR-7 |
| M2 content complete | Content checklist fully checked; link-check + a11y pass clean | FR-3, FR-4, FR-5, FR-7; NFR-2, NFR-5, NFR-6 |
| M3 polish & review | Two independent reviewers sign off; zero fabricated-claim findings | FR-3, FR-5; NFR-1, NFR-2, NFR-3 |
| M4 launch | Live URL reachable; baseline metrics recorded for §Goals | FR-6, FR-7 |

Measurement note from §Goals: targets are set only where a baseline
measurement method exists; baselines are recorded before launch (M4).

## Open Questions

1. Final stack choice (A/B/C in §Tech Stack) — owned by
   `PLAN-TECH.md`; NFR-1 and NFR-4 hold under any of the three.
2. Site directory name (`site/` vs `landing/`) — owned by
   `PLAN-TECH.md`; FR-8 holds under either.
3. FAQ amendment to the home section inventory (FR-2) — needs an
   explicit M0 cross-doc accept/reject decision.
4. Baseline measurement method for the §Goals measurable proxies
   (quickstart start rate, docs outbound CTR, time-to-first-code-
   sample) before any target numbers are set in `PLAN-GOALS.md`.
