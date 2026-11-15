# Mac coding worker

The VPS AgentOS sends coding jobs to its own worker container by default. When this Mac is
online it is a second worker, `mac`, with the repositories and the Claude Code login you have here.

```bash
deploy/mac/install.sh
```

The script installs two launchd agents and creates two files in `~/.config/agentos/`:

- `worker.token`: put the same value in the VPS `deploy/.env` as `AGENTOS_MAC_WORKER_TOKEN`.
- `worker.repos`: the repositories jobs may use, one `name=/absolute/path` per line.

`dev.feryadi.agentos-worker` runs `agentos worker` on `127.0.0.1:4097`. Each job fetches `origin`
and starts from its default branch, so the checkouts listed here need not be up to date.
`dev.feryadi.agentos-tunnel` holds `ssh -R` from `deploy/tunnel/mac-worker.sock` on the VPS to
that port; the `mac-relay` container serves the socket to AgentOS. Both restart on failure. Logs are
in `~/Library/Logs/agentos/`.

Stop with `launchctl bootout gui/$(id -u)/dev.feryadi.agentos-worker` (and `-tunnel`). While the
Mac is asleep or away, AgentOS reports the `mac` worker offline and uses the VPS worker.
