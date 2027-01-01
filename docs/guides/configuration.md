# Configuration

## Files and precedence

Precedence (highest first):

1. CLI flags (`--model`, `--max-turns`, …)
2. Environment variables (`AGENTOS_MODEL`, `AGENTOS_SESSION_DB`, …)
3. Project config: `agentos.jsonc` at the workspace root or
   `.agentos/agentos.jsonc` (legacy fallback: `agentos.toml`,
   `.agentos/config.toml`)
4. User-global config: `~/.config/agentos/agentos.jsonc`, or the file in
   `AGENTOS_USER_CONFIG` (empty: none)
5. Built-in defaults

Deterministic rules:

- **JSONC is primary.** Comments and trailing commas work; plain JSON is
  the compatible subset.
- If `agentos.jsonc` and `agentos.toml` both exist in one directory,
  loading *fails* with a conflict — no file is silently ignored (migrate
  the file, see `migration-jsonc.md`).
- Layered merge (global + project): ordinary keys are project-wins;
  `mcpServers` of both are used, by name;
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
- `claude-code` entries use the login of the `claude` program and take no
  key. See "Claude subscription" in [providers.md](providers.md).

## Nicknames

`/config` in the chat changes these and the default model. It writes them to
`~/.config/agentos/agentos.jsonc` and keeps your comments there.

```jsonc
{
  "user": { "nickname": "Aloi" },   // what the agent calls you
  "agent": { "nickname": "Naga" }   // what you call the agent; goes before `agent.name`
}
```

A server (`agentos serve`) does not use `user.nickname`: its bots talk with many people.

For one chat only, start it with `--nickname` and `--mascot` (the color of the dragon, see below). Nothing is saved:

```sh
agentos --nickname Naga --mascot obsidian      # also with `agentos chat` and `agentos code`
```

## Long turns

A turn goes on until it is done or you stop it, in the chat, with `agentos run` and on a server. A run that repeats
the same call with the same result more than 25 times in a row stops by itself. `agent.max_turns` sets a limit of model requests for all of them,
`--max-turns` for one `agentos run`.

## Theme

```jsonc
{
  "theme": "catppuccin-mocha"   // default: "auto"
}
```

`auto` keeps the colors of your terminal and follows it when it goes from light to dark or back. `/theme` in the terminal chat lists the others and shows each one while you move through the list; enter saves it here. They need a terminal with true color. A name that does not exist gives a message and leaves `auto`.

## Tool calls and cards in the terminal chat

```jsonc
{
  "toolCalls": "preview",      // default; "collapsed" (one row) or "expanded" (everything)
  "permissionCards": "list"    // default; "letters" for the short card with y, a and n
}
```

In a `list` you choose with the arrows and enter, or by number. Esc denies, and in the last row you write what to do instead. `/config` changes both, at once and for later sessions.

## The dragon in the terminal chat

```jsonc
{
  "mascotColor": "obsidian"   // default: "green"
}
```

The colors are `green`, `cyan`, `blue`, `violet`, `pink`, `red` and `gold`. Four are dark, with an eye that glows: `onyx` (charcoal all over), `obsidian` (charcoal, crimson wings), `midnight` (navy, violet wings) and `shadow` (plum, teal wings). `/config` shows each one on the dragon while you move through the list; enter keeps it.

Agent Studio shows the AgentOS logo in the same color, beside the name and in the browser tab. Without `mascotColor` the logo is gray.

## Changes while the chat is open

After you add an MCP server, a skill or a hook, type `/reload` in the chat: it goes on in the same session with them.

## Skills

Skills are read from `.agents/skills` in the project, then the folders in
`skills.directories`, then `~/.agents/skills`. In a folder of plugins
(`<plugin>/.claude-plugin/plugin.json`, `<plugin>/skills/<skill>/SKILL.md`) a skill is
called `plugin:skill`, such as `pr:describe`.

