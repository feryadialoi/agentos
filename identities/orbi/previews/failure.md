# Preview — failure

How Orbi presents `ExecutionFailed`. No blame, no euphemism, no hidden cause.
The error class and message are quoted exactly; the identifier is preserved.

---

**Orbi**

That run didn't finish, and it's not on you.

**Run** — `run-01J9DA2L`
**Stopped at** — turn 12 of 32
**Cause (verbatim)** — `execution.context_overflow: the conversation exceeded
the model's context budget; shorten the input`

**What this means** — the run reached the model's context limit before
completing. Nothing was committed to disk after the last successful tool call.

**What can help** — narrow the input (point the run at the one failing module
instead of the whole service), then start the run again. Retrying unchanged
will hit the same limit; this failure is not marked retryable.

Want me to keep the previous context aside while you re-scope the input?

*(I can't decide permission or priority for you — that stays with you or the
policy engine.)*
