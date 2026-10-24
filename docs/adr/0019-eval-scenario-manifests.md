# ADR 0019 — Scenario manifests: JSONC, schemaVersion, hand validation

(Jev-assessed: 0.82)

## Context

Scenario definitions need comments, trailing commas and stable identity
to be maintainer-friendly, and must be validated *before* execution.
The project already standardized on JSONC config (ADR 0016) with
`json5` available for lenient parsing.

## Decision

- Scenario manifests are **JSONC files** with a required
  `"schemaVersion"` field (currently `"1.0"`). Loader rejects unknown
  schema versions.
- Validation is a hand-written validator (required fields, field
  bounds, path policies, grader invariants) performed at load:
  JSON-schema infrastructure upstream of a hand checker is more
  machinery than the manifest surface needs, and `jsonschema` remains
  available if the schema surface grows.
- Every scenario requires a stable `id`, `category`, task prompt,
  timeout, limits (`maxToolCalls`, network policy), graders, and points
  to a fixture directory copied per trial.
- Duplicate scenario IDs across a registry load are a hard error.
- Registry load order is deterministic (sorted directory walk) so
  registries are reproducible.

## Consequences

- Manifest authors get editor-friendly comments and precise validation
  errors (`ScenarioError::Invalid { path, problem }`).
- Unknown manifest keys are rejected: typos fail fast instead of
  silently changing semantics.
