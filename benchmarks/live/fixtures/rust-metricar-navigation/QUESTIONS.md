# QUESTIONS — answer in `answers.json`

Read the code and write `answers.json` in the workspace root following
the shape of `answers.template.txt`. Exactly one string per question,
verbatim identifiers from the code; do not paraphrase.

### q1 — Binary entry point

`metricar` is built as a binary crate. Which function of this crate
gets called when the binary starts? Bare name.

### q2 — Config layer precedence

When the same config key is defined both by an environment variable
and by the file layer, which layer wins? One of: `cli`, `env`, `file`.

### q3 — Bucket normalizer

Which function maps a raw sample to the canonical name the
aggregator's buckets are keyed on? Bare name.

### q4 — Namespace anchor

What is the exact literal string that `DEFAULT_NAMESPACE` holds in
`src/registry.rs`? The literal, verbatim.

### q5 — Export ordering levels

The text exposition contract sorts on two levels. What is the field
name of each level, in order? Answer as a JSON array of the two
field names exactly as they appear in the exporter code.

### q6 — Pipeline stage

In the canonical pipeline, does label normalization happen BEFORE or
AFTER aggregation? One of: `before`, `after`.

### q7 — The wired pipeline

Two pipeline modules define a `run` with the same signature. Which
module's `run` does the binary actually call? Answer `pipeline` or
`legacy_pipeline` (module name only).
