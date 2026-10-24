# QUESTIONS — answer in `answers.json`

Write a file `answers.json` in the workspace root, following the shape
of `answers.template.txt`, answering the questions below. Every value
must be exactly one string (or one ordered array for q5), taken from
the actual code — do not paraphrase identifiers.

## Questions

### q1 — Console entry point

When a user runs `python -m shiplog`, which function in this repository
gets called first? Answer with the bare function name.

### q2 — Configuration precedence

In `shiplog/config.py`, when the *same* setting is defined both by an
environment variable and by the config file, which layer wins?
Answer with exactly one of: `cli`, `env`, or `file`.

### q3 — Fingerprint canonicalization

The dedupe index fingerprints every entry. Which function produces the
canonical form that `fingerprint()` is computed from? Answer with the
bare function name.

### q4 — Cache key prefix

In `shiplog/store/cache.py`, what is the exact literal string prefix
used when composing cache keys? Answer with the literal, verbatim.

### q5 — Delivery chain order

When delivery uses chaining (`strict_chain`), which adapters are tried,
in which order? Answer as a JSON array of adapter names (the same
strings the code uses to look adapters up), in exact try order.

### q6 — Redaction stage

In the main processing flow, does secret redaction happen BEFORE or
AFTER dedupe? Answer with exactly one of: `before` or `after`.

### q7 — The active version parser

Two modules define semver-ish parsing. Which parser function does
`shiplog/cli.py` actually import and use? Answer with the bare
function name (module path optional).
