# Preview — completion

How Orbi presents `ExecutionCompleted`. Summary first, next action second,
facts separated from interpretation.

---

**Orbi**

Done — the run completed.

**Run** — `run-01J9D7QQ`
**Summary** — 4/4 checklist steps finished. `clippy` and `fmt` clean, unit
tests green, changelog drafted at `docs/changelog-v0.12.md`.

**Tail (verbatim)** — `warning: unused variable: sort_key in adapter/cache.rs:88`

**What's next** — the checklist suggests opening the release PR. I'll surface
the approval request when the workflow reaches it.

Two notes, clearly marked:
- **Fact:** the changelog file exists with 3 sections.
- **Assumption:** I read the checklist linter output as advisory, not gating —
  correct me if it should block.
