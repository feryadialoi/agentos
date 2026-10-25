# Configuration

## Files and precedence

Precedence (highest first):

1. CLI flags (`--model`, `--max-turns`, …)
2. Environment variables (`AGENTOS_MODEL`, `AGENTOS_SESSION_DB`, …)
3. Project config: `agentos.jsonc` at the workspace root or
   `.agentos/agentos.jsonc` (legacy fallback: `agentos.toml`,
   `.agentos/config.toml`)
4. User-global config: `~/.config/agentos/agentos.jsonc`
5. Built-in defaults

Deterministic rules:

- **JSONC is primary.** Comments and trailing commas work; plain JSON is
  the compatible subset.
- If `agentos.jsonc` and `agentos.toml` both exist in one directory,
  loading *fails* with a conflict — no file is silently ignored (migrate
  the file, see `migration-jsonc.md`).
- Layered merge (global + project): ordinary keys are project-wins;
  **security-sensitive settings** (`permissions`, `server.api_key`) that
  differ between layers are a conflict error instead of a silent
  override.
- Editor schema: `docs/schema/agentos.schema.json`, regenerable with
  `scripts/generate-config-schema.sh` after config changes. Do not
  reference a public URL until the schema is published.

## Credentials

- Resolve credentials from the environment via `apiKeyEnv`.
- Inline `apiKey` is accepted for ephemeral environments but discouraged
  in committed files; declaring both in one entry is an error.
- `openai`/`anthropic` entries default to `OPENAI_API_KEY` /
  `ANTHROPIC_API_KEY`; `openai-compatible` instances need no credential
  by default (local servers such as Ollama).

## Reference example

```jsonc
{
  "$schema": "./docs/schema/agentos.schema.json",
  "model": "openai/gpt-5",
  "providers": {
    "openai": { "type": "openai", "apiKeyEnv": "OPENAI_API_KEY", "baseURL": "https://api.openai.com/v1" },
    "anthropic": { "type": "anthropic", "apiKeyEnv": "ANTHROPIC_API_KEY" },
    "openrouter": { "type": "openai-compatible", "baseURL": "https://openrouter.ai/api/v1", "apiKeyEnv": "OPENROUTER_API_KEY" },
    "ollama": { "type": "openai-compatible", "baseURL": "http://localhost:11434/v1" },
    "opencode-go": { "type": "openai-compatible", "baseURL": "https://your-endpoint.example/v1", "apiKeyEnv": "OPENCODE_GO_API_KEY" },
  },
  "agent": {
    "name": "default",
    "max_turns": 50
  },
  "permissions": {
    "default": "ask",
    "tools": { "shell": "allow" }
  },
  "sessions": {
    "enabled": true,
    "db": ".agentos/sessions.sqlite3"
  },
}
```

### `[context]` keys (v0.7)

- `"compaction"`: `none | sliding | summarize` (compactor installed for
  soft-threshold compaction; the CLI installs a 100k default threshold
  and a 160k hard guard via `maxContextTokens`).
- `"read_file_elide_unchanged"` (default `false`): byte-exact
  unchanged-read elision for `read_file` — a re-read that reads back
  byte-identical content returns a short note instead of duplicating
  content already in the conversation. Opt-in (ADR 0026); environment
  override: `AGENTOS_READ_ELIDE_UNCHANGED=1`.

Keys use camelCase in JSONC. The legacy TOML sections map 1:1
(`max_turns` → `maxTurns`, `apiKeyEnv` → `api_key_env` etc.);
`"model"` accepts both a bare string and the object form.

## Code Mode and MCP servers (v0.8)

Agents reach MCP through Code Mode by default (ADR 0027): the model never
receives per-tool schemas; it calls `mcp_discover` for the catalog and a
sandboxed `mcp_execute` script for discovery, inspection and multi-step
orchestration in one execution.

```jsonc
{
  "mcp": {
    // "code" (default) or "direct" (one registered tool per MCP tool,
    // the legacy path; kept for compatibility).
    "executionMode": "code",
    "servers": {
      "github": {
        "transport": "stdio",       // "stdio" (default) or "http"
        "command": "github-mcp-server",
        "args": ["stdio"],
        "env": { "GITHUB_PERSONAL_ACCESS_TOKEN": "${GITHUB_TOKEN}" }
      },
      "remote": {
        "transport": "http",
        "url": "https://mcp.example.com/mcp",
        "headers": { "Authorization": "Bearer ${MCP_TOKEN}" }
      }
    }
  },
  "codeMode": {
    "timeoutSeconds": 30,      // wall clock; larger results are truncated+flagged
    "memoryBytes": 67108864,   // engine heap cap
    "stackBytes": 786432,      // engine stack cap
    "maxOutputBytes": 65536    // serialized final result cap
  }
}
```

`${VAR}` interpolation happens at spawn/request time: raw credentials never
appear in resolved configuration snapshots or execution traces. Missing
variables fail the server entry with an explicit error.

Per-tool permission overrides apply to Code Mode ids as `server.name`
(`"github.search": "deny"`). `Decision::Ask` denies inside a code execution
(fail-closed); allow explicitly in policy when auto-approval is intended.

### Skills directories (v0.8)

```jsonc
{
  "skills": {
    "enabled": true,
    "global": true,             // read ~/.agents/skills as a lower-precedence root
    "directories": [".agentos/skills"]  // extra roots between workspace and global
  }
}
```

Precedence is deterministic: built-in workspace root (`.agents/skills`)
first, then `directories` roots in declaration order, then the global root;
earlier roots win name conflicts (shadow notes are reported by
`agentos skill list/inspect`).

### Knowledge Base (v0.9)

```jsonc
{
  "knowledge": {
    "enabled": true,
    "project": {
      "name": "platform",
      "root": "..",                    // optional; default is the repo's parent
      "repositories": ["../api", "../web"]
    }
  }
}
```

Scopes resolve from the execution context (repository `.agentos/knowledge`,
workspace, declared project root, `~/.agentos/knowledge/global`). Agents
gain read-only `knowledge_search` / `knowledge_read` / `knowledge_list`
tools plus an availability note in the system prompt — document bodies are
never auto-injected. The CLI surfaces the `agentos knowledge …` commands
(init/list/inspect/ingest/search/generate/status/reindex/approve); details
in `docs/guides/knowledge.md` and ADR 0029.

## CLI

```bash
agentos provider list                       # configured instances + credential state
agentos provider add ollama --type openai-compatible --base-url http://localhost:11434/v1
agentos provider test ollama --model qwen3-coder   # one real inference request
agentos models list                         # enumerates inventories where available
agentos models list --provider openai
agentos run --model anthropic/claude-sonnet-4-5 "Explain this repo"
agentos doctor                              # provider-neutral checks
```

`provider add` only creates `agentos.jsonc` when it doesn't exist and
never edits existing files (comments stay intact); it prints the exact
JSONC snippet to add by hand otherwise.

Actionable errors: unknown provider prefix (lists registered
instances), missing credential (names the env var), no default model
(names three concrete fixes), invalid `type`, `baseURL`-required for
compatible instances, differing `permissions`/`server.api_key` across
config layers, discovery unsupported (points at explicit model specs).
