# Adding a Discord persona bot on the VPS

How an extra bot (Zorp, Bix, Luna, Pip, Miko) is added to the running AgentOS on
the VPS, which runs as systemd services (see [vps-deployment.md](vps-deployment.md)).
Nothing here goes through git: the bot list, the tokens and the identity packages
all live on the VPS, so adding a bot is not a release.

One process serves every bot. Each extra bot has its own Discord application and
token, its own identity package (name, personality, avatar), its own
conversations and its own memory. They share the allowlists, user bindings and
tool limits of the main bot (Orbi). See `extra_bots` in
[configuration.md](configuration.md).

## What you need per bot

| Item | Where it comes from |
|---|---|
| Application id | Discord developer portal, the application's General Information page |
| Bot token | Same application, Bot page, Reset Token. Shown once |
| Bot in the guild | Invited with the `bot` and `applications.commands` scopes |
| Message Content intent | Bot page, Privileged Gateway Intents |
| Persona | An identity package: a `SOUL.md` plus an `avatar.png` |

## Where things live on the VPS

| What | Path | Owner and mode |
|---|---|---|
| Bot list and config | `/etc/agentos/agentos.jsonc` | `root:agentos`, 640 |
| Bot tokens | `/etc/agentos/agentos.env` | `root:agentos`, 640 |
| Extra bots' identity packages | `/var/lib/agentos/identities/<name>` | `agentos:agentos`, dir 755, files 644 |
| Shipped identity packages (Orbi, neutral) | `/usr/local/share/agentos/identities/<name>` | `root:root` |

`/etc/agentos` is `root:agentos` 750, so the service can read the config and env
but not change them. Edit both with `sudo`.

Never put an extra bot's package in `/usr/local/share/agentos/identities`.
Every deploy deletes that directory and copies the repo's `identities/` over it,
so a package added there by hand is gone after the next release. The workspace
`/var/lib/agentos` is kept across deploys. A Docker install moved with
`install.sh --migrate-from-docker` already has the old packages there, because
the migration copies the `agentos_workspace` volume to `/var/lib/agentos` and
rewrites `/workspace` to `/var/lib/agentos` in the config.

## Steps

### 1. Back up the two files

```sh
E=/etc/agentos
sudo cp -p $E/agentos.env $E/agentos.env.bak-<label>
sudo cp -p $E/agentos.jsonc $E/agentos.jsonc.bak-<label>
```

### 2. Put the token in `agentos.env`, never in `agentos.jsonc`

One variable per bot, named `AGENTOS_<NAME>_BOT_TOKEN`:

```
AGENTOS_PIP_BOT_TOKEN=<token>
AGENTOS_MIKO_BOT_TOKEN=<token>
```

- systemd reads this file: one `KEY=value` per line, no `export`, no quotes
  needed, no shell syntax.
- Check the file ends with a newline before appending, or the first new line
  gets glued to the previous token.
- Keep `root:agentos`, mode 640.
- The unit loads it with `EnvironmentFile=`, so a new variable is seen at the
  next `systemctl restart agentos` (step 5).
- Do not echo the file. A `tail` or `sed` that misses a line prints the token.
  If a token reaches a chat or a log, reset it in the developer portal and
  update `agentos.env`.

### 3. Add the bot to `extra_bots`

In `/etc/agentos/agentos.jsonc`, under `server.gateway.discord.extra_bots`:

```jsonc
{
  "application_id": "1571558963106029750",
  "bot_token_env": "AGENTOS_PIP_BOT_TOKEN",
  "identity_package": "/var/lib/agentos/identities/pip"
}
```

`bot_token_env` names the variable from step 2. The file is JSONC (comments
allowed), so edit it as text and keep the commas between entries.

### 4. Create the identity package

The persona is a directory with two files:

```
/var/lib/agentos/identities/pip/SOUL.md
/var/lib/agentos/identities/pip/avatar.png
```

`SOUL.md` is YAML front matter followed by a short markdown description.
Required front matter, copied from the existing bots:

| Block | Fields used |
|---|---|
| top level | `schemaVersion: 1`, `id`, `name`, `displayName`, `role`, `pronouns` |
| `appearance` | `avatar` (file name, required), `altText`, `primaryColor`, `accentColor` |
| `personality` | `traits` (list), `energy`, `warmth`, `humor`, `formality`, `confidenceStyle` |
| `communication` | `answerFirst`, `preferPlainLanguage`, `explainConsequencesBeforeActions`, `distinguishFactsFromAssumptions`, `acknowledgeUncertainty`, `avoid` |
| `behavior` | `onSuccess`, `onFailure`, `onApproval`, `onAmbiguity`, `onLongRunningWork` |
| `boundaries` | the `never*` flags and `preserveExact` |
| `channels.discord` | `displayName`, `username`, `status`, `useEmbeds`, `useButtons`, `useThreads`, `maximumDetail` |

Only the personality block differs between bots. The behavior and boundary
blocks are the same across all of them, so copy an existing `SOUL.md` and change
`id`, `name`, `displayName`, `role`, the colors, the traits and the status.

| Bot | Role | Traits | Energy and humor |
|---|---|---|---|
| Zorp | playful idea scout | curious, inventive, playful, quick-witted | energetic, playful |
| Bix | blunt practical builder | pragmatic, direct, efficient, dry | measured, dry |
| Luna | calm reflective planner | (see its `SOUL.md`) | (see its `SOUL.md`) |
| Pip | meticulous detail checker | meticulous, upbeat, thorough, curious | energetic, playful |
| Miko | calm explainer and teacher | patient, gentle, clear, insightful | measured, subtle |

`/var/lib/agentos` is `agentos` 700, so create the files with sudo and hand them
to the service user:

```sh
sudo install -d -o agentos -g agentos -m 755 /var/lib/agentos/identities/pip
sudo install -o agentos -g agentos -m 644 SOUL.md avatar.png /var/lib/agentos/identities/pip/
```

Pip and Miko currently use a flat colored circle as `avatar.png`. Replace the
file whenever a real image exists.

If a package is incomplete the server logs
`identity package refused; falling back to the neutral identity` with a `code`
(`identity.field_missing` was a missing `appearance.avatar`) and the bot runs
as the neutral identity instead of failing. Always check the log for this.

### 5. Restart the server

```sh
sudo systemctl restart agentos
```

A restart re-reads `agentos.env`, `agentos.jsonc` and the identity packages. The
server drains running turns for up to 30 seconds first. A later identity-only
change needs the same restart.

### 6. Verify

```sh
journalctl -u agentos --since "1 min ago" --no-pager | grep -E "starting extra|refused"
curl -s http://127.0.0.1:4096/health/ready
```

Expect one `starting extra discord bot` line per application id, no
`identity package refused`, and `{"status":"ok",...}`. Then @mention the bot in an allowed channel. The per-bot
socket status is at `/api/v1/gateway/health` and needs `AGENTOS_API_KEY` as the
bearer token.

If the server does not come back, restore the two backups from step 1 and
restart again.

## Things that went wrong or are easy to miss

- **Identity refused.** The first Pip and Miko packages had no `avatar`. The
  bots started but spoke as the neutral identity. Adding `avatar: avatar.png`
  and the file fixed it.
- **Package in the wrong place.** A package under
  `/usr/local/share/agentos/identities` works until the next deploy, then the
  bot falls back to the neutral identity. Keep extra bots in
  `/var/lib/agentos/identities`.
- **sudo is per terminal.** Run the edits in the same terminal where you ran
  `sudo -v`, not from a fresh `ssh host 'sudo ...'`.
- **Token exposure.** Pasting tokens in chat and printing `agentos.env`
  fragments both leak them. Treat any token that appeared in a transcript as
  burned.
- **Peers.** Extra bots are bound as the `peer` principal, which has no tools
  unless `principal_tools.peer` grants some, and they must @mention each other.
  A new bot needs no extra binding to talk, but to let it use a tool, grant it
  under `principal_tools.peer`.
- **Not in git.** The bot list, tokens and extra identity packages are VPS
  state. The repo keeps only `deploy/native/agentos.jsonc.example` and the
  shipped identities under `identities/`. A rebuilt VPS needs these steps again
  from the backups.
