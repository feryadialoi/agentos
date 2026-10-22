# AgentOS TUI Design System (v0.4)

A restrained, professional visual language built on semantic tokens. No
widget reaches for hardcoded colors: everything renders through
`Theme` lookups so themes stay consistent and swappable.

## Principles

1. **Hierarchy first** — the conversation is the show. Chrome (header,
   status bar) is quiet; focus (cursor, selected rows, modals) is loud.
2. **Semantic, not decorative** — color communicates state or emphasis;
   never background ambience.
3. **Motion is optional** — a single spinner glyph + elapsed timer; no
   glow, gradients, or per-frame color animation. `animations: false`
   freezes the spinner.
4. **Accessible contrast by construction** — light and high-contrast
   themes are full peers; truecolor degrades gracefully.

## Tokens

| Token | Role |
|---|---|
| `background` | base app background (transcript area) |
| `surface` | composer + modals |
| `surface_elevated` | modal borders, picker rows (hover-level) |
| `foreground` | primary text |
| `foreground_muted` | timestamps, hints, secondary info |
| `primary` | brand + interactive accents (headers, spinner) |
| `secondary` | user-message identity + labels |
| `accent` | highlights: selection cursor, match spans, progress |
| `success` / `warning` / `error` | tool outcome, risk, failures |
| `border` / `border_focused` | region and modal frames |
| `selection` | selected rows, visual selection |
| `code_background` | fenced code blocks and inline code |

## Themes

- `agentos-dark` (default): near-black base `#0f1116`, deep surface
  `#161922`, primary electric indigo `#8b9cff`, accent mint `#6fe6a4`.
  Restrained coolness with an unmistakable identity — deliberately *not*
  borrowed from any existing coding agent.
- `agentos-light`: paper `#f7f8fb` base, ink `#1c2130`; indigo primary,
  same semantic mapping with AA-contrast choices.
- `high-contrast`: pure black/white scaffold, amplified success/warn/error
  (`#00ff87`, `#ffd75f`, `#ff5f5f`), all borders full-strength.

### Color-depth fallback

Detection order: `COLORTERM` (truecolor) → terminal
terminfo/`TERM` heuristic (256) → 16 ANSI names. Every theme stores both
its true palette and ANSI-approximations for each token, so a basic
terminal still renders *coherently* (borders may lose hue nuance, never
contrast). State is additionally redundantly encoded in glyphs
(✓/✗/◌/▸) so color-only info never carries critical meaning.

## Typography: the glyph system

Monospace-only. Typeranks:

- `▸` selected/active, `•` bullet, `—` absent value
- `✓` success, `✗` failure, `◌` in-flight, `◇` unknown/pending
- box drawing (`─│┌┐└┘├┤╭╮╰╯`) for modal frames; region separators use
  *empty space + a single muted row* rather than frames wherever width
  allows (narrow terminals get true frames instead).
- spinner frames `⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏` (braille; frozen when animations off)

Spacing rhythm: 1 blank line between transcript messages, 1 inside
regions; regions separated by 0 lines (borders/rows do the work).
Modal interiors pad one column each side.

## Emphasis ranks

| Rank | Style |
|---|---|
| normal | `foreground` |
| detail | `foreground_muted` |
| label | `secondary`, uppercase glyph row (e.g. `USER`) |
| interactive | `primary` (model spec, session id, nicknames) |
| focus | `accent` on `surface_elevated`, bold |
| danger | `error`, bold; `warning` when risk class is merely mutating |

## Code blocks and diffs

- `code_background` bar, `border`-colored left rail (2 cols), filename
  shown in `foreground_muted` above the block when the fence carries one.
- Syntax highlighting: deterministic, theme-aware micro-tokenizer
  (keywords by language, strings, comments, numbers, punctuation). This
  is intentional restraint: full grammar highlighting (syntect) is
  future work and must not block stream responsiveness.
- Diffs: added lines prefixed `+` in `success`, removed `-` in `error`,
  hunks `@@` in `secondary`, file headers in `foreground_muted`.

## Layout tokens (responsive breakpoints)

| Width | Layout |
|---|---|
| ≥100 cols | header (workspace+session), status bar with branch |
| <100 | compact header; composer hint minimal |
| <80 | frames collapse; narrow stream mode; picker modals expand to full screen |

Minimum service floor: everything degrades before 40×10; below that the
UI keeps functioning (1-line header, no status bar).

## Composer visual grammar

- 2-row frame: border with an embedded label (`prompt`); gutter column
  (`›` for user input lines, blank for continuation lines).
- Suggestion popup floats above, `surface` background, `accent`-marked
  match region, `foreground_muted` descriptions.
- While a run is active the border turns `primary` and the hint row
  becomes `Cancel: Ctrl+C`.

## Modal grammar

Centered, max 80% of terminal, titled border (`─ Title ─`), footer hint
row in `foreground_muted` (`Enter select · Esc close`). Selected row:
`selection` background + `▸`. Filtering matches mark matched characters
with `accent`. Group headers in `secondary` bold.
