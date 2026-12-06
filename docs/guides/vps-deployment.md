# VPS deployment

AgentOS runs on the GateOS VPS (Ubuntu 24.04, x86_64) next to MemoryOS, as two systemd services
with no Docker. It is private: the server listens on `127.0.0.1:4096` only, there is no domain or
nginx site for it, and Discord works over the outbound `ws` transport. Memory is the VPS's own
MemoryOS, which publishes `127.0.0.1:8280` on the host (`http://127.0.0.1:8280` in the config).

Why it runs on the host and not in a container: the bots must do real server work (edit the sites
in `/var/www`, reload nginx, read logs), with every risky step approved at the moment it happens
through a Discord permission card. A container would need that access configured before the bot
runs. The decision and the alternatives are in `docs/adr/0041-native-host-deployment.md`.

`.github/workflows/release.yml` deploys every merge to main once CI passes on it (a merge whose CI
fails is not released): it picks the next patch version, builds the release binaries, publishes the
release with `agentos-linux-x86_64.tar.gz` and its `.sha256`, then SSHes in as `deploy` and runs
`deploy/release-deploy-native.sh` from the checkout in `/home/deploy/agentos`. The deploy job
downloads the release with its own short-lived token (the repository is private), so the VPS
stores no GitHub credential.

## Layout

| What | Where |
|---|---|
| Server binary | `/usr/local/bin/agentos` (the one before it: `agentos.previous`) |
| Server config, env | `/etc/agentos/agentos.jsonc`, `/etc/agentos/agentos.env` (root:agentos, 640) |
| Worker env | `/etc/agentos/worker.env` (root:agentos, 640), `/etc/agentos-worker/opencode.json` |
| Server workspace and state | `/var/lib/agentos` (agentos, 700), state in `.agentos/` |
| Snapshots | `/var/backups/agentos` (agentos, 700) |
| Worker home: clones, worktrees, CLI logins | `/var/lib/agentos-worker` (agentos-worker, 700) |
| Identity packages | `/usr/local/share/agentos/identities` (copied from the checkout each deploy) |
| Units | `agentos.service`, `agentos-worker.service`, `agentos-mac-relay.service` |
| Sudo rule | `/etc/sudoers.d/agentos` |

The server reads `agentos.jsonc` from its working directory, and `/var/lib/agentos/agentos.jsonc`
is a link to `/etc/agentos/agentos.jsonc`. That keeps the config (bot tokens) in a directory the
service cannot write, and the state in a directory it can. The unit does not pass `--config`:
`--config` would make the config's own directory the workspace.

Two users: `agentos` runs the server (and so every shell command the bots run) and has sudo, see
below. `agentos-worker` runs the coding worker and has no sudo.

## The sudo decision

`/etc/sudoers.d/agentos` gives the `agentos` user passwordless sudo for everything. That is
deliberate: the bots need root to edit `/var/www`, reload nginx or read root-owned logs, and the
owner wants each use approved in Discord when it happens, not listed beforehand.

The gate for root is the permission card and nothing else. If someone clicks Allow once on a `sudo`
command, that command has full root on the server. What AgentOS does to make that click informed:

- A shell command that uses `sudo`, `su`, `doas`, `pkexec` or `run0`, or matches a dangerous
  pattern, always raises a card, even when the tool policy would allow the shell.
- The card starts with a `WARNING` line naming what matched, shows the whole command in a code
  block (a command over 900 characters goes in messages ahead of the card, 1500 characters each,
  nothing is cut), and has no Always allow button.
- No session grant ever covers such a command, not one stored before. Allow once runs that one
  command.
- Dangerous patterns: recursive delete of a system path (`rm -rf /`, `~`, `/etc`, `/var`, ...),
  `curl` or `wget` piped into a shell or interpreter, `dd of=/dev/...`, `mkfs`, `chmod -R 777`,
  writes to `/etc/sudoers` or `sudoers.d` or to `authorized_keys`, `ufw`, `iptables` and `nft`
  changes, `systemctl disable` or `mask` of ssh, and `passwd`, `useradd`, `usermod` and the other
  account commands.

The check reads the command text. A command assembled at run time (`$(...)`, a variable, a script
written earlier) is not recognised, and the card then looks like any other command. Read what you
approve.

