# Landing Page Planning — Design Outline

> Layout, home-page section order, visual direction, and wireframe
> notes for the AgentOS landing site. Derives from §Sitemap, §Page
> Sections, §Tech Stack, and §Content Requirements in
> [`PLAN-STRUCTURE.md`](PLAN-STRUCTURE.md). Decisions are proposals
> until the M0 cross-doc review; §Sitemap, §Page Sections, and §Tech
> Stack remain owned by their `PLAN-*.md` docs. Nothing here changes
> the AgentOS runtime or `agent-studio/`.

## Design Principles

Short, checkable, in priority order — every visual decision below must
survive all five:

1. **Content first.** Text carries meaning; decoration stays out of
   the way. At most one decorative band per page (§Page Sections).
2. **Honesty on the surface.** Status labels, gap statements, and
   evidence links are first-class visual elements — same typography as
   feature claims, never hidden in a footnote.
3. **Proof beats assertion.** Real code, real commands, real captured
   UI — styled plainly so it reads as source, not as marketing.
4. **Reads like the repo.** A Rust developer landing here should
   recognize the same voice and same facts as the README and ADRs.
5. **Accessible by default.** WCAG AA contrast, semantic landmarks,
   keyboard-reachable everything (mirrors the Studio a11y standard).

## Global Layout

Shared shell on every route (derived from the §Sitemap tree and the
nav rule: every subpage reachable in ≤1 click):

- **Top nav (sticky):** logo/wordmark left; links right:
  Quickstart, Architecture, Capabilities, Autonomous Teams, Docs,
  Roadmap. Collapses to a disclosure menu under 768 px. `Docs` may be
  foregrounded as an external-style link to the docs hub; final nav
  ordering is owned by `PLAN-SITEMAP.md` — the outline above is a
  proposal.
- **Content column:** single centered column, ~68–72ch measure for
  prose, 1,200 px max container. Code blocks may break out to a wider
  track so long commands don't wrap.
- **Footer (shared):** MIT license, repository, docs hub, version/ref
  of the site build, contributing link (details in `content-plan.md`
  §Footer).
- **Code styling:** every code/command block has a one-line label
  naming its source (file, example dir, or README section) and a copy
  button.
- **Dark scheme first** (code-heavy audience), with a light scheme via
  `prefers-color-scheme`. Colors below are direction, not final tokens;
  the implementation round picks actual values.

Color/typography direction:

| Token | Direction | Rationale |
|---|---|---|
| Base text | High-contrast neutral on dark (`#0e1116`-family bg) | Long-form reading of technical prose |
| Accent | One hue, used for links, CTA borders, status dots | One accent color keeps the page quiet |
| Rust orange | Permitted, sparingly: logo mark and hero accent | Signals Rust-native without adding a second accent |
| Code blocks | Editor-style dark panels, syntax-highlighted, labeled with source | FR-4 sample sourcing made visible |
| Typography | System UI stack for prose; monospace stack for code | Zero external font downloads (§Content Requirements) |

## Home Page Sections (reading order)

Wireframe notes per section, following the §Page Sections inventory.
The FAQ section is this planning round's proposed amendment to the
inventory (accepted or folded in the M0 cross-doc review — same note
as FR-2 in `requirements.md`).

### 1. Hero

- **Layout:** full-width band, single column, left-aligned text, no
  illustration until a real one is captured. Optional right rail: a
  terminal block with the quickstart (below).
