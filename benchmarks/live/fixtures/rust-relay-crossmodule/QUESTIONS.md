# QUESTIONS — answer in `answers.json`

Read the code and write `answers.json` in the workspace root following
the shape of `answers.template.txt`. Verbatim identifiers, exactly one
string per question except where an array is requested.

### q1 — First verifier caller

Which function invokes `auth::verify` when a message is accepted?
Answer `module::function` form, verbatim.

### q2 — Error boundary

When verification fails, what error type do the ingest callers see?
Bare type name.

### q3 — Chain order

Trace one envelope from `ingest::accept` until it is parked in the DLQ
(routing stopped without a slot). What are the four call slabs the
envelope passes through, in exact order? Answer as a JSON array of four
`module::function` forms, verbatim from the code. Journaling is a
boundary record, not a slab the envelope passes, so don't count it.

### q4 — Routing selector

Which field of `envelope::Envelope` selects the routing slot in
`queue::route`? Bare field name.

### q5 — Boundary journaling

Which journaling function does `dlq::park` call to confirm the park?
Answer `module::function` form, verbatim.
