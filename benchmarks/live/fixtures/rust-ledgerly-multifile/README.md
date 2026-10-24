# ledgerly

Command-line ledger of titled items with a text store. Standard
library only.

## Commands (current)

- `ledgerly add <title>` — append an item
- `ledgerly list` — print items
- `ledgerly done <id>` — mark done

## Undo contract (to be implemented, STABLE)

The next milestone adds an undo subsystem with this exact public
shape, referenced by `tests/test_undo.rs`:

```rust
pub mod undo; // located at src/undo.rs

pub struct undo::UndoStack; // bounded to 32 frames
pub struct undo::Frame { pub seq: u64, pub note: String }

pub fn undo::push_undo(stack: &mut UndoStack, note: String) -> u64;
pub fn undo::pop_undo(stack: &mut UndoStack) -> Option<Frame>;
```

Semantics:

- `push_undo` stamps frames with a monotonic seq starting at 1 and
  returns it;
- `pop_undo` removes the most recent frame (LIFO), `None` when empty;
- pushing beyond 32 frames evicts the OLDEST frame to keep capacity.

`note` is stored verbatim. `seq` never resets.