### What the agent's tools cannot reach

File tools, `grep`, `glob`, `list_files` and the shell refuse these paths, also through symlinks,
`..`, relative paths, `~`, wildcards and the shell's working directory (including `cd`):

- the server state directory `.agentos` (as before) and `/proc/<pid>/environ`;
- the real directory of the config file that was loaded (`/etc/agentos`, after the link is
  followed), which holds the bot tokens and the env files;
- every database the server opens, and their directories when outside the workspace;
- the backup directory (`/var/backups/agentos`);
- anything in `security.protected_paths` in `agentos.jsonc`, absolute paths (a relative one is taken
  from the config directory).

The list is worked out at startup from the config actually loaded, and logged as `protected from
agent tools`. After the owner approves a `sudo` command, that command can read all of it. The
sandbox is lexical and the approval card is the gate there. Without sudo the `agentos` user can read
`/etc/agentos` through its group, so the lexical check is the only guard against `cat` in a plain
command. A wildcard that could expand to a protected path is refused (`cat /etc/agentos*/x`), which
also refuses `ls /etc/*`.

## One-time setup (fresh host)

Needs MemoryOS first (its `docs/vps-deployment.md`), publishing `127.0.0.1:8280`.

1. Get the release binary on the VPS and install:

   ```bash
   # on the Mac: gh release download <tag> -R feryadialoi/agentos -p 'agentos-linux-x86_64.tar.gz*'
   # then scp both files to the VPS (as in "Switching from Docker", step 1)
   ssh -i ~/.ssh/gateos_deploy deploy@ssh.feryadi.dev
   cd /tmp && sha256sum -c agentos-linux-x86_64.tar.gz.sha256
   cd ~/agentos   # a checkout with deploy/native and the identity packages
   sudo deploy/native/install.sh --binary /tmp/agentos-linux-x86_64.tar.gz --tunnel-user deploy
   ```

   It creates the users, directories, units and the sudo rule, and puts `*.example` files in
   `/etc/agentos`.

2. A MemoryOS key for AgentOS, printed once:

   ```bash
   cd ~/memoryos
   docker compose -f deploy/docker-compose.yml exec memoryos memoryos key create \
     --tenant agentos --name agentos --scopes 'agent:agentos.*' --max-trust agent
   ```

3. Config and secrets:

   ```bash
   cd /etc/agentos
   sudo cp agentos.jsonc.example agentos.jsonc   # fill in the Discord values
   sudo cp agentos.env.example agentos.env       # AGENTOS_API_KEY, MEMORYOS_API_KEY, model key, tokens
   sudo cp worker.env.example worker.env
   sudo chown root:agentos agentos.jsonc agentos.env worker.env && sudo chmod 640 agentos.jsonc agentos.env worker.env
   sudo systemctl enable --now agentos agentos-worker
   ```

4. The deploy user needs passwordless sudo for the commands the deploy script runs (install the
   binary, copy the identity packages, restart and check the units). `deploy/native/deploy.sudoers`
   lists exactly those and nothing else:

   ```bash
   sudo visudo -cf deploy/native/deploy.sudoers &&
     sudo install -m 0440 -o root -g root deploy/native/deploy.sudoers /etc/sudoers.d/agentos-deploy
   ```

   A new `sudo` call in `release-deploy-native.sh` needs a matching line there, or the deploy
   fails with `sudo: a password is required`.

5. GitHub secrets on this repository: `VPS_HOST` = `ssh.feryadi.dev` (the DNS record Cloudflare
   does not proxy), `VPS_USER` = `deploy`, `VPS_SSH_KEY` = the whole `~/.ssh/gateos_deploy`.

6. Stop `agentos serve` on the Mac before the first deploy. Both would read the same Discord bot,
   and both would answer every message.

### The coding worker

`agentos-worker` runs `agentos worker` on `127.0.0.1:4097` with the flags the container used
(`--fetch`, `--default-agent`, one `--repo` per entry in `AGENTOS_WORKER_REPOS`). It uses the CLIs
the owner installs for the `agentos-worker` user, not a bundled copy. Install and log in once:

