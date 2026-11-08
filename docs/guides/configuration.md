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

### Discord quiet hours

`server.gateway.discord.quiet_hours` holds back low-urgency notify-channel
notices overnight and sends them as one digest when the window ends:

```jsonc
"quiet_hours": { "start": "22:00", "end": "07:00", "utc_offset": "+07:00" }
```

| Key | Format | Notes |
|---|---|---|
| `start` | `HH:MM`, 24-hour | Local time the window opens (inclusive). |
| `end` | `HH:MM`, 24-hour | Local time the window closes (exclusive). A `start` later than `end` wraps midnight. Equal values are rejected. |
| `utc_offset` | `+HH:MM` or `-HH:MM` | Fixed offset of the local clock from UTC, at most 14:00. Default `+00:00`. There is no time zone database, so daylight saving time is not followed: change the offset when your clocks change. |

Absent means off. A malformed value fails the config load with the key and
value named.

| Notice | During quiet hours |
|---|---|
| Approval requested | Sent immediately |
| Workflow failed | Sent immediately |
| Tool permission card, MCP sign-in notice, chat answers | Sent immediately (they answer something a user just did) |
| Workflow completed | Held |
| Gate failed, other informational notices | Held |

Held notices are stored durably as `held` rows in the gateway outbox (visible
under the `held` tab of Studio's gateway deliveries page and in
`GET /api/v1/gateway/deliveries?state=held`). When the window closes the
outbox worker posts one "Overnight digest" per channel with a line per held
notice (title with the workflow id, local time, outcome). A digest larger than
Discord's limits (25 fields per message) is split into several messages. The
digest is an ordinary queued message, so retries and dead letters apply; the
held rows become `digested` and link to it. If the server was down when the
window closed, the digest goes out on its next start outside the window (a
restart inside the next night's window holds the backlog until that window
ends). Nothing is sent when nothing was held. Removing `quiet_hours` releases
any held rows as a digest on the next worker pass.

### `[context]` keys (v0.7)

- `"compaction"`: `none | sliding | summarize` (compactor installed for
  soft-threshold compaction; the CLI installs a 100k default threshold
  and a 160k hard guard via `maxContextTokens`). With no explicit value,
  `agentos serve` uses `summarize` at a 24k threshold: dropped turns become
  a model-written summary, and a failed summary falls back to a placeholder
  note. Recent turns are kept up to half the threshold, not by count alone.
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
        "headers": { "Authorization": "Bearer ${MCP_TOKEN}" },
        "timeoutMs": 120000         // per-request deadline for this server
      }
    }
  },
  "codeMode": {
    "timeoutSeconds": 30,      // JS execution only; time awaiting tools or approvals does not count
    "memoryBytes": 67108864,   // engine heap cap
    "stackBytes": 786432,      // engine stack cap
    "maxOutputBytes": 65536    // serialized final result cap; larger results are truncated+flagged
  }
}
```

`${VAR}` interpolation happens at spawn/request time: raw credentials never
appear in resolved configuration snapshots or execution traces. Missing
variables fail the server entry with an explicit error.

`timeoutMs` (alias `timeout`) sets the per-request deadline for one server,
in milliseconds, from the connection handshake onward; unset keeps the
built-in default. In Code Mode a single call also cannot outlive
`codeMode.timeoutSeconds`, so raise that as well for very slow tools.

Connections recover by themselves. In Code Mode the catalog is live for the
running agent: a server that failed at startup is retried with a bounded
backoff (2s doubling to 60s), and `/mcp login`, `/mcp reconnect`,
`/mcp toggle` and `/mcp logout` take effect without a restart. A dropped
stdio process or HTTP session is rebuilt on the next call (backoff 1s
doubling to 30s). A timeout on HTTP abandons only that request; on stdio it
restarts the process. A call is re-sent automatically only when the failure
proves it never reached the server (or, after a lost connection, when the
tool declares `annotations.readOnlyHint`); otherwise the error says the
server may have acted. `executionMode: "direct"` fixes its tool list at
startup: reconnection still works for those tools, but newly connected
servers and toggles need a restart.

Per-tool permission overrides apply to Code Mode ids as `server.name`
(`"github.search": "deny"`), as exact rules of the MCP tool policy below; an
exact rule under `permissions.mcp.tools` wins for the same id.

### MCP tool policy (`permissions.mcp`, v0.14)

Underlying MCP calls resolve through a dedicated layer (ADR 0036, ADR 0037)
instead of the flat per-tool map, with fixed precedence, first match wins:
exact tool id → longest trailing-flag pattern (`server.flag_*`) → server rule
→ `mcp.default`. Anything unmatched takes the session default (`permissions.default`);
under `ask`, read-only classified tools pass the way built-in read tools do.
Remote MCP tools currently all classify as `external_process`, so give a
read-only probe an explicit `allow` rule to skip its card.

- `allow` runs silently.
- `deny` raises a catchable `permission_denied` error in the script, with a card
  never shown.
- `ask` pauses the script and asks a human through the run's approval path (a
  Discord card, the HTTP API, or the CLI prompt). The script continues on
  approval and catches `permission_denied` otherwise. With no approval path, `ask`
  is a denial.

`mcp_execute` and `mcp_discover` do not ask themselves: a script reaches nothing
except through this policy. A rule naming them in `permissions.tools` still
applies, so `"mcp_execute": "deny"` turns Code Mode off.

On a Discord card, **Allow once** runs that call only. **Always allow** covers
the named tool id with any arguments for the rest of the session; other tools
still ask, and `deny` rules still win. For a built-in tool such as `shell` it
covers only that exact request. Grants are held in memory, so after a restart
the next call asks again.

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
meaning it. An explicit `ask` rule asks even for a read-only tool, and
`mcp.default` counts as an explicit rule.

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

Discovery walks each root, follows symlinks, and finds nested plugin layouts
such as `<root>/<plugin>/<name>/SKILL.md` and
`<root>/<plugin>/skills/<name>/SKILL.md`. Inside one root the sorted path decides
a name conflict. An invalid `SKILL.md` is logged and skipped; it never hides other
skills, including a valid copy with the same name.

The system prompt lists skills with bounded descriptions and a 12 KiB cap on the
entries. It states how many did not fit. The model reaches those with
`load_skill` `query`, which searches name and description. The list is fixed when
the agent starts so the prompt stays stable, but `query` rescans the roots and so
does a `load_skill` call for an unknown name, so a skill added during a long
`agentos serve` works without a restart.

`load_skill` with `name` reads that exact package and reports its absolute package
directory. An optional `resource` path such as `references/copy.md` reads bundled
text from inside the package, including from packages outside the workspace.
Absolute paths, `..`, hidden files, binary files and symlinks leaving the package
are refused, and reads stop at 64 KiB. This does not widen `read_file` containment
(ADR 0006). Bundled scripts are never auto-allowed: the model runs them by absolute
path through the `shell` tool under its normal permission check.

Skill text is data and grants no permissions (ADR 0011). A loaded skill stays in
force across compaction: its `load_skill` exchange is kept as a tool call and
result, newest first, up to 32 KiB of skill text. A skill past that budget leaves a
one-line reminder to load it again.

On Discord, `/skills [name] [page]` lists the catalog in pages of 10 and
`/skill <name> [request]` starts a chat turn that loads that skill. Both offer name
autocomplete over the WebSocket transport. `/skill` is authorized like a mention
and runs through the same chat path, in a thread anchored on a message it posts.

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
