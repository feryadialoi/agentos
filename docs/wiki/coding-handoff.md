---
title: Coding handoff
last_synthesized: 2026-11-16
sources: [ADR 0049, ADR 0035]
---

# Coding handoff

## Purpose

The assistant profile chats, remembers and schedules, and hands substantial
coding work to a worker instead of running a coding agent inside the server
container. Workers run on their own machine (the VPS worker container, or the
Mac) with their own agents (Claude Code, opencode). Nothing is merged or pushed.

There is no ADR for the worker; this page is built from PR #20, the commits it
lists, and `docs/guides/configuration.md` ("Coding workers").

## How it works

- **Tools.** `coding_workers`, `coding_start`, `coding_status`, `coding_result`,
  `coding_diff`, `coding_list`, `coding_reply`, `coding_cancel`. Job ids are
  `<worker>:<id>`. Start, reply and cancel are `ExternalProcess` and ask for a card.
- **Worker choice.** `coding.workers` in order of preference; a task goes to the
  first worker that answers and has the repository, so an offline laptop is skipped.
  The `mac` worker is reached through the `mac-relay` container and a reverse SSH
  tunnel (`deploy/mac/`); while the Mac is away the VPS worker is used.
- **Job.** A new git worktree of an allowlisted repository on branch
  `agentos/<job>`; with no `base`, from `origin/<default>` after a fetch. When the
  agent ends the worker commits to that branch. `scratch` is an empty repository per job.
- **Two-way.** Claude Code runs with `stream-json`; the worker stores the session
  id. `coding_reply` continues the same session in the same worktree and re-arms
  the watch. `coding_cancel` sends SIGTERM then SIGKILL after 5 s to the job's
  process group and commits nothing. `coding_status` shows the live log tail.
- **Containment.** The agent's environment is cleared and rebuilt from an
  allowlist; the worker token never passes (`--pass-env`, `--pass-ssh-agent`).
  Claude Code keeps `acceptEdits` plus an allowlist of build, test and local git
  commands; `git push` is not on it. Refused calls show in the status. The agent
  runs in its own process group; leftovers are killed on restart.
- **Slots.** `max_jobs` (default 2) is reserved under a lock before any git
  command. A job is stopped after `--max-minutes` (60).
- **Notices.** A watcher polls every 30 s, workers concurrently. The completion
  notice carries exit status, commit count, diff stat and the agent's last words.
  An undeliverable notice backs off and is given up after 8 attempts (`coding_list`
  names it). A job reported lost (worker unreachable 6 hours) is re-checked every
  10 minutes and its outcome posted when the worker returns.
- **Retention.** Worktrees are removed after `--retention-days` (7); a branch with
  commits stays.

## Configuration

`coding.workers` (`name`, `url`, `token_env`) in `agentos.jsonc`; worker flags
`--repo`, `--listen`, `--default-agent`, `--max-jobs`, `--max-minutes`,
`--claude-allowed-tools`, `--pass-env`, `--pass-ssh-agent`, `--retention-days`;
`AGENTOS_WORKER_TOKEN`, `AGENTOS_MAC_WORKER_TOKEN`. Mac setup: `deploy/mac/README.md`.

## Failure modes

- **Bash silently denied, job reported "succeeded".** Fixed by the allowlist and by
  listing refused calls (PR #20).
- **Background process held a job "running" for 60 minutes.** Fixed by the
  process-group kill (PR #20).
- **The allowlist is not a sandbox.** `python` and `node` can run any code.
- **`HOME` is passed through,** so on the Mac your own `~/.claude` setup (CLAUDE.md,
  hooks) applies to jobs.
- **opencode event format unverified:** the live run failed with HTTP 402. Its
  session id and `--` handling are confirmed (PR #20).
- A job running when the worker restarts is reported failed.

## Source pointers

- `crates/agentos-cli/src/worker.rs`: worker, job slots, agent launch, environment.
- `crates/agentos-server/src/coding.rs`: `CodingRouter`, `coding_tools`, `run_watcher`.
- `deploy/docker-compose.yml`, `deploy/worker/`, `deploy/mac/`.

## Related

[Tool safety](tool-safety.md), [Permissions](permissions-and-approval-cards.md),
[Backups](backups-and-restore.md) (`coding.sqlite3` is in the set when workers are configured).