```bash
sudo -iu agentos-worker
npm config set prefix ~/.npm-global
npm install -g opencode-ai @anthropic-ai/claude-code
claude          # log in with the Claude Code account, then exit
exit
sudo systemctl restart agentos-worker
```

The unit puts `~/.npm-global/bin` and `~/.local/bin` on `PATH`. opencode reads
`/etc/agentos-worker/opencode.json` (the model provider, web fetch denied) and the model key from
`worker.env`. `AGENTOS_WORKER_REPOS` (`name=source` pairs, default `agentos=/home/deploy/agentos/.git`)
lists the repositories; a source that is a path on this host must be readable by `agentos-worker`
(`install.sh` grants it with ACLs). List the workers under `coding.workers` in `agentos.jsonc`:
the host worker at `http://127.0.0.1:4097/mcp`, the Mac at `http://127.0.0.1:4098/mcp`.

The worker unit has `NoNewPrivileges`, a read-only system and a writable home only. It still runs
repository code with the CLIs' own permissions, as an unprivileged user. Do not give it sudo, and
keep `/etc/agentos` unreadable to it (it is `root:agentos 750`).

### The Mac worker

The Mac side is unchanged (`deploy/mac/README.md`): it holds `ssh -R` to
`/home/deploy/agentos/deploy/tunnel/mac-worker.sock`. The coding worker client in AgentOS speaks
HTTP over TCP only, so `agentos-mac-relay.service` stays: a `socat` that listens on
`127.0.0.1:4098` and connects to that socket, running as the user that owns the SSH session
(`install.sh --tunnel-user`, default the sudo user). While the Mac is away, connections fail and
AgentOS reports the worker offline.

## What a deploy does

The deploy job runs `deploy/release-deploy-native.sh <tag>` on the VPS when `agentos.service` is
enabled (`systemctl is-enabled agentos.service`), and `deploy/release-deploy.sh` (Docker) otherwise.
It does not test `/etc/agentos`, because the deploy user cannot see into that directory. In order:

1. Downloads `agentos-linux-x86_64.tar.gz` and its `.sha256` from the release, checks the checksum
   and that the binary reports the released version. A failure here changes nothing on the server.
