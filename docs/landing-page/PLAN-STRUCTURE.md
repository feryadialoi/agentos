# Landing Page Planning — Document Structure

> The skeleton every planning document under `docs/landing-page/` derives
> from. It fixes the section list, the sitemap, the section inventory,
> the tech-stack options, the content requirements, and the milestone
> plan — so parallel planning docs stay consistent and merge cleanly.
> Decisions recorded here are proposals until their owning doc confirms
> them; nothing here changes the AgentOS runtime or `agent-studio/`.

Planning docs live in `docs/landing-page/` (this directory), one
concern per file:

| File | Owns | Derives from |
|---|---|---|
| `PLAN-STRUCTURE.md` | this skeleton; file naming; cross-references | — |
| `PLAN-GOALS.md` | goals, non-goals, success metrics | §Goals |
| `PLAN-AUDIENCE.md` | personas, jobs-to-be-done, anti-audience | §Target Audience |
| `PLAN-SITEMAP.md` | final URL tree, nav, redirects | §Sitemap |
| `PLAN-SECTIONS.md` | per-page section inventory + wireframe notes | §Page Sections |
| `PLAN-TECH.md` | chosen stack + rationale | §Tech Stack |
| `PLAN-CONTENT.md` | per-page copy requirements, evidence rules | §Content Requirements |
| `PLAN-MILESTONES.md` | dated milestone plan, gates, ownership | §Milestones |

## Goals

What the landing site must achieve (refined and quantified in
`PLAN-GOALS.md`):

- **Primary goal** — convert a technically literate visitor into an
  action within one session: run the quickstart (`cargo install
  --path crates/agentos-cli` or clone + build), embed the SDK, or open
  the repo.
- **Secondary goals** — communicate that AgentOS is a Rust-native,
  independent implementation (no Node/Python core); surface the
  differentiators (permission-separated design, durable sessions,
  streaming-first events, autonomous team workflows, Agent Studio);
  channel contributors to good first issues.
- **Honesty goal** — every claim on the site must trace to an artifact
  in the repo (README, `docs/eval/*`, ADRs, milestone table). No
  invented benchmarks, no fabricated user counts, no vaporware
  features presented as shipped.
- **Measurable proxies** — quickstart start rate, docs outbound
  click-through, time-to-first-code-sample, GitHub stars/forks delta
  over the campaign window. Baselines recorded before launch; targets
  set in `PLAN-GOALS.md` only if a baseline measurement method exists.
- **Non-goals** — paid conversion paths (no pricing), server-side user
  accounts, analytics requiring consent banners, replacing `agentos
  serve` or Agent Studio (the site is presentation only, like Studio).

## Target Audience

Personas the site must speak to (expanded with jobs-to-be-done in
`PLAN-AUDIENCE.md`):

1. **Rust developer embedding agents** — wants the SDK story in the
   first screenful; judges by the `Agent::builder()` code sample and
   the layering diagram; hostile to marketing fluff.
2. **Platform / engineering lead evaluating** — cares about security
   posture (threat model, sandbox gaps stated honestly), reliability
   evidence (v0.5 runbook, failure-mode map), and eval results; will
   click through to `docs/security/threat-model.md`.
3. **Autonomous-team operator** — arrived for v0.10/v0.11; wants the
   workflow/team story: worktree isolation, gates, approvals, Agent
   Studio UI; needs the server-mode quickstart path.
4. **Open-source contributor** — wants build/test gates, ADR culture,
   and where to start; judges the site by whether the repo reality
   matches the claims.
5. **Anti-audience (explicitly not the target)** — no-code users,
   buyers shopping a managed SaaS, competitors' feature-checklist
   tourists. The site does not dress AgentOS up for them and does not
   hide gaps to retain them.

## Sitemap

Candidate URL tree (final tree + nav ordering owned by
`PLAN-SITEMAP.md`; each entry is one route, max two levels):

```text
/                       Home — hero, proof, capabilities, code, roadmap, CTA
/quickstart             Install + first run (CLI, SDK, serve) — mirrors README
/architecture           The system at a glance: layering, loop, server mode
/capabilities           Feature inventory per release, linked to evidence
/autonomous-teams       v0.10/v0.11 story: teams, worktrees, gates, Studio
/docs                   Hub page — deep links into existing repo docs
/examples               Curated pointers to examples/ + agent-studio tour
/roadmap                Milestone table + honest gaps (from plans/*)
/about                  Project story, ADR culture, contributing entry point
```

Rules:

- Every subpage must be reachable in ≤1 click from the top nav, and
  the home page must summarize each subpage in one section (no orphan
  pages, no dead ends — every page ends in a CTA).
- Do not duplicate long-form content from `docs/` on marketing pages;
  link to the canonical repo doc instead (single source of truth).
- 404, and any future page, inherits the same shell; no orphan routes
  beyond this tree without a `PLAN-SITEMAP.md` amendment.

## Page Sections

Home page section inventory (detailed wireframes and per-subpage
sections owned by `PLAN-SECTIONS.md`; order is the proposed reading
order):

