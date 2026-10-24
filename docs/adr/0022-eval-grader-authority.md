# ADR 0022 — Grader authority: deterministic first, LLM judge advisory

(Jev-assessed: 0.82)

## Context

Subjective judgments must not masquerade as objective correctness, and
an LLM judge must never be able to rescue a failing deterministic test
(that is how benchmark gaming starts).

## Decision

- `Grader` trait: composable, versioned, evidence-producing. Families:
  - **deterministic** — `file_exists`, `file_contains` (regex),
    `json_shape`, `output_contains` (agent final text), `diff_policy`
    (forbidden paths / max changed files);
  - **test-based** — `command`: execute a manifest-declared command in
    the trial workspace, assert exit code (+ captured stdout tail as
    evidence). This covers compile/test/behavioral suites.
  - **structural** — via deterministic primitives above (forbidden
    dependency check = grep graders over the diff of files changed),
    and syntax-aware checks when a real need arrives.
  - **llm_judge** — advisory; carries its rubric + judge model + prompt
    version in the result; only usable in scenario categories that have
    no deterministic authority for the facet being judged; can never
    flip a failed required grader to pass.
- Graders run **after** the run completes, in the trial workspace,
  with the scenario's own limits (timeout, network policy) applying to
  command graders.
- Malformed grader output or grader crash ⇒ the affected grade is
  `Incomplete` and the trial cannot report task_success.

## Consequences

- Grading is explainable: every grade carries its evidence and the
  grader identity/version that produced it.
- Command graders declared in *trusted* (in-repo) manifests only until
  a real sandbox backend exists (see ADR 0018).
