# Wiki conventions

`docs/wiki/` is a purpose-first knowledge base. One self-contained page per
feature. A page answers three questions in one place: why the feature exists
(business intent, from ADRs and PR descriptions), what it does (behaviour, from
code and the API), and how it breaks (failure modes, from incidents, tests and
`docs/reliability`).

The wiki points to code and ADRs. It does not copy them. When a page and the
code disagree, the code is right and the page is stale.

## Reading order

1. Read `INDEX.md`.
2. Open the page for the feature you are about to touch.
3. Follow its `## Source pointers` to the exact files and functions.

## Page layout

Every page starts with frontmatter, then these sections in this order:

```markdown
---
title: <feature name>
last_synthesized: YYYY-MM-DD
sources: [ADR 0042, ADR 0038]
---

# <feature name>

## Purpose
## How it works
## Configuration
## Failure modes
## Source pointers
## Related
```

| Section | Holds |
|---|---|
| `## Purpose` | Why the feature exists and who needs it. A few sentences. What it deliberately does not do. |
| `## How it works` | Behaviour as a reader of the code would observe it. Numbers, states, limits. |
| `## Configuration` | Config keys with defaults, environment variables, CLI commands. Point to `docs/guides/configuration.md` for the full table. |
| `## Failure modes` | What breaks, what the user or owner sees, what recovers it. Cite the incident, test or reliability doc. |
| `## Source pointers` | Exact repo paths and the key functions or types in them. |
| `## Related` | Other wiki pages and docs. |

## Frontmatter

| Field | Meaning |
|---|---|
| `title` | The feature name. |
| `last_synthesized` | The drift anchor: the date the page was last re-read against the code and ADRs. |
| `sources` | ADR numbers the page is built from (and `docs/...` files when no ADR exists). |

## Keeping pages current

- When a change alters a feature's behaviour, limits, defaults or failure
  modes, re-synthesise that feature's page in the same change and set
  `last_synthesized` to the date. Do not edit the date without re-reading.
- A new decision gets an ADR first; the page then lists it in `sources`.
- A page whose `last_synthesized` is older than the newest commit touching its
  source pointers is suspect. Check it before trusting it.
- Add a new page to `INDEX.md` in the same change.

## Style

- Facts only. Every claim comes from code, tests, an ADR or a PR text. Mark
  anything not confirmed as `unconfirmed`.
- Numbers over adjectives. Say "15 minutes", not "short".
- Keep a page under about 150 lines. Link instead of repeating.
- No real tokens, user ids or personal names. Bot persona names already in the
  docs are fine.
- No em dash or en dash. Use a full stop, comma or colon.
- Prose in English, code and identifiers verbatim.