```jsonc
"skills": { "directories": ["~/Project/skillos/plugins"] }
```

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
deployment, run PostgreSQL and export `AGENTOS_DATABASE_URL`. The direct
environment variable takes precedence; `database_url_env` can name a
differently managed secret variable. AgentOS applies idempotent session
migrations at startup, so the deployment database role needs schema creation
rights. Conversational memory has its own setting; see
[Conversational memory](#conversational-memory-v015).

### Fallback models

Two top-level keys next to `model` let another model answer when the
primary cannot. They apply to the main agent, its subagents and team workflow
role agents, which share one health state per primary model. Details are in
[providers.md](providers.md#fallback-models).

| Key | Default | Meaning |
|---|---|---|
| `fallback_models` | `[]` | Ordered `<provider>/<model-id>` entries tried after `model` when it fails with a transport, timeout, 5xx, rate-limit or authentication error that outlasts its retries. An entry that does not resolve stops the start. |
| `fallback_cooldown_seconds` | `300` | How long a model that failed is skipped before it is tried again. `0` tries it first on every request. |

```jsonc
{
  "model": "openai/gpt-5",
  "fallback_models": ["anthropic/claude-sonnet-4-5"],
  "fallback_cooldown_seconds": 300
}
```

## Discord chat addressing

| Where a message arrives | When Orbi responds |
|---|---|
| Server channel | Only when the message explicitly mentions Orbi's bot user. Replying to an Orbi message without the mention does not count. |
| Thread Orbi has not joined | The first chat message must explicitly mention Orbi's bot user. |
| Thread Orbi has joined | Follow-up chat messages do not need another mention. An Orbi-created thread is joined when its chat session is recorded; that record survives restarts. |
| Direct message | No mention is needed. |

Guild and channel allowlists and the Discord user-to-principal binding still
apply. Typed message commands such as `/status`, `/reset` and `/help` obey the
same boundary: outside the allowlists, or from an unbound user, they get no
reply. Direct messages are gated by the user binding alone. The legacy `chat_channels` setting may still add a
channel to the allowed scope, but it no longer makes chat mention-free.
Discord also offers an `@Orbi` role in some servers. Mentioning that role
(`<@&role-id>`) does **not** address the bot; choose the Orbi bot user
(`<@bot-user-id>`) from Discord's mention list. `/stop` works without a
mention in a joined thread or a direct message; in a server channel it
requires the bot-user mention like other chat messages.

Discord chat accepts `server.gateway.discord.busy_input_mode` with three
policies: `queue` (the safe default, durable FIFO follow-ups), `interrupt`
(cancel the active turn and run the new message next), and `steer` (the message
joins the running turn: the model reads it with the next batch of tool results,
and a running tool call is never interrupted; a message that arrives after the
turn's last model request runs next as a queued follow-up). `/stop` is a
deterministic control command: it cancels the active turn, invalidates pending
approvals, and clears queued follow-ups for that conversation. Follow-ups still
queued when the server restarts run when it comes back.

Each surface (a thread, a DM, or a person in a channel) keeps its
conversations. Typed in chat, `/new` starts a fresh one, `/sessions` lists the
last ten with their first words, and `/session <number>` switches back to one.
`shared_thread_sessions: true` gives each thread one conversation for everyone
in it instead of one per person; each message then carries its author's name.

### Discord safety: approvals, tool limits, peer bots

- **Permission cards.** Only the person whose message asked for the tool, or a
  user bound to the `operator` principal, can press Allow or Deny. Anyone else
  gets a private refusal and the card stays live.
- **`principal_tools`.** Limits the tools a principal's chat turns may use. An
  explicit entry always wins. A principal that is not listed gets every tool
  if it is `operator` (still behind permission cards) and no tools otherwise,
  including `member` and any other role name. List a role here to give it
  tools. The server logs once at start which bound principals fall back to
  which default.
- **`peer_bots`.** Discord user ids of other bots (a second AgentOS persona)
  whose messages are handled like a person's. Each peer also needs a
  `user_bindings` row, and must @mention this bot every time. All other bots
  are ignored.
- **Secrets.** The agent's file tools refuse `agentos.jsonc`, `agentos.json`,
  `.env`, `.env.*`, `*.key` and `*.pem`, and `grep` skips them. The shell tool
  refuses commands that name those files before any approval is asked. Under
  `agentos serve` it also refuses commands that name loopback, private,
  link-local or cloud-metadata addresses or the compose service names
  (`agentos`, `memoryos`, `worker`, `mac-relay`). This is a text check, not a
  network policy: a command can still reach an internal host through a DNS
  name, a redirect or a value built at run time, so block those routes at the
  container network as well.

- **`extra_bots`.** More bots served by the same process, each speaking as its
  own identity package. They share the allowlists, bindings and tool limits of
  the main bot, keep their own conversations and their own memory (the
  knowledge base, which is not scoped per bot, stays shared), and are peers of
  each other: each is bound as the `peer` principal, which has no tools unless
  `principal_tools.peer` grants some, and must @mention the other. Each bot is
  told the names of the others. Whatever a bot queues or schedules (permission
  cards, reminders, coding job notices) is posted by that bot. In a thread
  several bots have joined, a message without a mention goes only to the bots
  the last bot-mentioning message there addressed.

  Bots may answer each other at most 4 times in a row (the bot-to-bot hop
  limit) before a person has to speak in that channel or thread. The count
  expires after 10 minutes, so a channel nobody types in, such as the
  `notify_channel`, does not run out of hops for good.

  A peer bot that @mentions a bot in the `notify_channel` is answered even when
  that channel is not on `channel_allowlist` (the guild allowlist and the peer
  binding still apply). `agentos smoke --config <path> [--timeout <secs>]` uses
  this after a deploy: the main bot pings the first extra bot there and waits
  for its reply. Exit code 0 means a reply arrived, 1 none did, 2 no
  `notify_channel` or main bot token is configured. It posts through the
  Discord REST API with the configured tokens and does not use the server API.

```jsonc
"server": { "gateway": { "discord": {
  "extra_bots": [
    { "application_id": "333333333333333333", "bot_token_env": "AGENTOS_NOVA_BOT_TOKEN",
      "identity_package": "/usr/share/agentos/identities/nova" }
  ],
  "user_bindings": [
    { "user_id": "510040047555444746", "principal": "operator" },
    { "user_id": "111111111111111111", "principal": "member" },
    { "user_id": "222222222222222222", "principal": "peer" }
  ],
  "principal_tools": {
    "member": ["read_file", "list_files", "glob", "grep", "memory_recall",
               "memory_remember", "reminder_set", "reminder_list", "reminder_cancel"],
    "peer": ["memory_recall"]
  },
  "peer_bots": ["222222222222222222"]
} } }
```

### Assistant profile and reminders

`agent.profile` picks the base system prompt: `"coding"` (the default) works on
the repository in the workspace; `"assistant"` is a day-to-day helper that
chats, remembers, sets reminders and hands substantial coding work to a coding
worker. `agentos serve` always registers `reminder_set`, `reminder_list` and
`reminder_cancel`. Reminders are stored in `.agentos/reminders.sqlite3` and
posted back into the Discord conversation they were set from, mentioning the
person, when they fall due.

`reminder_set` also takes a `repeat` rule for a recurring reminder: a local
`time` (`HH:MM`), the person's `utc_offset` (`+07:00`) and optional `weekdays`
(`mon` to `sun`; every day when left out). `run_as_turn` makes the reminder run
its text as a normal chat turn of the bot that set it, with that bot's tools and
memory, and post the answer in the same conversation. That is how "every
weekday at 08:00, give me my brief" works.

- **Offsets, not time zones.** There is no time zone database in the server, so
  the offset is fixed and daylight saving time is not followed. Set the
  reminder again after your clocks change.
- **Restarts.** Each occurrence is claimed in the store before it is delivered,
  so a restart never fires one twice. An occurrence the process died on is
  not delivered again, and occurrences missed while the server was down are not
  replayed: one fires when it is back, then the schedule continues.
- **Budgets.** A `run_as_turn` reminder is charged to the person who set it,
  against `server.budgets` like any message from them. A turn the budget
  refuses counts as a failure.
- **Failures.** A recurring reminder whose delivery or turn fails 10 times in a
  row is paused and its owner is told once in the conversation. A paused
  reminder stays in `reminder_list` and can be cancelled with `reminder_cancel`.
  A one-shot `run_as_turn` reminder runs once and is not retried.

### Coding workers (`agentos worker`)

`agentos worker` runs on a machine with Claude Code or opencode installed. Each
job runs in a new git worktree of an allowlisted repository on branch
`agentos/<job>`; when the agent ends, the worker commits what it changed to
that branch. Nothing is merged or pushed. `scratch` is always available: an
empty repository per job, for work outside any project. Job records survive a
worker restart; a job that was running when the worker stopped is reported
failed, and its leftover agent processes are killed.

```sh
export AGENTOS_WORKER_TOKEN=$(openssl rand -hex 24)
agentos worker --repo agentos=/Users/me/Project/agentos --listen 127.0.0.1:4097
```

A job that names no `base` starts from `origin/<default branch>` after a
`git fetch`, or from HEAD when the repository has no `origin`; the start
message names the base. The worker records the agent's session id, so
`coding_reply` continues the same session in the same worktree and commits
again when it ends. `coding_cancel` stops a running job: its process group gets
SIGTERM, then SIGKILL after 5 seconds, nothing is committed, and the worktree
keeps what the agent changed. Agent output streams to
`<data-dir>/jobs/<job>.log`, and `coding_status` shows its tail while the job
runs.

The coding agent runs in its own process group with a cleared environment:
PATH, HOME, USER, LANG, LC_*, TERM, TMPDIR, SHELL, XDG_* and its own model
credentials (Claude Code: `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`,
`ANTHROPIC_BASE_URL`; opencode: `OPENCODE_CONFIG` and provider keys). The
worker token never reaches it. Claude Code runs with `acceptEdits` plus an
allowlist of build, test and local git commands (cargo, npm, pnpm, yarn, make,
go, pytest, python, node, git status/diff/add/commit/log/show, ls, cat, rg and
similar); `git push` is not on it. Tool calls it was refused are listed in the
job's status.

Flags:

| Flag | Default | Meaning |
|---|---|---|
| `--default-agent` | `claude` | `claude` or `opencode` |
| `--fetch` | off | start from whatever `origin`'s HEAD is, even a detached commit |
| `--max-jobs` | 2 | jobs running at once |
| `--max-minutes` | 60 | a job is stopped after this long |
| `--claude-cmd` | `claude -p --permission-mode acceptEdits --output-format stream-json --verbose` | must print `stream-json` |
| `--claude-allowed-tools` | the allowlist above | comma separated Claude Code permission rules; empty passes none |
| `--opencode-cmd` | `opencode run --format json` | must print `--format json` |
| `--pass-env NAME` | none | another variable the agent may see (repeatable) |
| `--pass-ssh-agent` | off | pass `SSH_AUTH_SOCK` to the agent |
| `--retention-days` | 7 | then a finished job's worktree is removed; a branch with commits stays, an empty one is deleted |

`coding.workers` lists the workers AgentOS may use, in order of preference.
The agent gets `coding_workers`, `coding_start`, `coding_status`,
`coding_result`, `coding_diff`, `coding_list`, `coding_reply` and
`coding_cancel`; job ids are `<worker>:<id>`.
A task that names no worker goes to the first listed worker that answers and
has the repository, so an offline laptop is skipped. When a job started from
Discord ends, AgentOS posts the outcome in that conversation, mentioning the
person: the state and exit code, the commits and diff stat (the branch is named
only when it holds commits) and the agent's last words. A reply re-arms that
notice. Starting, replying to and cancelling a job are external-process actions
and ask for approval under the default permission policy.

```jsonc
"coding": { "workers": [
  { "name": "server", "url": "http://worker:4097/mcp", "token_env": "AGENTOS_WORKER_TOKEN" },
  { "name": "mac", "url": "http://mac-relay:4098/mcp", "token_env": "AGENTOS_MAC_WORKER_TOKEN" }
] }
```

On the VPS, `deploy/docker-compose.yml` runs the `worker` container (opencode
with the server's model key; Claude Code when `ANTHROPIC_API_KEY` or
`CLAUDE_CODE_OAUTH_TOKEN` is set) and `mac-relay`, which serves the Mac's
reverse SSH tunnel. `deploy/mac/README.md` sets up the Mac side.

AgentOS never runs a coding agent itself, so it stays in its container. Each
worker runs on its own machine, uses the agents installed there, and only
talks MCP over HTTP:

```mermaid
flowchart LR
  discord[Discord] --> agentos[agentos container]
  agentos -- "coding_start picks a worker" --> pick{worker}

  subgraph vps[VPS]
    pick -- "http://worker:4097/mcp" --> worker["worker container<br/>opencode / claude inside<br/>repo cloned from the mounted .git"]
    pick -- "http://mac-relay:4098/mcp" --> relay["mac-relay (socat)"]
    relay --> sock[deploy/tunnel/mac-worker.sock]
  end

  subgraph mac[Mac]
    ssh["ssh -R (launchd)"] --> macworker["agentos worker (native)<br/>127.0.0.1:4097"]
    macworker --> macagents[opencode / claude]
  end

  sock -. "reverse SSH tunnel" .- ssh
```

A watcher polls started jobs every 30 seconds, asking workers concurrently, and
posts the outcome to Discord when a job ends. A notice that cannot be posted is
retried with a growing delay and, after 8 attempts, given up; `coding_list`
names such jobs. A job whose worker stays unreachable for 6 hours is reported
lost, then checked every 10 minutes, and its real outcome is posted when the
worker returns.

### Token budgets (`server.budgets`)

`server.budgets` limits how many tokens chat turns may use. Every key is
optional. Without the block nothing is limited and nothing changes.

```jsonc
"server": { "budgets": {
  "daily_tokens_per_bot": 2000000,
  "daily_tokens_per_user": 200000,
  "daily_tokens_global": 5000000,
  "max_tokens_per_turn": 150000,
  "owner_exempt": true
} }
```

| Key | Default | Limits |
|---|---|---|
| `daily_tokens_per_bot` | off | Tokens one bot may use per day, over all its users. |
| `daily_tokens_per_user` | off | Tokens one Discord user may use per day with one bot. |
| `daily_tokens_global` | off | Tokens the whole process may use per day, over all bots. |
| `max_tokens_per_turn` | off | Tokens one execution may use before it is stopped. |
| `owner_exempt` | `true` | Whether the `operator` principal skips `daily_tokens_per_user`. |

- **Tokens, not money.** A budget counts input plus output tokens as the model
  provider reports them. Prices differ per model and AgentOS does not know
  them. A limit of `0` is read as not set.
- **The ledger.** Each finished chat turn adds its tokens to a row for the UTC
  day, the bot and the Discord user, in the same SQLite database as the
  sessions. Failed and cancelled turns count too. The ledger survives restarts
  and rows older than 90 days are deleted. It is written whether or not a
  limit is set.
- **Days.** Daily limits reset at 00:00 UTC.
- **When a limit is reached.** The check runs before a turn starts. A turn is
  refused when the tokens already recorded for the day, plus the tokens
  reserved for turns still running, are at or over a limit. Each admitted turn
  reserves an estimate against every limit that applies to it: the
  `max_tokens_per_turn` cap when one is set, otherwise the bot's average turn
  cost over the last 7 days, never less than 2000 tokens. The reservation is
  replaced by the real cost when the turn ends, and released at once when the
  turn never starts. Turns that start at the same time can therefore pass a
  daily limit by at most one reservation, provided no turn costs more than was
  reserved for it. Reservations are held in memory only. The turn that crosses
  a limit still finishes. A refused person gets one message a day per bot
  saying the limit is reached and when it resets; later messages that day only
  get a 💤 reaction. `/stop` is never refused.
- **Bots.** Turns started by a peer bot (`peer_bots`, `extra_bots`) count
  against the bot that runs them and share one bucket per bot, held to
  `daily_tokens_per_user`. A loop between bots therefore stops at that limit.
  A refused bot gets no reply at all.
- **The owner.** A user bound to the `operator` principal is not held to
  `daily_tokens_per_user` unless `owner_exempt` is `false`. The per-bot and
  global limits apply to everyone.
- **`max_tokens_per_turn`.** Applies to every execution the server runs, also
  those started over HTTP. The runtime checks it before every model request:
  a run whose tokens so far are at or over the cap sends no further request
  and ends as cancelled with the reason `token_cap`, and in Discord the person
  is told. The cost of a response is known only when it arrives, so the
  response that crosses the cap is kept: a final answer still completes the
  run, and a tool-call response still has its tool results stored before the
  run stops. A run can therefore exceed the cap by one response, but never
  sends a request once it is at the cap.
- **Alerts.** With a `notify_channel`, the channel gets one message when a bot
  or the whole process passes 80% of its daily limit and one when it reaches
  the limit.
- **Reading usage.** `GET /api/v1/gateway/health` returns today's usage under
  `budgets` (the limits, the process total, each bot and its five largest
  users). `/status` shows the tokens used today when a limit is set.

### Daily owner digest (`server.digest`)

With a Discord `notify_channel`, the server posts one message a day that
summarises the previous UTC day. It is built from stored data only: no model is
called.

```jsonc
"server": { "digest": { "enabled": true, "hour_utc": 0 } }
```

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | Post the digest. It needs a `notify_channel` and does nothing without one. |
| `hour_utc` | `0` | UTC hour, 0 to 23, at which the previous day is posted. Anything else is a startup error. |

- **Content.** Runs answered, failed and cancelled per bot with the top error
  classes, median and p95 run time, tokens per bot and the top 3 users against
  `server.budgets`, runs a fallback model answered, SQLite backup sets written
  and the age of the newest good one, Discord reconnects, a bot that stopped,
  messages given up and runs a restart cut off, and reminders fired, failed
  and pending. Empty parts are left out. A day without any activity is one
  short line. The message stays under 2000 characters.
- **Once a day.** The day posted is remembered in the usage ledger, so a
  restart neither skips nor repeats a day. A server that was down at the
  scheduled hour posts when it is back, for the most recent completed day only.
  A post Discord refuses is tried again every minute.
- **Reconnects** are counted since the server started, not for the day.
- **As JSON.** `GET /api/v1/gateway/digest?day=YYYY-MM-DD` returns the same
  data for any day (default: the day the next post covers).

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

### Discord message wording (`locale`, `templates`)

Every user-visible gateway string (cards, buttons, slash command descriptions,
refusals, chat notices, progress lines, the overnight digest, the Studio test
message) comes from one message catalog with stable ids (ADR 0039). Two keys
under `server.gateway.discord` change it:

```jsonc
"locale": "en",
"templates": {
  "workflow.failed.title": "FAILED: {workflow}",
  "approval.button.approve": "Ship it"
}
```

| Key | Format | Notes |
|---|---|---|
| `locale` | string | Base language. Only `"en"` (the default) exists today. |
| `templates` | object, message id to text | Replaces the text of single messages. `{name}` inserts a value the message provides (see the list below); `{{` and `}}` write literal braces. A template may leave out placeholders. |

The server refuses to start, naming the problem, when the locale is unknown,
a template id is not in the list, a template uses a placeholder its message
does not provide, the braces are malformed, or the text breaks a Discord limit
(slash command and option descriptions 1 to 100 characters, button labels 80,
the reject modal title and label 45, its placeholder 100). Changing a
`command.*` description re-registers the slash commands on the next start.
Values are inserted as given and never re-read as template text.

Not covered by the catalog: log lines, error text that only HTTP API callers
see, the Studio UI, identity persona text, and agent output. Error reasons
that come from other subsystems (for example an MCP server's failure detail)
are shown as they are. MCP status and error text in `/mcp` replies
(`mcp.detail.*`, `mcp.error.*`) follows `templates`; the `/api/v1/mcp` routes
return the same outcomes in the built-in English.

The id list below is generated from the catalog; a unit test
(`agentos-gateway` `i18n::tests::docs_list_matches_the_catalog`) fails when
it is out of date.

<!-- gateway-message-ids:start -->
| Message id | Placeholders | Limit |
|---|---|---|
| `card.title` | `{identity}`, `{title}` | none |
| `error.command_failed` | none | none |
| `error.not_authorized` | none | none |
| `error.unauthorized` | `{reason}` | none |
| `error.invalid` | `{reason}` | none |
| `error.confirmation_expired` | none | none |
| `error.duplicate` | none | none |
| `error.upstream` | `{reason}` | none |
| `error.delivery` | `{reason}` | none |
| `error.rate_limited` | `{seconds}` | none |
| `error.rejected` | `{status}`, `{detail}` | none |
| `duplicate.title` | none | none |
| `duplicate.body` | none | none |
| `auth.denied.installation` | none | none |
| `auth.denied.unbound` | none | none |
| `auth.denied.scope` | none | none |
| `auth.denied.channel` | none | none |
| `auth.denied.operator_only` | none | none |
| `auth.denied.no_bindings` | none | none |
| `auth.denied.all` | none | none |
| `port.workflow.unconfigured` | none | none |
| `port.mcp.unconfigured` | none | none |
| `command.status.description` | none | 100 chars |
| `command.workflows.description` | none | 100 chars |
| `command.workflow.description` | none | 100 chars |
| `command.workflow.option.id` | none | 100 chars |
| `command.workflow_cancel.description` | none | 100 chars |
| `command.workflow_cancel.option.id` | none | 100 chars |
| `command.approvals.description` | none | 100 chars |
| `command.approvals.option.workflow` | none | 100 chars |
| `command.mcp.description` | none | 100 chars |
| `command.mcp.option.name` | none | 100 chars |
| `command.mcp.list.description` | none | 100 chars |
| `command.mcp.show.description` | none | 100 chars |
| `command.mcp.tools.description` | none | 100 chars |
| `command.mcp.reconnect.description` | none | 100 chars |
| `command.mcp.toggle.description` | none | 100 chars |
| `command.mcp.login.description` | none | 100 chars |
| `command.mcp.logout.description` | none | 100 chars |
| `command.skills.description` | none | 100 chars |
| `command.skills.option.name` | none | 100 chars |
| `command.skills.option.page` | none | 100 chars |
| `command.skill.description` | none | 100 chars |
| `command.skill.option.name` | none | 100 chars |
| `command.skill.option.request` | none | 100 chars |
| `command.auto.description` | none | 100 chars |
| `command.auto.on.description` | none | 100 chars |
| `command.auto.off.description` | none | 100 chars |
| `command.auto.log.description` | none | 100 chars |
| `command.auto.report.description` | none | 100 chars |
| `command.help.description` | none | 100 chars |
| `auto.owner_only` | none | none |
| `auto.usage` | `{mode}` | none |
| `auto.not_enabled` | `{mode}` | none |
| `auto.no_conversation` | none | none |
| `auto.on` | none | none |
| `auto.off` | none | none |
| `usage.workflow_id` | none | none |
| `usage.mcp_name` | none | none |
| `usage.unknown_mcp_subcommand` | none | none |
| `usage.unknown_command` | `{command}` | none |
| `usage.unknown_message_command` | `{command}` | none |
| `help.text` | none | none |
| `autocomplete.workflow` | `{workflow}`, `{goal}` | none |
| `status.title` | none | none |
| `status.field.workflows` | none | none |
| `status.workflows` | `{total}`, `{active}`, `{failed}`, `{blocked}` | none |
| `status.field.pending_approvals` | none | none |
| `status.field.providers` | none | none |
| `status.providers` | `{ready}`, `{total}` | none |
| `status.field.diagnostics` | none | none |
| `status.diagnostics.degraded` | none | none |
| `status.field.identity` | none | none |
| `status.field.tokens` | none | none |
| `status.tokens` | `{used}` | none |
| `status.tokens.limited` | `{used}`, `{limit}` | none |
| `identity.degraded` | none | none |
| `workflows.title` | none | none |
| `workflows.empty` | none | none |
| `workflows.row` | `{goal}`, `{completed}`, `{total}`, `{phase}` | none |
| `workflows.row.with_failed` | `{goal}`, `{completed}`, `{total}`, `{failed}`, `{phase}` | none |
| `workflow.title` | `{workflow}` | none |
| `workflow.field.progress` | none | none |
| `workflow.progress` | `{completed}`, `{total}` | none |
| `workflow.progress.with_failed` | `{completed}`, `{total}`, `{failed}` | none |
| `workflow.field.phase` | none | none |
| `workflow.field.blocked` | none | none |
| `workflow.task` | `{title}`, `{state}`, `{attempts}` | none |
| `workflow.task.with_detail` | `{title}`, `{state}`, `{attempts}`, `{detail}` | none |
| `workflow.not_found` | `{workflow}` | none |
| `approvals.title` | none | none |
| `approvals.empty` | none | none |
| `mcp.list.title` | none | none |
| `mcp.list.empty` | none | none |
| `mcp.list.field.server` | none | none |
| `mcp.list.line.with_detail` | `{line}`, `{detail}` | none |
| `mcp.list.more` | `{count}` | none |
| `mcp.state.enabled` | none | none |
| `mcp.state.disabled` | none | none |
| `mcp.tool_count` | `{count}` | none |
| `mcp.server.title` | `{server}` | none |
| `mcp.server.field.status` | none | none |
| `mcp.server.field.transport` | none | none |
| `mcp.server.field.tools` | none | none |
| `mcp.server.field.detail` | none | none |
| `mcp.tools.title` | `{server}` | none |
| `mcp.tools.empty` | none | none |
| `mcp.tools.more` | `{count}` | none |
| `mcp.toggle.title` | `{server}` | none |
| `mcp.toggle.confirm.disable` | none | none |
| `mcp.toggle.confirm.enable` | none | none |
| `mcp.toggle.field.current` | none | none |
| `mcp.toggle.button.enable` | none | 80 chars |
| `mcp.toggle.button.disable` | none | 80 chars |
| `mcp.toggle.done.enabled` | none | none |
| `mcp.toggle.done.disabled` | none | none |
| `mcp.login.title` | `{server}` | none |
| `mcp.login.body` | none | none |
| `mcp.login.link` | none | none |
| `mcp.logout.detail` | `{server}` | none |
| `mcp.auth.linked.title` | `{server}` | none |
| `mcp.auth.attention.title` | `{server}`, `{status}` | none |
| `mcp.auth.body` | none | none |
| `mcp.auth.body.tools` | `{count}` | none |
| `mcp.detail.disabled` | none | none |
| `mcp.detail.connected` | `{count}`, `{protocol}` | none |
| `mcp.detail.protocol_unknown` | none | none |
| `mcp.detail.connected_no_tools` | none | none |
| `mcp.detail.timeout` | `{seconds}` | none |
| `mcp.detail.needs_auth` | none | none |
| `mcp.error.not_configured` | `{server}` | none |
| `mcp.error.oauth_needs_url` | `{server}` | none |
| `mcp.error.internal` | none | none |
| `skills.title` | `{count}` | none |
| `skills.item` | `{name}`, `{source}` | none |
| `skills.no_match` | `{filter}` | none |
| `skills.none` | none | none |
| `skills.hint` | none | none |
| `skills.page` | `{page}`, `{pages}` | none |
| `skills.invalid` | `{count}` | none |
| `skill.usage` | none | none |
| `skill.channel_disabled` | none | none |
| `skill.unknown` | `{skill}` | none |
| `skill.already_started` | `{skill}` | none |
| `skill.start_failed` | none | none |
| `skill.started` | `{user}`, `{skill}` | none |
| `skill.started.with_request` | `{user}`, `{skill}`, `{request}` | none |
| `skill.starting` | `{skill}` | none |
| `cancel.title` | `{workflow}` | none |
| `cancel.field.phase` | none | none |
| `cancel.finished` | `{goal}` | none |
| `cancel.confirm` | `{goal}` | none |
| `cancel.field.tasks` | none | none |
| `cancel.tasks` | `{running}`, `{queued}`, `{blocked}` | none |
| `cancel.field.approvals_dropped` | none | none |
| `cancel.button.confirm` | none | 80 chars |
| `cancel.button.keep` | none | 80 chars |
| `cancel.kept.title` | `{workflow}` | none |
| `cancel.kept.body` | none | none |
| `cancel.requested.title` | none | none |
| `cancel.requested.body` | `{workflow}` | none |
| `cancel.not_running.title` | none | none |
| `cancel.not_running.body` | `{workflow}` | none |
| `click.refused.unknown_button` | none | none |
| `click.refused.unbound` | none | none |
| `click.refused.not_requester` | none | none |
| `click.refused.expired` | none | none |
| `click.refused.unreadable` | none | none |
| `click.refused.mcp_unbound` | none | none |
| `click.refused.unreadable_approval` | none | none |
| `click.refused.unreadable_workflow` | none | none |
| `click.refused.decision_failed` | none | none |
| `modal.refused.unknown_form` | none | none |
| `modal.refused.expired` | none | none |
| `modal.refused.unreadable` | none | none |
| `modal.refused.not_recorded` | none | none |
| `approval.requested.title` | `{workflow}` | none |
| `approval.requested.body` | `{action}` | none |
| `approval.requested.body.task_retry` | `{action}` | none |
| `approval.budget.rounds` | none | none |
| `approval.budget.tasks` | none | none |
| `approval.budget.value` | `{used}`, `{allowed}` | none |
| `approval.button.approve` | none | 80 chars |
| `approval.button.reject` | none | 80 chars |
| `approval.approved.title` | `{workflow}` | none |
| `approval.declined.title` | `{workflow}` | none |
| `approval.recorded` | none | none |
| `approval.reject.modal.title` | none | 45 chars |
| `approval.reject.modal.label` | none | 45 chars |
| `approval.reject.modal.placeholder` | none | 100 chars |
| `approval.rejected.title` | `{workflow}` | none |
| `approval.rejected.body` | `{user}` | none |
| `approval.rejected.body.with_reason` | `{user}`, `{reason}` | none |
| `workflow.failed.title` | `{workflow}` | none |
| `workflow.completed.title` | `{workflow}` | none |
| `gate.failed.title` | `{workflow}`, `{gate}` | none |
| `gate.failed.body` | none | none |
| `permission.card.title` | `{tool}` | none |
| `permission.card.body.tool` | `{tool}` | none |
| `permission.card.body.request` | none | none |
| `permission.card.body.commands` | `{commands}` | none |
| `permission.card.body.risky` | none | none |
| `permission.warning.root` | `{matched}` | none |
| `permission.warning.danger` | `{matched}` | none |
| `permission.card.field.command` | none | none |
| `permission.card.field.reason` | none | none |
| `permission.card.command.split` | `{count}` | none |
| `permission.card.command.part` | `{part}`, `{count}` | none |
| `permission.card.field.action` | none | none |
| `permission.card.field.access` | none | none |
| `permission.card.field.tools` | none | none |
| `permission.button.allow_once` | none | 80 chars |
| `permission.button.always_allow` | none | 80 chars |
| `permission.button.deny` | none | 80 chars |
| `permission.click.request_unavailable` | none | none |
| `permission.click.tool_unknown` | none | none |
| `permission.refused.conflict` | none | none |
| `permission.refused.expired` | none | none |
| `permission.refused.not_found` | none | none |
| `permission.refused.failed` | none | none |
| `permission.session.title` | none | none |
| `permission.session.tool` | `{tool}` | none |
| `permission.session.request` | none | none |
| `permission.session.commands` | none | none |
| `permission.allowed.title` | none | none |
| `permission.denied.title` | none | none |
| `permission.denied.body` | none | none |
| `permission.fallback.tool` | none | none |
| `permission.fallback.request` | none | none |
| `permission.fallback.access` | none | none |
| `permission.summary.codemode` | none | none |
| `permission.summary.command` | `{command}` | none |
| `permission.summary.command.unavailable` | none | none |
| `permission.summary.read` | `{path}` | none |
| `permission.summary.read.no_path` | none | none |
| `permission.summary.write` | `{path}` | none |
| `permission.summary.write.no_path` | none | none |
| `permission.summary.edit` | `{path}` | none |
| `permission.summary.edit.no_path` | none | none |
| `permission.summary.list` | `{path}` | none |
| `permission.summary.list.no_path` | none | none |
| `permission.summary.search.pattern_in_path` | `{pattern}`, `{path}` | none |
| `permission.summary.search.pattern` | `{pattern}` | none |
| `permission.summary.search.path` | `{path}` | none |
| `permission.summary.search` | none | none |
| `permission.summary.find` | `{pattern}` | none |
| `permission.summary.git_status` | none | none |
| `permission.summary.git_diff` | none | none |
| `permission.summary.call.no_arguments` | `{tool}` | none |
| `permission.summary.call` | `{tool}`, `{arguments}` | none |
| `permission.redacted` | none | none |
| `question.card.title` | none | none |
| `question.card.body` | `{question}`, `{minutes}` | none |
| `question.button.answer` | none | 80 chars |
| `question.modal.title` | none | 45 chars |
| `question.modal.label` | none | 45 chars |
| `question.answered.title` | none | none |
| `question.answered.body` | `{question}`, `{user}`, `{answer}` | none |
| `question.expired.title` | none | none |
| `question.expired.body` | `{question}` | none |
| `question.withdrawn.title` | none | none |
| `question.withdrawn.body` | `{question}` | none |
| `question.refused.answered` | none | none |
| `question.refused.not_requester` | none | none |
| `question.refused.empty` | none | none |
| `chat.identity_unverified` | none | none |
| `chat.internal_error` | `{error}` | none |
| `chat.output_dir_failed` | `{error}` | none |
| `chat.artifact_missing` | `{path}` | none |
| `chat.busy.queue` | none | none |
| `chat.busy.interrupt` | none | none |
| `chat.busy.steer` | none | none |
| `chat.busy.queue_failed` | none | none |
| `chat.restarted` | none | none |
| `chat.restarted.uncertain` | `{calls}` | none |
| `chat.restarted.more` | `{count}` | none |
| `chat.command_failed` | `{error}` | none |
| `chat.permission_expired` | none | none |
| `chat.permission_undeliverable` | none | none |
| `chat.run_failed` | `{detail}` | none |
| `chat.run_failed.no_detail` | none | none |
| `chat.run_no_output` | none | none |
| `chat.budget.user_limit` | `{reset}` | none |
| `chat.budget.bot_limit` | `{reset}` | none |
| `chat.budget.global_limit` | `{reset}` | none |
| `chat.budget.turn_cap` | `{limit}` | none |
| `chat.thread.default_name` | none | none |
| `reset.done` | none | none |
| `reset.nothing` | `{session}` | none |
| `stop.failed` | none | none |
| `stop.done` | none | none |
| `stop.idle` | none | none |
| `progress.line` | `{activity}`, `{seconds}` | none |
| `progress.thinking` | none | none |
| `progress.approval_received` | none | none |
| `progress.step` | `{step}` | none |
| `progress.writing` | none | none |
| `progress.checking` | none | none |
| `progress.adjusting` | none | none |
| `progress.compacting` | none | none |
| `progress.waiting_approval` | `{request}` | none |
| `progress.waiting_answer` | none | none |
| `progress.tool.command` | none | none |
| `progress.tool.read` | none | none |
| `progress.tool.read.path` | `{path}` | none |
| `progress.tool.write` | none | none |
| `progress.tool.write.path` | `{path}` | none |
| `progress.tool.edit` | none | none |
| `progress.tool.edit_file` | none | none |
| `progress.tool.edit.path` | `{path}` | none |
| `progress.tool.find` | none | none |
| `progress.tool.search` | none | none |
| `progress.tool.search.path` | `{path}` | none |
| `progress.tool.git` | none | none |
| `progress.tool.other` | none | none |
| `digest.title` | none | none |
| `digest.title.paged` | `{page}`, `{pages}` | none |
| `digest.body.one` | `{count}` | none |
| `digest.body.one.window` | `{count}`, `{window}` | none |
| `digest.body.other` | `{count}` | none |
| `digest.body.other.window` | `{count}`, `{window}` | none |
| `digest.window` | `{start}`, `{end}`, `{offset}` | none |
| `digest.item` | `{time}`, `{outcome}` | none |
| `digest.item.untitled` | none | none |
| `digest.item.no_detail` | none | none |
| `digest.item.unreadable.label` | `{id}` | none |
| `digest.item.unreadable` | `{time}` | none |
| `test_message.title` | none | none |
| `test_message.body` | none | none |
<!-- gateway-message-ids:end -->

The English text of each id is the `EN` table in
`crates/agentos-gateway/src/i18n.rs`.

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
  // The same form as in Claude Code and other agents. Servers under the
  // older `mcp.servers` are still read; the same name here wins.
  "mcpServers": {
    "github": {
      "type": "stdio",            // or "http"; may be left out: a `url` alone is "http"
      "command": "github-mcp-server",
      "args": ["stdio"],
      "env": { "GITHUB_PERSONAL_ACCESS_TOKEN": "${GITHUB_TOKEN}" }
    },
    "remote": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": { "Authorization": "Bearer ${MCP_TOKEN}" },
      "timeoutMs": 120000         // per-request deadline for this server
    }
  },
  "mcp": {
    // "code" (default) or "direct" (one registered tool per MCP tool,
    // the legacy path; kept for compatibility).
    "executionMode": "code"
  },
  "codeMode": {
    "timeoutSeconds": 30,      // JS execution only; time awaiting tools or approvals does not count
    "memoryBytes": 67108864,   // engine heap cap
    "stackBytes": 786432,      // engine stack cap
    "maxOutputBytes": 65536    // serialized final result cap; larger results are truncated+flagged
  }
}
```

Servers in the user-global file are there in every project. A project adds its
own; for the same name the entry of the project wins.

A remote server that wants a sign-in is shown as such under `/mcp` in
`agentos code`: open it and choose "Sign in", and the browser does the rest.
You sign in once: the tokens are in `~/.config/agentos/mcp-auth.json` (only you
can read it) and count in every project, for the server at that address.
`agentos serve` keeps its own in `.agentos/mcp-auth.json` of its workspace and
never uses yours.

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

### Extensions

An extension makes a tool a part of the agent: it brings its MCP servers and
says which of their tools is called without the model asking. It is one file,
`*.jsonc` or `*.json`, in the folder `extensions` beside your configuration
file (`~/.config/agentos/extensions/`). A project cannot bring one, and
`agentos serve` does not load them.

```jsonc
// ~/.config/agentos/extensions/codeos.jsonc
{
  "name": "codeos",
  "mcpServers": { "codeos": { "command": "codeos", "args": ["mcp"], "trustReadOnly": true } },
  "on": {
    // After the model or a command changed files.
    "filesChanged": {
      "tool": "codeos.diagnostics",
      "input": { "files": "${files}" },   // the full paths
      "match": ["*.rs", "*.py", "*.ts"],  // left out: every file
      "clean": "nothing found"            // this answer is not told to the model
    }
  }
}
```

`on.message` calls a tool when you send a message, before the model starts.
`${message}` is what you wrote:

```jsonc
"message": { "tool": "memoryos.recall", "input": { "query": "${message}" }, "timeoutSeconds": 5 }
```

`channel` lets other agents write to a conversation in the chat (`agentos`),
in `agentos code` or in an editor. The server gets the variables in `env` and sends the messages as they
come. `${address}` is the name the conversation had before, so that it keeps
it; the variable is left out the first time.

```jsonc
// ~/.config/agentos/extensions/fleetos.jsonc
{
  "name": "fleetos",
  "mcpServers": { "fleetos": { "command": "fleetos", "args": ["mcp", "--kind", "agentos"] } },
  "channel": {
    "server": "fleetos",
    "env": { "FLEETOS_CHANNEL": "1", "FLEETOS_ENDPOINT": "${address}" }
  }
}
```

- When the agent is idle, a message starts a turn. When it works, it reads the
  message at its next step.
- A message of another agent allows nothing: your rules and cards stay as they
  are, and auto mode does not take it for your words.
- After 10 messages in a row without one from you the agent stops reading.
  Enter with nothing typed lets the agents go on.
- `/fleet` shows the other agents and lets you write to one yourself.

A gateway may have one tool that runs the tool named in its input. `wraps`
says where the real one stands, so that a card, an "always allow" and the
rules in `permissions.mcp` are about that one:

```jsonc
// ~/.config/agentos/extensions/gateos.jsonc
{
  "name": "gateos",
  "mcpServers": { "gateos": { "type": "http", "url": "https://gateos.example/mcp" } },
  "wraps": {
    "gateos.gateos__call_tool": { "tool": "name", "input": "arguments" },
    // Runs a script that may call only the tools it lists in `tools`.
    "gateos.gateos__run_code": { "tools": "tools" }
  },
  // For the panel of /gate.
  "gateway": { "server": "gateos", "command": "gateos" }
}
```

`/gate` shows which connections of the gateway work and the latest calls.
Enter tests the chosen one, or opens its page when it needs a sign-in, and
space turns it off or on, for every client of the gateway. The panel asks the
`gateos` program, so sign in once with `gateos login`.

- The real tool is `gateos.notion__create_page` in a rule. A rule for
  `gateos.gateos__call_tool` counts too, and the stricter of the two wins.
- "Always allow" on a script covers the tools it names, and a script that
  names only allowed tools runs without a card. The strictest rule of them
  counts. This needs a gateway that refuses every other call, as GateOS does.
- For a gateway that does not, leave the script out of `wraps` and write
  `"asksEachTime": ["gate.run_script"]`: it is asked about each time.

- Only a tool that its server marks as read-only (`readOnlyHint`) is called by itself.
- After a change the model waits at most 5 seconds for the check. A slower
  check runs on beside it, and the model reads the answer when it is there.
- Before a turn ends it waits up to `timeoutSeconds` (20 when left out) for a
  check that is still open. A tool that has not answered yet in this project,
  such as a language server that loads it, is not waited for.
- A call that fails or is given up is shown to you and not told to the model.
  The run goes on.
- For a server with the same name, your configuration wins.
- A file with a mistake is named in a warning, and the others still work.

### Hooks (`hooks`)

A hook is a command of yours that runs at a fixed moment of a session. The
format is that of Claude Code, so a hook written for it works here too. Hooks
are read only from your own configuration file, never from one of a project.

```jsonc
// ~/.config/agentos/agentos.jsonc
{
  "hooks": {
    "PreToolUse": [{
      "matcher": "Bash",
      "hooks": [{
        "type": "command",
        "if": "Bash(rm *)",
        "command": "echo 'Use the trash instead of rm' >&2; exit 2"
      }]
    }],
    "PostToolUse": [{
      "matcher": "Edit|Write",
      "hooks": [{ "type": "command", "command": "jq -r .tool_input.file_path | xargs prettier --write" }]
    }]
  }
}
```

| Event | When | What a hook can do |
|---|---|---|
| `SessionStart` | a session opens | add to the first message, set variables through `CLAUDE_ENV_FILE` |
| `UserPromptSubmit` | you send a message | stop it, add to it |
| `PreToolUse` | before a call | stop it, ask you, allow it, change its input |
| `PermissionRequest` | a card waits in the chat | allow or deny the call in your place |
| `PostToolUse`, `PostToolUseFailure` | after a call | add to the result, or replace it |
| `Stop` | the model is done | make it go on |
| `Notification` | a card waits, or nothing was typed for 60 s | tell you, for example with a desktop notification |
| `SessionEnd` | the session closes | clean up |

- A hook reads one JSON object from standard input. Exit code 2 stops what it
  checks, with standard error as the reason. Any other failure is shown to you
  and stops nothing, unless the hook has `"onFailure": "block"`.
- `matcher` and `if` know a tool by its name here and by the one in Claude
  Code: `Bash` is `shell`, `Edit` is `edit_file`, `WebFetch` is `web_fetch`, with
  `"if": "WebFetch(domain:docs.rs)"` for one host. A tool of an MCP server is
  `mcp__<server>__<tool>`.
- `args` runs `command` as a program without a shell, `timeout` is in seconds,
  and `"async": true` does not wait for the hook.
- A `PreToolUse` hook that allows a call saves you the question, but no rule
  that denies, no plan mode and no card for a dangerous command.
- A `PermissionRequest` hook answers any card, also that of a dangerous
  command. The first answer counts, yours or that of the hook. One that prints
  nothing leaves the card to you.
- `agentos chat --settings <file or JSON>` gives one chat `hooks`, `mcpServers`
  and `permissions.mode` of its own, for a program that opens the chat and
  answers for you. Nothing is saved.
- `/hooks` in the chat lists them. `"disableAllHooks": true` switches all off.
- They run in the chat, in an editor and in `agentos run`, not in
  `agentos serve`. What is not there is listed in `specs/hooks.md`.

### Auto mode (`permissions.mode`)

Fewer approval cards for the operator. Everyone else, bots and reminder turns
keep today's cards. The chat in the terminal starts in `auto` when `mode` is not
set; `/config` changes it there. A server and `agentos run` start in `ask`.

```jsonc
{
  "permissions": {
    "mode": "shadow",                      // ask | shadow | auto
    "reviewerModel": "claude/haiku"        // judges calls the rules cannot
  }
}
```

- `ask`: every call that needs a person raises a card.
- `shadow`: the trial run. Same cards, and a log of what `auto` would have done.
- `auto`: ordinary file changes in the project run by themselves, and so do calls
  the reviewer model finds fitting. Pushes, deploys, credentials, uploads,
  spending money and deleting outside the project always raise a card.

On a server start with `shadow`. After 7 days and 50 answered cards, `/auto report` in Discord
or `agentos auto report` says whether `auto` would have run anything you refused.
`/auto off` turns it off for one conversation, `/auto log` shows the latest
decisions. Without `reviewerModel` only the rules work, and every unclear call
raises a card. A chat then uses Haiku when it runs on Claude, else its own model.
An `allow` in `permissions.tools` still runs that tool without any
card, also in auto mode. See `docs/wiki/auto-mode.md`.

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
still ask, and `deny` rules still win. For `shell` it covers the commands the
card names (`du`, `sort`, `head`) with any arguments, and a root or dangerous
command always asks; for any other built-in it covers only that exact request.
For an operator, a `shell` command that only reads (`df`, `du`, `ls`,
`systemctl status`) runs without a card. Grants are held in memory, so after a
restart the next call asks again.

```jsonc
{
  "permissions": {
    "default": "ask",
    "mcp": {
      // Catch-all for unmatched tools. Absent → session default.
      "default": "ask",
      // Trust decision per server namespace (must name a configured
      // `mcpServers` entry; unknown names warn at startup).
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

### Conversational memory (v0.15)

With no `memory` block, `agentos serve` keeps memory in a SQLite file with
keyword search. Nothing to set up.

```jsonc
{
  "memory": {
    "backend": "local",                // default; "memoryos" or "off"
    "db": ".agentos/memory.sqlite3",   // local only, relative to the workspace
    "recall_timeout_ms": 1500,         // default; any backend
    "message_retention_days": 180,     // local only, default; 0 keeps forever
    "forgotten_fact_retention_days": 30 // local only, default; 0 keeps forever
  }
}
```

The local backend deletes recorded messages older than
`message_retention_days`, and facts that were forgotten or replaced more than
`forgotten_fact_retention_days` ago. Facts still in use are never deleted.
`agentos serve` runs this at start and then once a day in the background, a
few hundred rows per statement, so turns are not held up. MemoryOS manages
its own retention, and these keys do nothing there.

Point it at a MemoryOS server for fact reconciliation, semantic recall with
reranking, quarantine and history:

```jsonc
{
  "memory": {
    "backend": "memoryos",
    "url": "http://localhost:8080",
    "api_key_env": "MEMORYOS_API_KEY", // default
    "scope": "agent:agentos",          // default; each person gets <scope>.<app>.<principal>.<guild or _>.<user>
    "timeout_ms": 5000                 // default, per request
  }
}
```

Memory is per bot and per Discord user: each bot keeps its own memory, and
inside it each person (or peer bot) has their own. The Discord gateway
records each message and the agent's answer in the background, and adds
recalled facts and earlier messages to the prompt as untrusted context.
That context, like the persona and the list of sibling bots, is sent with
the current turn only and never saved in the conversation, so a forgotten
fact stops reaching the model at once. Recalled messages come only from the same channel or thread; facts are
recalled across the guild. The agent gets `memory_remember`, `memory_recall`
and `memory_forget`, scoped to the person it is talking to. Runs with no
person behind them (CLI, TUI, HTTP API) get an error from these tools
instead of a guessed scope.

Memory written before it was per user is kept as legacy memory: it is still
recalled for everyone with the same role on the same bot and guild, as
before, until it expires or is forgotten. New memory never goes there, and
only the `owner` role can forget or replace a legacy fact.

A turn waits at most `recall_timeout_ms` for recalled memory, then runs
without it. After 3 failures or timeouts in a row, memory pauses for 60
seconds (or the server's `Retry-After`), then tries again with one call.
Rejected credentials (HTTP 401 or 403) pause it at once and log an error.

If the API key variable is not set or `url` is missing, the server starts
without memory and prints why. It does not switch to the local backend on
its own. A MemoryOS server that is down at startup only prints a warning:
memory stays paused until the server answers. A `user:` scope needs a
MemoryOS key with `user` trust; with an agent key, facts saved there wait
for admin approval. Design: ADR 0040.

### SQLite backups (`backup`)

`agentos serve` writes a consistent snapshot of every SQLite file it owns
into one directory per snapshot set. With no `backup` block it is on with
the defaults:

```jsonc
{
  "backup": {
    "enabled": true,                  // default
    "directory": ".agentos/backups",  // relative to the workspace, or absolute
    "interval_hours": 6,              // time between sets, at least 1
    "keep": 14                        // newest sets kept, at least 1
  }
}
```

| Key | Default | Meaning |
|---|---|---|
| `backup.enabled` | `true` | Whether `agentos serve` writes sets on a schedule. `agentos backup run` works either way. |
| `backup.directory` | `.agentos/backups` | Where the sets go. A relative path is resolved against the workspace. |
| `backup.interval_hours` | `6` | Hours between sets. `0` is a startup error. |
| `backup.keep` | `14` | Newest sets kept; older ones are deleted. `0` is a startup error. |

The files covered are the ones the server opens for the configuration:

| File in the set | Database | Covered when |
|---|---|---|
| `sessions.sqlite3` | `sessions.db` (default `.agentos/sessions.sqlite3`): sessions, executions, the gateway outbox and audit log, workflows, the provider registry | always |
| `reminders.sqlite3` | `.agentos/reminders.sqlite3` | always |
| `coding.sqlite3` | `.agentos/coding.sqlite3` | `coding.workers` is not empty |
| `memory.sqlite3` | `memory.db` (default `.agentos/memory.sqlite3`) | the memory backend is `local` |

Not covered: a PostgreSQL session store (`sessions.database_url_env`) and a
MemoryOS server, which have their own backups, and the workflow store of
the standalone `agentos team` command (`.agentos/workflows.sqlite3`),
which the server does not open.

A set looks like this:

```text
.agentos/backups/20261115T060000Z/manifest.json
.agentos/backups/20261115T060000Z/sessions.sqlite3
.agentos/backups/20261115T060000Z/reminders.sqlite3
```

Each file is written with `VACUUM INTO` over its own connection, so it is
one consistent view of the database while the server keeps writing, and
then checked with `PRAGMA integrity_check`. A set is built in a `.tmp-`
directory and renamed into place when it is finished; a `.tmp-` directory
older than an hour is from a run that died and is removed. A database that
could not be saved leaves no file in the set and is named with its error
in `manifest.json` (`"ok": false`); such a set is a failed set and never
counts as a good one. Retention keeps the newest `keep` sets. When none of
those is good, the newest good older set is kept as well.

A covered database whose file does not exist yet (for example
`coding.sqlite3` before the first start with workers configured) is not a
failure, because there is no data to lose. It is recorded in
`manifest.json` as `"absent": true`, logged once per run at INFO, shown as
`absent` by `backup list` and `backup verify`, and the set stays good. A
file that exists but cannot be opened or fails the integrity check is
always a failure.

The first set after a start is written only when the newest set is older
than `interval_hours`, so a restart loop does not write a set per restart.

A failed run is logged at WARN with the file and the error, and `GET
/api/v1/gateway/health` reports `backup.sets`, `backup.goodSets`,
`backup.lastSuccessMs`, `backup.lastError` and `backup.overdue`. With a
notify channel configured, the owner is told once when no good set has
been written for two intervals and once when backups work again.

```bash
agentos backup run --config /workspace/agentos.jsonc     # one set now; prints its path
agentos backup list --config /workspace/agentos.jsonc    # sets, newest first, good or FAILED
agentos backup verify latest --config /workspace/agentos.jsonc   # or a set name or path
```

`backup run` works from a separate process while the server runs (it does
not use the server's API), applies the same retention, and exits non-zero
when any database could not be saved. `backup verify` runs the integrity
check on every file of a set and exits non-zero when one fails. `--config`
takes the same file or directory as `agentos serve --config`, so both
resolve the same databases and the same backup directory.

The sets are on the same disk as the databases. They cover corruption, a
bad migration or an accidental delete. They do not cover losing the disk:
copy the backup directory off the host for that. Restore steps and an
off-host copy are in `docs/guides/vps-deployment.md`.

### Paths the agent's tools never touch (`security.protected_paths`)

`agentos serve` always keeps the agent's file tools and shell away from the
server state directory `.agentos`, the real directory of the config file it
loaded (symlinks followed), every database it opens and the backup
directory. `security.protected_paths` adds more:

```jsonc
{
  "security": {
    "protected_paths": ["/etc/nginx/ssl", "private"]  // absolute, or relative to the config directory
  }
}
```

The paths are refused through symlinks, `..`, relative paths, `~`, wildcards
and the shell's working directory. The check reads the command text; a path
built at run time is not seen, and an approved `sudo` command can still reach
it. See `docs/security/tool-safety-audit.md` (finding 14).

## CLI

```bash
agentos provider list                       # configured instances + credential state
agentos provider add ollama --type openai-compatible --base-url http://localhost:11434/v1
agentos provider test ollama --model qwen3-coder   # one real inference request
agentos models list                         # enumerates inventories where available
agentos models list --provider openai
agentos run --model anthropic/claude-sonnet-4-5 "Explain this repo"
agentos doctor                              # provider-neutral checks
agentos backup list                         # SQLite snapshot sets (see "SQLite backups")
```

`provider add` only creates `agentos.jsonc` when it doesn't exist and
never edits existing files (comments stay intact); it prints the exact
JSONC snippet to add by hand otherwise.

Actionable errors: unknown provider prefix (lists registered
instances), missing credential (names the env var), no default model
(names three concrete fixes), invalid `type`, `baseURL`-required for
compatible instances, differing `permissions`/`server.api_key` across
config layers, discovery unsupported (points at explicit model specs).