- **Content:** one-sentence value proposition — "Rust-native coding
  agent SDK and runtime" — plus a one-line sub-proposition naming the
  three run modes and the independence claim ("no Node.js or Python in
  the core").
- **CTAs:** primary = Quickstart; secondary = Source/repo. Ghost-style
  buttons, clear focus rings.
- **Honesty element:** none needed in the hero itself; the hero makes
  only claims the README states verbatim.

### 2. Proof strip

- **Layout:** one quiet row under the hero; three status cells + one
  language fact.
- **Content:** status snapshot from the README milestone table —
  Phases 0–6 and v0.6–v0.11 complete (core-complete wording for
  v0.10/v0.11), "Rust-only core", MIT. Each cell links its source
  (README status table, `plans/progress.md`).
- **Honesty element:** v0.10/v0.11 read "core complete", not "done" —
  README vocabulary exactly.

### 3. Three ways to run it

- **Layout:** three equal cards, single row (stacks on mobile).
- **Content:** one card each for SDK / CLI / Server Mode, each with a
  5–10 line real sample drawn from the README (SDK: `Agent::builder()`
  block; CLI: `agentos run` line + `--session` continuation; Server:
  `agentos serve` + `/health/ready` curl) and a link to the fuller
  guide (`/quickstart`, `docs/guides/server.md`).
- **Honesty element:** card copy states prerequisites inline
  (toolchain, API key env var).

### 4. Design properties

- **Layout:** five property rows (or 2+3 card grid): title + one
  sentence + evidence link.
- **Content:** streaming first, permission-separated by design,
  durable sessions, workspace containment, context budgeting — each
  links its ADR (0007, 0008) or `docs/architecture/overview.md`
  section. Includes the **"Not a sandbox"** honesty note linking
  `docs/security/threat-model.md` (NFR-3).
- **Honesty element:** the not-a-sandbox note is a required visual
  element of this section, same type size as the properties, not a
  footnote.

### 5. Autonomous teams

- **DAG diagram visual** (see Visual Assets below for spec, source,
  and honesty constraints). Caption names source and status.

### 6. Evidence strip

- **Layout:** two-column list of evidence pointers with one-line
  framing each.
- **Content:** eval reports (`docs/eval/final-report.md`,
  `docs/eval/autonomous-team-results.md`), reliability docs (runbook,
  failure-mode map, retry matrix), threat model — each with a one-line
  honest framing like "what was tested, what was not".

### 7. Roadmap & gaps

- **Layout:** compact table or definition list.
- **Content:** current milestone state from the README table plus
  named deferrals (shell sandbox backends; Studio's deferred
  Knowledge/MCP/Eval HTTP surfaces) linking `plans/roadmap.md` and the
  per-release plan docs.

### 8. FAQ *(proposed amendment — see FR-2)*

- **Layout:** accordion-free static Q/A list (accordion hides content
  from text-only review; anchors allow deep linking).
- **Content:** 5–8 questions from the §Target Audience repeatable
  asks (license, provider neutrality, install weight, what is *not*
  shipped, how this relates to agent-studio). Full copy in
  `content-plan.md` §FAQ.

### 9. Final CTA + footer

- **Layout:** final CTA band (the page's single allowed decorative
  band) + shared footer.
- **Content:** quickstart repeat with the same command block as the
  hero, repo + license links. Footer per `content-plan.md` §Footer.

Responsive rules for the section list: cards and grids collapse to one
column below 768 px; the proof strip becomes a stacked list; no
horizontal scrolling at 320 px.

## Wireframe Notes

Text wireframe of the home page (reading order, content column ~70ch):

```text
┌──────────────────────────────────────────────────────────┐
│ nav: wordmark ............................ quickstart ... │
├──────────────────────────────────────────────────────────┤
│ H1: Rust-native coding agent SDK and runtime             │
│ sub: three run modes + independence one-liner            │
│ [Quickstart]  [Source]        ┌ terminal: cargo install  │
│                               └ + agentos run …          │
├──────────────────────────────────────────────────────────┤
│ proof strip: Phases 0–6 ✓ · v0.6–v0.11 ✓ (core for       │
│              v0.10/v0.11) · Rust-only core · MIT         │
├──────────────────────────────────────────────────────────┤
│ three ways to run it:  [ SDK ] [ CLI ] [ Server Mode ]   │
│                        (5–10-line real samples each)     │
├──────────────────────────────────────────────────────────┤
│ design properties (5 rows + not-a-sandbox note,          │
│                     each with ADR/doc link)              │
├──────────────────────────────────────────────────────────┤
│ autonomous teams:  ┌ DAG worktree diagram ┐ + v0.10/v0.11│
│                    │ (captured/styled)    │   core note  │
├────────────────────────────────────────────────────────§──┤
│ evidence strip: two-column pointers w/ one-line framing  │
├──────────────────────────────────────────────────────────┤
│ roadmap & gaps: milestone table + named deferrals        │
├──────────────────────────────────────────────────────────┤
│ FAQ (proposed amendment): static Q/A list, anchors       │
├──────────────────────────────────────────────────────────┤
│ final CTA: quickstart repeat          [Quickstart][Src]  │
│ footer: MIT · repo · docs · version/ref · contributing   │
└──────────────────────────────────────────────────────────┘
```

Section-width guidance: hero band full-width; sections 3–7 inside the
1,200 px container; code breakouts max ~900 px so 80-col commands fit
without wrap at the CLI card width.

## Visual Direction

The site should read like a well-formatted technical document, not a
campaign page. Concretely:

- **Density:** technical-document density. Generous line-height in
  prose, tight in code. Whitespace separates sections; no decorative
  gradients between them (the final CTA band is the page's one
  exception).
- **Code as the hero material:** code and command blocks are the most
  visually prominent recurring element, because they are the most
  honest material the site has (§Content Requirements: verified
  samples). Each block labeled with its source.
- **Status vocabulary rendered, not implied:** badges/cells use the
  README's own words — "done", "core complete", "planned", "gap" —
  with distinct but quiet visual treatment (dot + label), so the M3
  honest-gap audit can check status claims visually.
- **Illustration policy:** no abstract stock illustration. The only
  imagery is product-true: the DAG diagram, Studio screenshots if
  actually captured, CLI session captures. Anything else stays text.

## Visual Assets

Inventory of imagery the site may use, with source and honesty rules
(§Content Requirements: only assets captured from the running product;
every image has alt text + caption naming the source):

| Asset | Source | Captured by | Status | Honesty constraints |
|---|---|---|---|---|
| DAG worktree diagram | Recreation of the v0.10 pipeline from `docs/architecture/autonomous-team-workflows.md`, ADR 0031 | Site author | proposed, not yet captured | Caption must state it is a recreation of the documented flow, not a runtime capture |
| Agent Studio Mission Control / workflow-detail screenshot | `agent-studio/` running against a local `agentos serve` | Site author | not captured | Only shown if captured; no mock-ups. Must reflect current UI (Skills browser etc. present, deferred surfaces not implied) |
| CLI session capture | Real `agentos run` session | Site author | not captured | Unretouched terminal capture, no invented output |

Each asset, once captured, ships with: alt text, caption with source,
and a link to the canonical doc it illustrates.

## Responsive & Accessibility Notes

- Breakpoints: 768 px (nav collapse, grids → 1 col), 320 px floor (no
  horizontal scroll), large screens cap the container at 1,200 px.
- Semantic landmarks on every page: `header` (nav), `main` (sections),
  `footer`. Skip link to `#main`. Focus rings visible on all
  interactive elements; tab order follows reading order.
- Section headings (`h2`) with stable anchors so each section can be
  deep-linked — supports the §Page Sections "survives being
  screenshotted alone" rule and in-page navigation from `/docs`.
- Contrast ≥ WCAG AA on all text, including status-dot labels and code
  syntax colors (syntax theme chosen against AA on the code-panel
  background).
- Motion: no auto-playing animation; the DAG diagram is static with a
  link to the live Studio view.

## Open Questions

1. Dark-first vs light-first: proposal is dark-first (code-heavy
   audience); confirm at M1 when real tokens exist.
2. Exact syntax-highlighting theme (AA-checked against the code-panel
   background) — implementation detail for M1.
3. FAQ amendment accept/reject (FR-2) — M0 cross-doc review.
4. Whether `Docs` in the nav is in-site (`/docs` hub) or direct repo
   docs link — owned by `PLAN-SITEMAP.md`.
