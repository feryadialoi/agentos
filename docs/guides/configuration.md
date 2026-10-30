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
    "db": ".agentos/sessions.sqlite3",
    // "database_url_env": "AGENTOS_DATABASE_URL"
  },
}
```

SQLite remains the zero-setup local backend. For a durable multi-process
deployment, run PostgreSQL with the `vector` extension and export
`AGENTOS_DATABASE_URL`. The direct environment variable takes precedence;
`database_url_env` can name a differently managed secret variable. AgentOS
applies idempotent session and conversational-memory migrations at startup,
so the deployment database role needs schema creation rights. Provision the
`vector` extension separately with an administrative migration; the supplied
`compose.postgres.yml` initialization does this for local deployments.

## Discord chat addressing

| Where a message arrives | When Orbi responds |
|---|---|
| Server channel | Only when the message explicitly mentions Orbi's bot user. Replying to an Orbi message without the mention does not count. |
| Thread Orbi has not joined | The first chat message must explicitly mention Orbi's bot user. |
| Thread Orbi has joined | Follow-up chat messages do not need another mention. An Orbi-created thread is joined when its chat session is recorded; that record survives restarts. |
| Direct message | No mention is needed. |

Guild and channel allowlists and the Discord user-to-principal binding still
apply. Message commands such as `/status` are explicit invocations and follow
their own command routing. The legacy `chat_channels` setting may still add a
channel to the allowed scope, but it no longer makes chat mention-free.
Discord also offers an `@Orbi` role in some servers. Mentioning that role
(`<@&role-id>`) does **not** address the bot; choose the Orbi bot user
(`<@bot-user-id>`) from Discord's mention list. `/stop` works without a
mention in a joined thread or a direct message; in a server channel it
requires the bot-user mention like other chat messages.

Discord chat accepts `server.gateway.discord.busy_input_mode` with three
policies: `queue` (the safe default, durable FIFO follow-ups), `interrupt`
(cancel the active turn and run the new message next), and `steer` (persist the
message for the next safe model boundary; AgentOS never mutates a running tool
call). `/stop` is a deterministic control command: it cancels the active turn,
invalidates pending approvals, and clears queued follow-ups for that
conversation.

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

### MCP tool policy (`permissions.mcp`, v0.14)

Underlying MCP calls resolve through a dedicated layer (ADR 0036) instead of
the flat per-tool map, with fixed precedence — first match wins:
exact tool id → longest trailing-flag pattern (`server.flag_*`) → server rule
→ `mcp.default`; anything unmatched falls to the session default, except
read-only tools, which auto-allow the way built-in read tools do. From
inside a sandboxed execution an unresolved `ask` is a denial; interactive
asks belong to the outer `mcp_execute` permission card, which lists the
`Tools:` ids the script declares in `mcp.call("…")` literals.

```jsonc
{
  "permissions": {
    "default": "ask",
    "mcp": {
      // Catch-all for unmatched tools. Absent → session default.
      "default": "ask",
      // Trust decision per server namespace (must name a configured
      // `mcp.servers` entry; unknown names warn at startup).
      "servers": {
        "gateos": "allow",    // this whole server is operator-trusted
        "playwright": "ask"
      },
      // Exact ids or trailing-flag patterns (`server.flag_*` only).
      "tools": {
        "gateos.jev__jev_health": "allow",
        "gateos.crm_*": "deny"
      }
    }
  }
}
```

Rules in `tools` and `servers` still carry `allow | ask | deny`. Precedence
is specificity, not deny-dominance: a most-specific match always wins, so an
exact `allow` overrides a wider `deny` — write the deny narrower when
meaning it. An explicit `ask` rule always resolves to a denial inside the
sandbox (fail-closed, ADR 0027).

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

The agent registers validated `SKILL.md` packages when it starts. `load_skill`
uses a registered name to read that exact package, and accepts an optional
`resource` path such as `references/copy.md` for bundled text. Its response
includes the package directory for scripts and assets. New packages become
available after restarting the agent; the agent does not search the filesystem
for a skill during a turn.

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
