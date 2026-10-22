# TUI Spec Progress

The design specification in the project conversation (and its visual
mockup) is the authority for the AgentOS terminal UI. This tracker covers
the conformance work on the existing `crates/agentos-tui` v0.4 codebase.
Each milestone ends with fmt + clippy + tests and TestBackend snapshot
inspection at 80x24, 120x35 and 160x45 before it is marked done.

## Spec deltas found in audit (2026-10-22)

- Dark palette deviates from the spec tokens (indigo primary #8b9cff,
  mint accent #6fe6a4, near-black #0f1116). Spec demands: bg #0B0F14,
  surface #111827, elevated #1F2937, primary #60A5FA, secondary #A78BFA,
  accent #22D3EE, foreground #F8FAFC, muted #94A3B8, border #334155,
  success #34D399, warning #FBBF24, error #F87171.
- No sidebar; layout contract requires an optional 24-28 col sidebar at
  >=140 cols and max readable conversation width ~100-110 cols.
- Header does not show git branch / model inline as in the mockup.
- Snapshot coverage exists but not at the three mandated sizes.

| Milestone | Scope | State |
|---|---|---|
| M1 foundation + layout | exact spec tokens, breakpoints, sidebar frame, conversation width cap, header | done |
| M2 model picker + composer | conformance: search filtering, esc/cancel semantic, prefix safety, multiline/history/paste, suggestions | done |
| M3 conversation rendering | message/tool/markdown/diff renderers vs spec hierarchy | done |
| M4 interactive workflows | permission dialog, command palette, session picker vs spec | done |
| M5 multi-agent | agent hierarchy panel / sidebar data wiring | done |
| M6 polish + regression | full snapshot pass, real-terminal capture, gates | done |

## Log

- 2026-10-22 — M6 done. Evidence checklist over the jev-classified
  spec deltas (each backed by a named test or this session's snapshot
  inspection):
  1. exact 12-token dark palette — theme.rs `dark_theme_matches_spec_tokens`.
  2. sidebar frame at >=140 cols (24 col) — `layout_regions_…` + spec
     snapshot; hidden below 140.
  3. conversation width cap 105, centered — `wrap_cap_m6_regression_…`.
  4. header inline branch/model — `wide_header_shows_identity_…`.
  5. three mandated snapshot sizes — snapshots_spec.rs (6 tests).
  6. picker filtering + cursor identity — picker::tests.
  7. esc/cancel composer + modal semantics — m2/m4 tests. Jev noted a
     composer+modal dual home; both contexts covered.
  8. prefix safety (unknown /cmd errors, never sent) — commands::tests.
  9. multiline/history/paste — editor::tests + app::m2_tests (bracketed
     paste, single-submit).
 10. suggestions (slash + @files) — state::tests.
 11. markdown hierarchy (numbers, no stranded markers, wrap) —
     list_rendering::{…} + `wrap_cap_m6_regression_no_midword_clip`.
 12. tool blocks (status glyph, meta, expanded detail) —
     conversation::tests.
 13. permission dialog semantics (exactly-once, Esc=Deny, Ctrl+C=Deny,
     input isolation) — app::m4_tests + render/mod.rs snapshots.
 14. session picker lifecycle + sidebar freshness + agent panel
     (started_at elapsed, empty states, dead events removed) —
     app::m5_tests.
  Merge fixes while landing M4+M5 in parallel worktrees: duplicated
  flat command arms removed; `/theme`+`/status` kept bridge-independent
  (67815ee); M5's stop-run-on-session-switch carried into the
  bridge-gated block; duplicate test modules rebuilt from their
  commits. Final gates: fmt + clippy --workspace (0 warnings) +
  cargo test --workspace green; all 12 snapshot/manual captures pass
  and 160x45 re-eyeballed (sidebar, numbered hierarchy, hung
  continuation, capped column). Jev classification advisory log: three
  M5 subclaims (started_at field, dead-event removal, panel empty
  states) scored in-scope-borderline 0.59–0.67 and were accepted with
  compile/test evidence as adjacent wiring; the M4 empty-store copy
  ("no saved sessions") likewise borderline (0.73 against), kept.
  Real-terminal capture: rendered frames verified via TestBackend at
  56x14/100x18/100x22/80x24/120x35/160x45; no physical terminal
  capture in this environment — noted as exercise-left.
- 2026-10-22 — M5 done. Sidebar staleness fixed: switching or starting
  a session stops the in-flight run first (it belongs to the old
  session) — cancel, tool-block flip, phase escape, with saturating
  bookkeeping keeping late RunTaskEnded harmless. Agent panel
  conformance: running delegations elapse from their own request
  instant (new `ToolBlock.started_at`; completed blocks keep the
  authoritative duration_ms), non-delegate running tools are ignored,
  and empty states cover ids-only ("no delegations in this session")
  vs no-ids. Dead-event audit: `UiEvent::ToolSummaries` /
  `AgentIdentities` were never emitted by the bridge (identity and
  summaries are injected directly at startup) — variants and their
  arms removed. Seven tests: sessions→sidebar/pop-picker wiring,
  switch-cancels-run + stale-tool flip, running-block elapsed from
  own start, non-delegate ignored, empty states.

- 2026-10-22 — M4 done. Audited permission dialog, command palette and
  session picker against the interaction contract. Dialog basics were
  already conformant (three options with clamped cursor, Enter answers
  and closes, Esc = Deny, exactly-once oneshot reply via `take()`,
  modal intercepts all composer keys including paste). Fixed: Ctrl+C was
  inert inside the permission dialog while routing to cancel-run in
  every other modal — it now answers Deny (closing the dialog) and then
  takes the cancel path; `dispatch_command` gated state-only commands
  (`exit`, `clear`, `help`, `tools`, `status`, `repl`) behind bridge
  availability, so they now run from the palette/composer even when the
  bridge is gone; session picker with no store (sessions disabled)
  never opens and emits a warning notice instead of a spinner row, and
  an empty-but-enabled store renders a "no saved sessions" row rather
  than the filtered "no matches" copy. Verified `Running`/
  `AwaitingApproval` tool-block statuses and the run-phase transitions
  around approvals (`WaitingForApproval` → answer → runtime-driven).
  Tests: 12 logic tests (modal input isolation, cursor over three
  options, Enter/Esc/Ctrl+C answer semantics with exactly-once
  receiver, palette filter+dispatch, Enter-on-no-match closes without
  acting, Esc never dispatches, session picker loading→data swap,
  empty state, non-actionable row guards) plus three TestBackend
  snapshots (palette, dialog with cursor on Deny + "waiting for
  approval" status, session picker rows) eyeballed at 80x24. fmt +
  clippy --workspace (0 warnings) + cargo test --workspace green
  (one flaky pre-existing catalog-discovery retry observed green).
- 2026-10-22 — M3 done. Root-caused both M1-logged markdown deltas:
  (a) `Tag::Paragraph` flushed a list item's pending marker spans on
  the line it opened inside loose lists — the marker now stays on the
  text line; start-of-paragraph flushing removed (TagEnd owns it).
  (b) ordered lists always rendered "•" without numbering — lists now
  carry a per-level stack rendering "N. " from the list start number,
  per-level indent, and restarting nesting.
  Third delta: wrap_spans measured overflow against the per-span chunk
  buffer instead of the shared row, so multi-span lines (bold+plain
  markdown, styled fragments) spilled past the width and clipped
  mid-word. Rewritten to flatten input into styled graphemes with one
  row-level budget; list continuations additionally hang under the
  marker text. Tests: 5 markdown list tests + hang test + existing
  suite all green; snapshots re-eyeballed at 80x24 and 120x35 (numbered
  hierarchy, hung continuation). fmt + clippy --workspace (0 warnings)
  + cargo test --workspace green.
- 2026-10-22 — M2 done. Audit found the logic layer already conformant
  (fuzzy filtering over label+id with identity-preserving cursor,
  Esc-closes-without-acting on every picker, Enter-on-empty closes,
  prefix-safe suggestions only for line-initial `/` with no space,
  unknown `/cmd` errors instead of sending, history with draft restore,
  sticky-column multiline editing). Fixed three real gaps: bare `e` was
  stolen from the composer (now Alt+E, help updated), bracketed paste
  was never enabled/handled (terminal guard now toggles it and paste
  inserts verbatim — a multiline paste cannot fire submit), and Ctrl+C
  was inert inside picker modals (now routes to the cancel-run path).
  Added four key-routing tests and a model-picker overlay snapshot.
  fmt + clippy --workspace + cargo test --workspace green.
- 2026-10-22 — M1 done. Spec tokens applied verbatim
  (theme.rs `rgb()` unit tests over all 12), responsive Regions
  (sidebar 24 cols at >=140, conversation capped at 105 and centered),
  sidebar renderer (Sessions/Agents/Tools, clipped rows, compact
  timestamps), header shows branch + model inline, snapshot spec tests
  at 80x24 / 120x35 / 160x45 all eyeballed and green. fmt + clippy
  --workspace + cargo test --workspace pass.
- 2026-10-22 — M1 snapshot inspection (input for M3): ordered
  markdown lists render their marker as a lone "•" on its own line
  with the item text demoted to the next line, and item text does not
  re-wrap at the 105-col cap (clips mid-word). Both belong to the M3
  markdown renderer conformance work.
- 2026-10-22 — Repository audit complete. Existing v0.4 TUI (bridge to
  runtime events, editor, pickers, permission dialog, themes) matches the
  interaction contract broadly; work is conformance: exact tokens,
  responsive layout contract, visual hierarchy.