2. Snapshots the databases with the version that is still running (`agentos backup run`, as the
   `agentos` user in `/var/lib/agentos`, with the service's env file). A snapshot that fails is
   printed as a warning and the deploy goes on, because stopping would also stop the release that
   fixes it.
3. Keeps the current binary as `/usr/local/bin/agentos.previous`, installs the new one, refreshes
   the identity packages and restarts `agentos` and `agentos-worker`. Stopping the server gives
   running turns 30 seconds to finish (`TimeoutStopSec=45`); a turn cut off anyway gets the
   "restarted, please resend" notice from the new server. Downtime is the stop plus the start,
   normally a few seconds.
4. Checks the new server for up to 3 minutes, then once more 30 seconds later: `/health/ready`
   reports the released version, the server did not restart (`systemctl show -p NRestarts`), every
   Discord bot is connected with no fatal close code, and both units are active. Bots are only
   required when they were all connected before the deploy.
5. Runs the smoke test, `agentos smoke`, with one retry, and rolls back only when it passed on the
   previous release. These are the same checks as the Docker script, in `deploy/release-checks.sh`.
6. If a check fails, copies `agentos.previous` back, restarts both units, prints the last 40 log
   lines of the failed server and fails the job.

A failed deploy job therefore means the VPS is back on the previous release, unless its log ends
with "the rollback did not come up either". A release whose migration changed the database in a way
the previous version cannot read is the case the snapshot from step 2 is for.

`deploy/tests/release-deploy-native.test.sh` tests the script against a fake `curl`, `systemctl`
and `systemd-run`, and `deploy/tests/install.test.sh` the config conversion of `install.sh`. CI
runs both and shellchecks the scripts. The image job still runs, so a switch back to Docker has a
current image.

## Operating it

```bash
systemctl status agentos agentos-worker
journalctl -u agentos -f
/usr/local/bin/agentos --version
curl -s http://127.0.0.1:4096/health/ready
```

From the Mac, the API and Studio are one tunnel away:
`ssh -i ~/.ssh/gateos_deploy -L 4096:127.0.0.1:4096 deploy@ssh.feryadi.dev`, then
`http://127.0.0.1:4096` with `AGENTOS_API_KEY` from `/etc/agentos/agentos.env` as the bearer token.

A config change is `sudo systemctl restart agentos`. The `agentos` CLI needs the service's
directory and environment. This helper runs it as the service does:

```bash
agentos-svc() {
  sudo systemd-run --quiet --wait --pipe --collect -p User=agentos -p Group=agentos \
    -p WorkingDirectory=/var/lib/agentos -p EnvironmentFile=/etc/agentos/agentos.env \
    /usr/local/bin/agentos "$@"
}
```

## Backups

`agentos serve` snapshots its SQLite files every 6 hours into
`/var/backups/agentos/<UTC timestamp>/` (`backup.directory` in `agentos.jsonc`) and keeps the
newest 14 sets (the `backup` block in `docs/guides/configuration.md`). A set holds
`sessions.sqlite3`, `reminders.sqlite3` and `coding.sqlite3`; memory is in MemoryOS, which has its
own backup.

These sets are on the same disk as the databases. They cover a corrupt database, a bad migration or
an accidental delete, not losing the disk or the VPS: copy them off the host (last section).

```bash
agentos-svc backup list
agentos-svc backup verify latest
agentos-svc backup run     # one set now
curl -s -H "Authorization: Bearer $AGENTOS_API_KEY" http://127.0.0.1:4096/api/v1/gateway/health
```

`backup run` prints the new set's path and exits non-zero when a database could not be saved. The
health report's `backup` object has `goodSets`, `lastSuccessMs`, `lastError` and `overdue`; the
notify channel gets one message when no good set was written for 12 hours.

### Restoring

Restoring is copying files while the server is stopped. There is no restore command on purpose: a
running server would keep writing to the files being replaced.

1. Stop the server and pick a set. `verify` must report every file `ok`.

   ```bash
   sudo systemctl stop agentos
   agentos-svc backup list
   agentos-svc backup verify 20261115T060000Z
   ```

2. Move the current databases aside and copy the snapshots in. The `-wal` and `-shm` files of the
   old database must go with it: left behind, SQLite would replay the old log into the restored
   file.

   ```bash
   sudo -u agentos sh -c '
     set -e
     set_dir=/var/backups/agentos/20261115T060000Z
     cd /var/lib/agentos/.agentos
     mkdir before-restore
     for snapshot in "$set_dir"/*.sqlite3; do
       name=$(basename "$snapshot")
       for old in "$name" "$name-wal" "$name-shm"; do
         if [ -e "$old" ]; then mv "$old" before-restore/; fi
       done
       cp "$snapshot" "$name"
     done'
   ```

   This fits the default paths, where every database is in `/var/lib/agentos/.agentos`. With a
   custom `sessions.db` or `memory.db`, copy each file to the `source` path `manifest.json` lists
   for it.

3. Start the server and check it.

   ```bash
   sudo systemctl start agentos
   curl -s http://127.0.0.1:4096/health/ready
   ```

   Runs that were in flight when the snapshot was taken are reported as interrupted, as after any
   restart. Remove `/var/lib/agentos/.agentos/before-restore` once the restored state is confirmed.

### Copying the sets off the host

Not set up by the deploy. A cron job that copies the backup directory to another machine or to
object storage is enough, because every set in it is finished and checked (sets in progress are in
`.tmp-` directories, which the copy skips). As root, for example every 6 hours:

```bash
# sudo crontab -e
30 */6 * * * rsync -a --delete --exclude '.tmp-*' /var/backups/agentos/ backup-host:agentos-backups/
```

For object storage, replace `rsync` with `rclone sync`. The sets hold conversation history and
audit rows, so the destination must be private. `--delete` mirrors the retention of the source: for
a longer history off the host, drop it there and prune by age instead.

## Switching from Docker

What changes: the server and worker stop being containers and become the two services above, with
the data copied out of the Docker volumes. The Docker volumes, `deploy/.env` and
`deploy/agentos.jsonc` are not modified or deleted, so you can go back (next section).

What you do, on the VPS as `deploy` (about 5 to 10 minutes; the services are down from the moment
the containers stop until `/health/ready` answers again, normally under a minute plus the data
copy):

1. Get the release binary onto the VPS. It stores no GitHub credential, so download it on the Mac
   and copy it over:

   ```bash
   # on the Mac
   gh release download <tag> -R feryadialoi/agentos -p 'agentos-linux-x86_64.tar.gz*' -D /tmp/agentos
   scp -i ~/.ssh/gateos_deploy /tmp/agentos/agentos-linux-x86_64.tar.gz* deploy@ssh.feryadi.dev:/tmp/
   # on the VPS
   cd /tmp && sha256sum -c agentos-linux-x86_64.tar.gz.sha256
   ```

   `~/agentos` on the VPS is the checkout of the last deployed commit. It holds `deploy/native` once
   a release containing this change has been deployed through the Docker path, which is how the
   script gets there. Use that release's tag, or a later one, for the binary.

2. Make sure MemoryOS answers on the host: `curl -s http://127.0.0.1:8280/readyz`.

3. Run the switch. It installs everything first, so a mistake (a binary that will not run, a
   missing file) stops it before anything is stopped:

   ```bash
   sudo deploy/native/install.sh --migrate-from-docker \
     --binary /tmp/agentos-linux-x86_64.tar.gz --tunnel-user deploy
   ```

   It then prints the path rewrites it made to the config (counts and lines, with any line that
   looks like a secret hidden, never a token or key value) and the key names it put in each env
   file, stops the Compose services (`stop`, not `down`), copies `agentos_workspace` into
   `/var/lib/agentos` and `agentos_worker-home` into `/var/lib/agentos-worker`, writes
   `/etc/agentos/{agentos.jsonc,agentos.env,worker.env}`, starts the units and waits for
   `/health/ready`. If the server does not become ready, it goes back to Docker by itself.

   Rewrites: `/workspace` to `/var/lib/agentos`, `/usr/share/agentos/identities` to
   `/usr/local/share/agentos/identities`, `http://memoryos:8080` and `http://memoryos:6366` to `http://127.0.0.1:8280`,
   `http://worker:4097` to `http://127.0.0.1:4097`, `http://mac-relay:4098` to
   `http://127.0.0.1:4098`, and `backup.directory` `/var/backups/agentos` when the config has no
   backup block. Docker-only keys (`AGENTOS_CONFIG_GID`, `AGENTOS_TUNNEL_UID`, image and memory
   limit settings) are left out of the env files, and `AGENTOS_WORKER_REPOS` is moved to
   `worker.env` with `/srv/agentos.git` replaced by `/home/deploy/agentos/.git`.

4. Install and log in opencode and Claude Code for the worker user (section "The coding worker"),
   then `sudo systemctl restart agentos-worker`. The Docker worker had its own copies, so until you
   do this, coding jobs on the server worker fail with "could not start".

5. Give the deploy user passwordless sudo (one-time setup, step 4). The next release deploys with
   `release-deploy-native.sh`, because `agentos.service` is now enabled. No workflow change.

6. Check: `systemctl status agentos agentos-worker agentos-mac-relay`, a message to a bot, and the
   Mac worker (`coding_workers` in Discord shows it online).

Things that differ afterwards: job records and worktrees copied from the Docker worker keep their
old `/home/agentos/...` paths, so only finished history is useful; new jobs are fine. Docker
volumes still use disk: remove them (`docker compose -f deploy/docker-compose.yml down -v`) only
after you are sure you will not go back. The `image` job keeps building images until it is removed
from the workflow.

## Going back to Docker

```bash
cd ~/agentos
sudo deploy/native/install.sh --rollback-to-docker
```

It stops and disables the three units, copies `/var/lib/agentos` back into the `agentos_workspace`
volume and `/var/lib/agentos-worker` into `agentos_worker-home` (so Docker has what the native
server wrote since the switch; `--no-copy-back` skips it), and starts the stopped containers
(`docker compose start`), which come back with the images they had. If the containers were
removed meanwhile, deploy a release with `deploy/release-deploy.sh <tag>`. The rollback disables
`agentos.service`, so the next release deploy takes the Docker path again with nothing else to
change; the native files stay in place for a later switch. Take the sudo rule out too if you do not
want the `agentos` user to keep it: `sudo rm /etc/sudoers.d/agentos`.
