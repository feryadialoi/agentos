# fmtkv

Renders ledger events to text lines. Standard library only.

## Rendering contract (STABLE — byte-for-byte)

Rendered lines, per kind:

| kind     | line template                          |
|----------|----------------------------------------|
| commit   | `* commit {sha} {title}`               |
| pull     | `+ pull #{n} {title} (@{author})`      |
| incident | `! incident {code}: {note}`            |
| meta     | `  meta {key} = {value}` (2 spaces)    |
| blank    | `` (empty line)                        |
| unknown  | `? {kind}`                             |

- A kind with missing fields required by its template renders the
  `? {kind}` fallback (lowercase kind name).
- The blank kind takes no fields.
- This exact byte output is the parser-facing promise; refactors must
  reproduce it for every input, not just the sample file
  (`rendered_*` fixtures pin samples only).

## Upcoming refactor

`src/render.rs` currently assembles every line ad-hoc inside a match.
The next milestone moves presentation into `src/style.rs`, exposing:

```rust
pub struct StyleSpec;
pub fn spec_for(kind: Kind) -> StyleSpec;
pub fn render_by_spec(entry: &Entry) -> String;
```

and `render::render` delegates to `render_by_spec` while the public
API and the byte contract stay exactly as pinned.