1. **Hero** — one-sentence value proposition ("Rust-native coding
   agent SDK and runtime"), primary CTA (quickstart), secondary CTA
   (source). No product screenshots that don't exist yet.
2. **Proof strip** — status snapshot from the README milestone table
   (phases complete through v0.11) + language facts (Rust-only core).
3. **Three ways to run it** — SDK / CLI / Server Mode, one card each,
   each with a 5–10 line real code or command sample from the README.
4. **Design properties** — streaming-first, permission-separated,
   durable sessions, workspace containment, context budgeting; each
   links to its ADR or `docs/architecture/overview.md` section.
5. **Autonomous teams** — v0.10/v0.11: declarative teams, isolated
   parallel worktrees, evidence-backed gates, Agent Studio; only real
   artifacts (React Flow graph screenshot only if actually captured).
6. **Evidence strip** — eval + reliability pointers (`docs/eval/*`,
   failure-mode map, threat model) with one-line honest framing.
7. **Roadmap & gaps** — current milestone state plus named deferrals;
   links to `plans/roadmap.md`.
8. **Final CTA + footer** — quickstart repeat, repo, license (MIT),
   docs hub, contributing.

Rules:

- Sections are content-first; at most one decorative band per page.
- Every quantitative claim sits inside a section that links its
  evidence; a section that cannot meet this rule is cut, not fudged.
- Each section must survive being screenshotted alone (self-contained
  meaning), so section ownership in `PLAN-SECTIONS.md` stays unambiguous.

## Tech Stack

Options (final choice + rationale owned by `PLAN-TECH.md`; the site
must remain presentation-only regardless of choice):

| Option | Summary | Pros | Cons |
|---|---|---|---|
| **A. Astro (static)** | Content-first SSG, islands only where needed | Ships tiny JS; MD/MDX native for copy; markdown review flow | New toolchain in repo; code-sample components hand-rolled |
| **B. Next.js static export** | Same family as `agent-studio/` (Next 16 + TS + Tailwind v4) | One shared stack/config style across frontend work; team already fluent; easy reuse of Studio's typed-client patterns | Heavier runtime for a mostly-static site; framework churn risk (Studio hit Next 16 quirks) |
| **C. Plain HTML/CSS (+ minimal JS)** | Zero build toolchain | Zero dependency churn; trivially reviewable; fastest CI | Manual partials/duplication; syntax highlighting and graphs by hand |

Decision criteria, in order: (1) static output, no server required at
runtime; (2) reviewability of copy in PRs; (3) time-to-first-working
page; (4) shared toolchain fluency with `agent-studio/`. Any choice
must keep the repo's three dev gates (fmt, clippy, tests) unaffected —
site tooling lives in its own directory (proposed `site/` or
`landing/`, decided in `PLAN-TECH.md`) and must not enter the
workspace crates.

## Content Requirements

Per-page and global requirements (checklist version owned by
`PLAN-CONTENT.md`):

- **Traceability** — each factual claim carries a source link
  (repo doc, ADR, eval report, milestone row). Unlinkable claims are
  deleted in review, not softened.
- **Code and commands** — must be copy-pasteable and match the repo:
  drawn from the README quickstart, `examples/`, or `agent-studio`
  setup; every sample is verified by actually running the flow (CLI
  example against a real provider config; SDK example via
  `examples/basic-agent`).
- **Honest-gap policy** — documented deferrals (e.g. shell sandbox
  backends gap, Studio's deferred Knowledge/MCP/Eval HTTP surfaces)
  are stated in the same breath as the feature, or the feature is not
  shown. No screenshot/mock may imply a capability the repo lacks.
- **Tone** — plain technical prose, second person, no superlatives
  ("blazing", "revolutionary" forbidden); sentences state what the
  system does and link to proof.
- **Visual assets** — only assets captured from the running product
  (CLI session, Agent Studio pages, architecture diagrams recreated
  from `docs/architecture/overview.md`); every image has alt text and
  a caption naming the source.
- **Accessibility & i18n** — semantic landmarks, keyboard-reachable
  nav, contrast ≥ WCAG AA (mirrors the Studio a11y pass standard);
  English-only at launch, i18n hooks allowed but unpopulated.
- **Legal/meta** — MIT license link, repo link, version/ref for the
  site build, no third-party trackers or external fonts required.

## Milestones

Sequenced plan (dates and owners fixed in `PLAN-MILESTONES.md`; each
milestone ends in a gate — do not start the next while a gate fails):

| # | Milestone | Deliverables | Gate |
|---|---|---|---|
| M0 | Planning pack complete | All eight `PLAN-*.md` docs filled: goals quantified, personas, final sitemap, section inventory with wireframe notes, stack decision with rationale, content checklist, dated milestones | Cross-doc review: no contradiction between sitemap ↔ sections ↔ content; every acceptance criterion in each doc met |
| M1 | Site skeleton | Chosen stack scaffolded in its own directory; home page shell with all eight sections present as placeholders; nav + footer; deploys locally | Static build green; all routes resolve; no repo build/test regressions |
| M2 | Content complete | Real copy per `PLAN-CONTENT.md`; code samples verified by execution; evidence links resolve; visual assets captured | Content checklist fully checked; link-check + a11y pass clean |
| M3 | Polish & review | Responsive pass, Lighthouse-class perf check, honest-gap audit against README/ADRs, copy review | Two independent reviewers sign off; zero fabricated-claim findings |
| M4 | Launch | Site published (static hosting), redirect/404 checks, baseline metrics recorded for §Goals | Live URL reachable; post-launch metric collection scheduled |

Dependency rule: M2 content may be drafted in parallel with M1
skeleton, but no milestone is marked done before its gate, and no gate
may be claimed as passed without recorded evidence (build log, review
notes, checklist) — same standard as the repo's own milestone table.
