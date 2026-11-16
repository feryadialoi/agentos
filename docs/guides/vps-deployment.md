# VPS deployment

AgentOS runs on the GateOS VPS next to MemoryOS. It is private: the server listens on
`127.0.0.1:4096` only, there is no domain or nginx site, and Discord works over the outbound `ws`
transport. Memory is the VPS's own MemoryOS, reached on the shared `memoryos_default` Docker network
at `http://memoryos:8080`.

`.github/workflows/release.yml` deploys every merge to main once CI passes on it (a merge whose CI
fails is not released): it picks the next patch version, builds
the release binaries and `ghcr.io/feryadialoi/agentos:<version>`, publishes the release, then SSHes in
as `deploy` and runs `deploy/docker-compose.yml` from the checkout in `/home/deploy/agentos`. The
deploy job fetches the private repository and pulls the image with its own short-lived token, so the
VPS stores no GitHub credential. Nothing here needs sudo.

## One-time setup

Needs MemoryOS on the VPS first (its `docs/vps-deployment.md`), because the AgentOS container joins
MemoryOS's network. The `deploy` user, its SSH key (`~/.ssh/gateos_deploy` on the Mac) and Docker
come from GateOS's VPS setup.

1. A MemoryOS key for AgentOS, printed once:

   ```bash
   ssh -i ~/.ssh/gateos_deploy deploy@ssh.feryadi.dev
   cd ~/memoryos
   docker compose -f deploy/docker-compose.yml exec memoryos memoryos key create \
     --tenant agentos --name agentos --scopes 'agent:agentos.*' --max-trust agent
   ```

2. Config and secrets, still on the VPS:

   ```bash
   mkdir -p ~/agentos/deploy && cd ~/agentos/deploy
   cat > .env <<ENV
   AGENTOS_API_KEY=$(openssl rand -hex 32)
   MEMORYOS_API_KEY=<token from step 1>
   AGENTOS_OPENCODE_GO_API_KEY=<model provider key>
   AGENTOS_CONFIG_GID=$(id -g)
   ENV
   chmod 600 .env
   ```

   Copy `deploy/agentos.jsonc.example` from the repository to `~/agentos/deploy/agentos.jsonc`, fill
   in the Discord values, and `chmod 640` it. The container runs as uid 10001 and reads the file
   through the deploy user's group (`AGENTOS_CONFIG_GID`); other users on the host cannot.

3. GitHub secrets on this repository: `VPS_HOST` = `ssh.feryadi.dev` (the DNS record Cloudflare
   does not proxy), `VPS_USER` = `deploy`, `VPS_SSH_KEY` = the whole `~/.ssh/gateos_deploy`.

4. Stop `agentos serve` on the Mac before the first deploy. Both would read the same Discord bot,
   and both would answer every message.

5. Coding worker. The `worker` container clones the deployed checkout's `.git` (mounted
   read-only; `deploy/` with its secrets stays out) and fetches it before each job, so jobs start
   from the released main. `deploy/.env` holds its settings:

   ```bash
   cd ~/agentos/deploy && mkdir -p tunnel
   cat >> .env <<ENV
   AGENTOS_WORKER_TOKEN=$(openssl rand -hex 32)
   AGENTOS_MAC_WORKER_TOKEN=<value of ~/.config/agentos/worker.token on the Mac>
   AGENTOS_TUNNEL_UID=$(id -u)
   ENV
   ```

   `AGENTOS_WORKER_REPOS` (`name=source` pairs, default `agentos=/srv/agentos.git`) adds other
   repositories by URL or mounted path. The coding agents see only their own model keys
   (`AGENTOS_OPENCODE_GO_API_KEY`, `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`), never
   `AGENTOS_WORKER_TOKEN`; opencode's web fetch is denied in `deploy/worker/opencode.json`. The
   service runs with `init: true`, so processes a stopped agent leaves behind are reaped. Finished
   worktrees are removed after 7 days (`--retention-days`); branches with commits stay in the
   `worker-home` volume. List both workers under `coding.workers` in
   `agentos.jsonc` (see `docs/guides/configuration.md`); the `agentos` service reads both tokens
   from `.env`. The Mac side is `deploy/mac/README.md`.

## What a deploy does

The deploy job runs `deploy/release-deploy.sh <tag> <previous commit>` on the VPS. In order:

1. Snapshots the databases with the version that is still running (`agentos backup run`). A
   snapshot that fails is printed as a warning and the deploy goes on, because stopping would
   also stop the release that fixes it.
2. Pulls the new images and starts them. Stopping the old server gives running turns 30 seconds
   to finish (`stop_grace_period` in the compose file); a turn cut off anyway gets the "restarted,
   please resend" notice from the new server.
3. Checks the new server for up to 3 minutes, then once more 30 seconds later: `/health/ready`
   reports the released version, the container has not restarted, and every Discord bot is
   connected with no fatal close code. Bots are only required when they were all connected before
   the deploy, so a Discord outage or a revoked token does not undo a good release.
4. Runs a smoke test, `agentos smoke`: the main bot posts `<@extra bot> deploy smoke test v<version>:
   reply with the word ok` in the `notify_channel` and the first extra bot has to answer within 90
   seconds. The test also runs before the deploy, against the release that is still running, and a
   failure after the deploy only rolls the release back when it passed before. A bot that could not
   answer already (model quota used up, wrong channel) is not this release's fault. In that case
   the failure is a warning in the log and the release stays. The test is skipped, with a message,
   when the running image has no `smoke` command or there is no `notify_channel` (exit code 2).
   With one bot only there is nobody to ping, so it checks that the bot token works and the channel
   is reachable.
