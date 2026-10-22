# Providers

AgentOS is provider-neutral. Three concepts, deliberately separate:

1. **Provider implementation** — a protocol family with transport code:
   `openai` (Chat Completions, first party), `anthropic` (Messages API,
   first party), `openai-compatible` (any Chat Completions endpoint:
   OpenRouter, Ollama, vLLM, LM Studio, LiteLLM, private gateways). The
   first two families share no transport; `openai-compatible` *reuses*
   the OpenAI transport — protocol dialect is shared, capabilities are
   not.
2. **Provider instance** — one registered, named entry in the
   `ProviderRegistry`, e.g. `openrouter`, `ollama`, `opencode-go`. The
   prefix in `model` specs (`"openrouter/…"`) resolves against instance
   names, **not** protocol families. Two instances of one implementation
   coexist freely.
3. **Model selection** — the model id after the prefix. Model ids are
   validated against the selected provider: where the endpoint exposes
   an inventory (`/models`), `agentos models list` enumerates it;
   elsewhere unknown ids surface the endpoint's own error at request
   time, with context.

## Capabilities

Each instance declares a capability set — verified for first-party
implementations, assumed (and explicitly labelled as such) for
openai-compatible gateways unless the `capabilities` block says
otherwise:

| Key | First-party OpenAI / Anthropic | openai-compatible default |
|---|---|---|
| streaming | verified true | assumed true |
| toolCalling | verified true | assumed true |
| parallelToolCalls | verified true | false |
| structuredOutput | false (not implemented) | false |
| reasoning | false | false |
| vision | false | false |
| usageReporting | verified true | assumed true |
| modelDiscovery | verified true | false |
| contextWindow | — | — |

Declarations fail fast in the runtime (tools/flows check before
dispatch); an assumed capability that fails at the endpoint surfaces the
endpoint's own error. Override per instance in `agentos.jsonc`:

```jsonc
"providers": {
  "vllm": {
    "type": "openai-compatible",
    "baseURL": "http://localhost:8000/v1",
    "capabilities": { "modelDiscovery": true, "contextWindow": 131072 }
  }
}
```

## Registration

- **SDK** (preferred for applications): construct any provider yourself
  and register it under an explicit name:
  `builder.with_named_provider("ollama", openai_provider)`.
- **Configuration**: `providers` entries in `agentos.jsonc`; the CLI
  builds the same implementations (`crates/agentos/src/config.rs::
  construct_provider`) and passes them through the same registry.
- **Family prefixes** `openai/…` and `anthropic/…` work with zero
  configuration when exactly that family's credential env is present
  (`OPENAI_API_KEY` / `ANTHROPIC_API_KEY`). This is an explicit request,
  never an implicit default.

No provider is privileged: bare model ids route to the single
registered provider, or to the single family whose credential (and only
that one) exists; two candidate families fail as ambiguous.
