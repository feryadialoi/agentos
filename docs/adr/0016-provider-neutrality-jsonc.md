# ADR 0016 — Provider neutrality and JSONC configuration

## Context

Phase 6 left two architectural debts:

1. Anthropic was privileged: `resolve_provider` silently built an
   Anthropic provider from `ANTHROPIC_API_KEY` for any bare model id,
   `DEFAULT_MODEL` was Anthropic-shaped, and the CLI's
   `models`/`doctor`/`serve` commands hardcoded it.
2. The OpenAI implementation existed (Phase 4) but was unreachable:
   `name()` was a fixed label (`openai-compatible`), provider instances
   could not be named, and configuration (TOML) had no provider or
   credential concepts.

## Decision (Jev-assessed, 0.83 — audience fit)

- **Provider identity is layered**: protocol family (`openai`,
  `anthropic`, `openai-compatible`) vs registered *instance* (any name:
  `ollama`, `openrouter`, `opencode-go`) vs model id. One `OpenAiConfig`
  serves the whole OpenAI-compatible family — same transport, distinct
  capabilities per instance.
- **A `ProviderRegistry`** (`crates/agentos/src/providers.rs`) owns
  registration, duplicate detection, and `name/model` routing for both
  SDK and CLI. The runtime never hardcodes provider names.
- **`Provider::capabilities()`** (default trait method) declares what
  each instance supports; first-party implementations ship
  *verified* sets, compatible gateways ship conservative *assumed* sets
  that operators can override. `list_models()` handles discovery where
  the endpoint supports it.
- **Neutral resolution precedence**: explicit registration → explicit
  family prefix built from that family's credential → bare model to the
  single registered provider or single-credentialed family → otherwise
  an actionable ambiguity error. No implicit defaults.
- **JSONC is the primary configuration format** (`agentos.jsonc`,
  comments + trailing commas via `json5` parsing; plain JSON works).
  Legacy TOML loads unchanged; both formats in one directory is a
  deterministic error. Layered merge (project + `~/.config/agentos/`)
  with conflict-on-differing-security-settings.
- The SDK does not require configuration files: `Agent::builder()`
  works purely from constructed providers.

## Consequences

- Existing single-key Anthropic users keep working when they set the
  model explicitly (`anthropic/…`; the legacy `.api_key(..)` builder
  method still satisfies credential resolution for anthropic). Bare
  ids with exactly one family credential still resolve (documented);
  with two families they now fail as ambiguous instead of silently
  choosing Anthropic.
- `BuildError::MissingApiKey` message and CLI `doctor`/`models`/`serve`
  are provider-neutral; `doctor` checks every configured instance.
- The JSON Schema (`docs/schema/agentos.schema.json`) is generated from
  the typed serde models via `scripts/generate-config-schema.sh`
  (schemars). Runtime validation stays serde-based; the schema file is
  an artifact for editors, not a runtime dependency.

## Revisit criteria

Structured output / reasoning / vision transports when an endpoint
uniquely needs them; per-instance model inventories cached; a CLI
`provider remove`; auto-migration tooling if TOML support ever becomes
a burden (currently deliberate: no destructive migration).