5. If the containers never become healthy or a check fails, starts the previous images again from
   the previous checkout, prints the last 40 log lines of the failed server, and fails the job.

A failed deploy job therefore means the VPS is back on the previous release, unless its log ends
with "the rollback did not come up either". The release and its images still exist. After fixing
the cause, re-run the deploy job or merge the fix. A release whose migration changed the database
in a way the previous version cannot read is the case the snapshot from step 1 is for: restore it
as described under backups.

The script is tested against a fake `docker` in `deploy/tests/release-deploy.test.sh`, which CI runs.

## Operating it

```bash
cd ~/agentos
docker compose -f deploy/docker-compose.yml ps
docker compose -f deploy/docker-compose.yml logs -f agentos
docker compose -f deploy/docker-compose.yml exec agentos agentos --version
curl -s http://127.0.0.1:4096/health/ready
```

From the Mac, the API and Studio are one tunnel away:
`ssh -i ~/.ssh/gateos_deploy -L 4096:127.0.0.1:4096 deploy@ssh.feryadi.dev`, then
`http://127.0.0.1:4096` with `AGENTOS_API_KEY` from `.env` as the bearer token.

Sessions, local files and the agent's workspace live in the `agentos_workspace` volume and survive
redeploys. A config change is `docker compose -f deploy/docker-compose.yml restart agentos`.

## Backups

`agentos serve` snapshots its SQLite files every 6 hours into
`/workspace/.agentos/backups/<UTC timestamp>/` and keeps the newest 14 sets (the `backup` block in
`docs/guides/configuration.md`). On this deployment a set holds `sessions.sqlite3`,
`reminders.sqlite3` and `coding.sqlite3`; memory is in MemoryOS, which has its own backup.

These sets are in the same Docker volume, on the same disk, as the databases. They cover a corrupt
database, a bad migration or an accidental delete. They do not cover losing the disk or the VPS.
For that, copy them off the host (last section).

```bash
cd ~/agentos
compose="docker compose -f deploy/docker-compose.yml"
$compose exec agentos agentos backup list --config /workspace/agentos.jsonc
$compose exec agentos agentos backup verify latest --config /workspace/agentos.jsonc
$compose exec agentos agentos backup run --config /workspace/agentos.jsonc   # one set now
curl -s -H "Authorization: Bearer $AGENTOS_API_KEY" http://127.0.0.1:4096/api/v1/gateway/health
```

`backup run` prints the new set's path and exits non-zero when a database could not be saved, so a
deploy script can stop on it. A database file that does not exist yet is skipped and reported as
absent, not as a failure. The health report's `backup` object has `goodSets`, `lastSuccessMs`,
`lastError` and `overdue`; the notify channel gets one message when no good set was written for 12
hours.

### Restoring

Restoring is copying files while the server is stopped. There is no restore command on purpose: a
running server would keep writing to the files being replaced.

1. Stop the server and pick a set. `verify` must report every file `ok`.

   ```bash
   cd ~/agentos
   compose="docker compose -f deploy/docker-compose.yml"
   $compose stop agentos
   $compose run --rm --no-deps agentos backup list --config /workspace/agentos.jsonc
   $compose run --rm --no-deps agentos backup verify 20261115T060000Z --config /workspace/agentos.jsonc
   ```

2. Move the current databases aside and copy the snapshots in. The `-wal` and `-shm` files of the
   old database must go with it: left behind, SQLite would replay the old log into the restored
   file.

   ```bash
   $compose run --rm --no-deps --entrypoint sh agentos -c '
     set -e
     set_dir=/workspace/.agentos/backups/20261115T060000Z
     cd /workspace/.agentos
     mkdir before-restore
     for snapshot in "$set_dir"/*.sqlite3; do
       name=$(basename "$snapshot")
       for old in "$name" "$name-wal" "$name-shm"; do
         if [ -e "$old" ]; then mv "$old" before-restore/; fi
       done
       cp "$snapshot" "$name"
     done'
   ```

   This fits the default paths, where every database is in `/workspace/.agentos`. With a custom
   `sessions.db` or `memory.db`, copy each file to the `source` path `manifest.json` lists for it.
   To restore one database only, copy that one file.

3. Start the server and check it.

   ```bash
   $compose start agentos
   curl -s http://127.0.0.1:4096/health/ready
   ```

   Runs that were in flight when the snapshot was taken are reported as interrupted, as after any
   restart. Remove `/workspace/.agentos/before-restore` once the restored state is confirmed.

### Copying the sets off the host

Not set up by the deploy. A cron job of the `deploy` user that copies the backup directory to
another machine or to object storage is enough, because every set in it is finished and checked
(sets in progress are in `.tmp-` directories, which the copy skips):

```bash
# crontab -e, as deploy: every 6 hours, 30 minutes after the hour
30 */6 * * * docker run --rm -v agentos_workspace:/workspace:ro -v /home/deploy/agentos-backups:/out alpine sh -c 'apk add -q rsync && rsync -a --delete --exclude ".tmp-*" /workspace/.agentos/backups/ /out/' && rsync -a --delete /home/deploy/agentos-backups/ backup-host:agentos-backups/
```

The first half copies the sets out of the Docker volume without touching the running container;
the second half sends them to another host over SSH. For object storage, replace the second half
with `rclone sync /home/deploy/agentos-backups remote:agentos-backups`. The sets hold conversation
history and audit rows, so the destination must be private. `--delete` mirrors the retention of
the source: for a longer history off the host, drop it there and prune by age instead.
