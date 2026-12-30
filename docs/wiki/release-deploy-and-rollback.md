---
title: Release, deploy and rollback
last_synthesized: 2026-12-30
sources: [ADR 0048, ADR 0041, ADR 0045, ADR 0043, ADR 0050]
---

# Release, deploy and rollback

## Purpose

Every merge to main is released and deployed to the VPS. A release that starts
but does not work must be put back automatically, and a good release must not be
rolled back by a bad check. A merge whose CI fails is neither released nor deployed.

## How it works

A release is published and deployed as soon as the Linux build is ready. The macOS archive
is built beside it and added afterwards (`build-macos`, `release-macos`), so a failed macOS
build does not hold up the deploy. The next release waits until the run has ended.

The macOS archive is built on Linux too, by `deploy/build-macos.sh` with zig, because GitHub
was often out of macOS runners. zig has no Apple frameworks; `deploy/macos-stubs/` lists the
names the program uses from them. A new dependency that uses another one stops the build with
`undefined symbol: _Name`: add the name to the file of its framework. Linux cannot start the
program, so the script checks its header instead (processor, oldest macOS, signature), and
nothing in the pipeline runs it on a Mac.

People get a release with `install.sh` in the root of the repository, and later ones with
`agentos update`. Both take the archives by the names in `release.yml` and check the
published SHA-256. Until the macOS archive is there, both fail on a Mac and change nothing.
`deploy/native/install.sh` is another script, for the server.

The `deploy` job of `.github/workflows/release.yml` (job timeout 25 minutes) picks the
path by the VPS's state: when `agentos.service` is enabled (the VPS was switched to
systemd, ADR 0041) it runs `deploy/release-deploy-native.sh <tag>`, which downloads the
release binary, checks its checksum, keeps the current one as
`/usr/local/bin/agentos.previous`, snapshots, swaps, restarts the units and runs the same
checks (shared in `deploy/release-checks.sh`), putting the previous binary back on a
failure. Otherwise it runs the Docker path below. The switch-over itself is
`deploy/native/install.sh --migrate-from-docker`, run once with sudo by the owner.

Docker path, `deploy/release-deploy.sh <tag> [previous-sha]`:

1. Record running images and whether every bot is connected (`expect_bots`). Bots
   already down are not required afterwards.
2. `agentos smoke` on the running release, to learn if it passes there.
3. `agentos backup run` with the running version. A failure warns; the deploy goes on.
4. Pull and start the new images, waiting for healthy containers.
5. Check twice with a 30 s pause: version equals the tag, the container did not
   restart, and (if expected) every bot is connected with no fatal close code. Polls up
   to 180 s; a restart fails at once.
6. Smoke test: the main bot pings the first extra bot and waits for a reply. Exit 0
   answered, 1 none, 2 not configured. The status message of a turn ("⏳ Thinking…") is
   not an answer (until 2026-12-29 it counted as one). It runs once on the old release and once on
   the new, so the ping goes in a "Deploy checks" thread under the notify channel,
   not the channel itself (since 2026-12-07). The thread id is kept in
   `.agentos/smoke-thread` and reused; a new thread starts only when that one is gone
   or locked, and without thread rights the ping falls back to the channel. The ping
   names the release (`agentos_server::VERSION`), not the crate version 0.1.0.
7. A failed step restarts the previous images from the previous checkout and fails the
   job. Images are pruned only after a good deploy.

- **Smoke rule.** A failed smoke test rolls back only if it passed on the previous
  release. One retry first. With no earlier pass (failed, no command in the old image,
  or no notify channel) it is a warning.
- **Bot status** is read from objects with the exact keys `applicationId`, `connected`,
  `fatalCloseCode`, not from a list named `bots`.
- **CI hang guard.** The test job is cut at 20 minutes; the verification workflow runs
  only when the permission model's inputs change.

## Configuration

`deploy/docker-compose.yml` (`stop_grace_period` 45 s), `deploy/release-deploy.sh`
variables `CHECK_TIMEOUT` (180), `CHECK_INTERVAL` (5), `SETTLE` (30), `REGISTRY`.
One-time VPS setup: `docs/guides/vps-deployment.md`. Smoke needs `notify_channel` and the main bot token; with
one bot only, it checks the token and channel instead of a reply
(`crates/agentos-cli/src/smoke_cmd.rs`).

## Failure modes

- **v0.1.14 rolled back by a wrong check.** The gateway health answer gained a second
  list named `bots` (token usage under `budgets`). The script's `sed` took the last
  one, empty on a quiet day, and reported `bots: none reported`. Containers were
  healthy, version correct, four bots started. The rollback worked (v0.1.13 back in
  about 4 minutes). Fixed in PR #30; the fake health answer now has both lists.
- **Slow model answer** on the smoke test: retried once before it counts.
- **Rollback does not come up:** the script says the server needs a person.
- **The release that introduced `agentos smoke` (v0.1.16)** skipped only the smoke test
  before the deploy (the running v0.1.15 had no command). After the deploy the smoke
  test ran in the real notify channel and passed, so a rollback on smoke failure
  becomes possible from the next deploy on.
- **Run on the real VPS:** the script deployed v0.1.15 and v0.1.16 and rolled back
  v0.1.14 (the false rollback above). It is also tested against a fake docker,
  `deploy/tests/release-deploy.test.sh`, run by the CI lint job (about 10 s).
- **Path marker that the deploy user cannot read.** The first draft of the native
  switch tested `/etc/agentos/agentos.jsonc`, which the deploy user cannot see
  (`root:agentos 750`): after the switch-over it would have started the containers
  next to the native service and every bot would answer twice. Caught in review before
  release; the marker is `systemctl is-enabled agentos.service`.
- **Native path not run on the real VPS yet** (as of 2026-11-16): tested against fake
  `systemctl`, `curl` and `agentos` in `deploy/tests/release-deploy-native.test.sh` and
  `deploy/tests/install.test.sh`.
- **Hung CI on 2026-11-15** held main 100 minutes and blocked releases; cause was a
  blocked single-thread runtime in a supervisor test (`c679e96`).

## Source pointers

- `deploy/release-deploy.sh`: `check_once`, `check_release`, `bots_json`, `smoke_state`,
  `smoke_release`, `backup_before`, `rollback`, `main`.
- `deploy/tests/release-deploy.test.sh`.
- `deploy/release-deploy-native.sh`, `deploy/release-checks.sh` (shared checks),
  `deploy/native/install.sh` (`--migrate-from-docker`, `--rollback-to-docker`),
  `deploy/native/*.service`; tests `deploy/tests/release-deploy-native.test.sh`,
  `deploy/tests/install.test.sh`.
- `.github/workflows/release.yml`, `ci.yml`.
- `crates/agentos-cli/src/smoke_cmd.rs`: `agentos smoke`, `Plan`, exit codes.

## Related

[Backups and restore](backups-and-restore.md),
[Discord gateway](discord-gateway-and-personas.md) (peer ping in the notify channel),
[Evals and verification](evals-and-verification.md), ADR 0048.
