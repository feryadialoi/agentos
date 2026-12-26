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

## Claude subscription

Type `claude-code` answers with your own Claude plan (Pro, Max or Team), through
the `claude` program you are signed in to. No API key is used and none is billed.

```jsonc
{
  "model": "claude/opus",
  "fallback_models": ["ollama/qwen3-coder"],
  "providers": {
    "claude": { "type": "claude-code" },
    "ollama": { "type": "openai-compatible", "baseURL": "http://localhost:11434/v1" }
  }
}
```

1. Install Claude Code and sign in with `claude auth login`. On a server without a
   browser, run `claude setup-token` on your own machine and set
   `CLAUDE_CODE_OAUTH_TOKEN` for the AgentOS process.
2. Check it with `agentos doctor`.

It answers only you: the CLI, a Discord user bound to `operator`, and HTTP requests
with the configured API key. Anthropic does not allow a personal plan to answer
other people, so they get the next fallback model. Set one if anyone else talks to
your bots. The plan's limits are shared with your own use of Claude Code, and the
fallback model also takes over when a limit is reached.

`command` names another program or path. `apiKey`, `apiKeyEnv`, `baseURL` and
`headers` are refused. For the Claude API with a key, use type `anthropic`.

To stop using it, change `model` and remove the entry. Conversations go on with the
new model.

## Fallback models

`fallback_models` is an ordered list of models that take over when
`model` cannot answer. It is empty by default, which keeps the
single-model behaviour.

```jsonc
{
  "model": "opencode-go/kimi-k2",
  "fallback_models": ["anthropic/claude-sonnet-4-5", "ollama/qwen3-coder"],
  "fallback_cooldown_seconds": 300,
  "providers": {
    "opencode-go": { "type": "openai-compatible", "baseURL": "https://your-endpoint.example/v1", "apiKeyEnv": "OPENCODE_GO_API_KEY" },
    "anthropic": { "type": "anthropic", "apiKeyEnv": "ANTHROPIC_API_KEY" },
    "ollama": { "type": "openai-compatible", "baseURL": "http://localhost:11434/v1" }
  }
}
```

| Key | Default | Meaning |
|---|---|---|
| `fallback_models` | `[]` | Models tried in order after `model`. Each entry is `<provider>/<model-id>` and resolves like `model`: a `providers` instance (its own `baseURL` and credential) or the `openai/` and `anthropic/` family prefixes. |
| `fallback_cooldown_seconds` | `300` | How long a model that failed is skipped before it is tried again. `0` tries it first on every request. |

An entry that does not resolve (unknown provider, missing credential, no
`<provider>/` prefix) stops the start with an error that names the
entry. The SDK equivalents are `AgentBuilder::fallback_models` and
`AgentBuilder::fallback_cooldown`.

**When a request moves on.** Each model first gets the normal retry
policy (5 attempts with backoff). The next model is tried only when
that is spent and the error is one another provider could fix:

| Error | Falls back |
|---|---|
| Connection failure, timeout, HTTP 5xx (`network`) | yes |
| HTTP 429 that outlasts the retries (`rate_limited`) | yes |
| Overload, HTTP 529 (`overloaded`) | yes |
| HTTP 401, 402, 403: bad key, expired plan, no credit (`auth`) | yes, without retries |
| Usage limit of a plan (`plan_limit`) | yes, without retries |
| The model answers only the owner (`not_served`) | yes, and it gets no cool-down |
| HTTP 400, 404, 405, 422 (`invalid_request`) | no |
| Malformed response (`protocol`) | no |
| Context over the budget, output token limit, cancelled run | no |

When every model fails, the run fails with the error of the last model
tried.

**No second answer.** A request moves to another model only while none
of the failed attempt's output has been passed on: when the connection
or the HTTP status fails, or when the stream's first item is an error.
A retryable first-item error is retried once on the same model before
the next model takes over. Once any text or tool call of a response has
been streamed, a failure is never a reason to switch. It goes to the
existing same-turn retry, which asks again for the whole turn. No tool
runs and nothing is stored before a response is complete.

**Cool-down.** A model that failed is skipped for
`fallback_cooldown_seconds`, so a dead primary costs one failed request
per window instead of one per turn. When the window ends, one request
probes it. If it answers it is first again, otherwise a new window
starts. Requests that arrive during a probe keep using the fallback.
The state is in memory, per process, shared by all runs.

**Across provider families.** The conversation is stored in a neutral
form (text, images, tool calls, tool results) and converted per request,
so a session can move between Anthropic and OpenAI-compatible models in
either direction. Reasoning content is never stored, so there is none
to carry over. Tool-call ids from a gateway that the Anthropic API does
not accept (anything outside letters, digits, `_` and `-`) are rewritten
the same way on a call and its result. Not handled: a fallback model
that lacks a capability the conversation uses (images, tool calling)
answers with its own error, and an endpoint that limits the length of
tool-call ids can reject a longer id issued by another provider. Both
are `invalid_request` errors and fail the run without trying further
models.

**Visibility.** Each switch is logged at WARN with `from`, `to` and
`error_class`. A run answered by a fallback carries a `model.fallback`
event, and its `model` field in the execution record is the model that
answered. With a Discord `notify_channel`, the owner gets one message
when a fallback starts answering and one when the primary answers again.
The provider failure alert stays quiet while the fallback answers,
because those runs complete.

**Which agents use the chain.** The server builds one set of fallback
chains per process, one chain per primary model, and these use it:

| Caller | Fallback |
|---|---|
| The main agent (chat turns, HTTP runs) | yes |
| Summarising compaction of a long conversation | yes, it goes through the main agent's chain |
| Subagents (`[agents]`, the `delegate` tool) | yes, with the same chains. A subagent without a `model` uses the main agent's model |
| Team workflow role agents (`/api/v1/workflows`) | yes, with the same chains |
| Evaluations (`agentos-eval`) | no, they build their own agents so that a run measures one model |
| Provider test and readiness probes, plan proposals with a model picked by the operator | no, they name the model they exercise |

Agents with the same primary model share one chain, so one health
state: when the main agent finds its primary failing, a subagent or a
workflow role agent that uses the same primary skips it for the rest of
the cool-down instead of failing once itself. Agents with a different
primary have their own chain, with the same fallback entries. The SDK
equivalent is `ModelFallback` with `AgentBuilder::model_fallback`.
Conversation memory builds no provider and sends no completion
request, so it has nothing to fall back from.

Subagents now also resolve `providers` instances like the main agent.
Before, a subagent model such as `ollama/qwen3-coder` resolved only
through the environment credentials.
