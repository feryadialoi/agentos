---
title: Backups and restore
last_synthesized: 2026-11-16
sources: [ADR 0045, ADR 0048]
---

# Backups and restore

## Purpose

Recover from a corrupt SQLite file, a bad migration or an accidental delete.
Not for losing the disk: the sets sit on the same volume as the databases, and
the owner deliberately skipped off-host copies for now.

## How it works

- **Schedule.** Every `backup.interval_hours` (6) the server writes one set
  directory named by UTC time, for example `20261115T060000Z`, under
  `.agentos/backups`. The startup run is skipped when a fresh set exists.
- **Snapshot.** `VACUUM INTO` over a connection per database (one consistent view
  while the server writes), then `PRAGMA integrity_check` on each snapshot. Built
  under `.tmp-` and renamed when the manifest is written, so a timestamp-named
  directory is finished.
- **Files covered.** `sessions.sqlite3` (always), `reminders.sqlite3` (always),
  `coding.sqlite3` (when `coding.workers` is set), `memory.sqlite3` (local memory
  backend). Not covered: PostgreSQL sessions, MemoryOS, the standalone `agentos team`
  workflow store.
- **Absent files.** A configured database whose file does not exist is `absent` in
  the manifest and does not fail the set. A file that exists but cannot be opened or
  fails the check fails the set; a failed set never counts as good.
- **Retention.** Newest `backup.keep` (14) sets. The only good set is never deleted.
- **CLI.** `agentos backup run` (non-zero when a database could not be saved),
  `list`, `verify <set|latest>`.
- **Reporting.** Health `backup` object: `sets`, `goodSets`, `lastAttemptMs`,
  `lastSuccessMs`, `lastError`, `overdue` (two intervals, 12 hours by default). The
  owner is alerted once; the digest lists backups.
- **Deploy.** The release script snapshots with the running version before starting
  a release; a failed snapshot warns and the deploy continues.
- **Restore (manual).** Stop the server, `verify` the set, move the current
  databases and their `-wal` and `-shm` files aside, copy the snapshots in, start
  the server. There is no restore command on purpose.

## Configuration

`backup.enabled` (true), `backup.directory` (`.agentos/backups`), `backup.interval_hours`
(6, at least 1), `backup.keep` (14, at least 1). `0` for either number is a startup
error. Restore steps and a cron example for off-host copies:
`docs/guides/vps-deployment.md`.

## Failure modes

- **Losing the disk or VPS loses the sets too.** Known and accepted for now.
- **Runs in flight at snapshot time** are reported interrupted after a restore.
- **Old WAL replayed into a restored file** if `-wal` and `-shm` are left behind.
- **Pre-deploy snapshot fails:** the deploy goes on (stopping would also stop the
  release that fixes it); the scheduled sets and the overdue alert remain.
- **Verified on the VPS (2026-11-16):** sets are written every 6 hours inside the
  container and `agentos backup verify latest` passes. A restore drill copied the
  newest set into a scratch workspace and `agentos session list` read the same 11
  sessions as the live database. Not done yet: replacing the live databases of a
  running server with a set (the documented manual restore).

## Source pointers

- `crates/agentos-server/src/backup.rs`: `write_set`, `apply_retention`, `list_sets`,
  `verify_set`, `check_integrity`, `BackupMonitor`, `run_scheduler`, `OVERDUE_INTERVALS`.
- `crates/agentos-cli/src/backup_cmd.rs`: the CLI.
- `deploy/release-deploy.sh`: `backup_before`.

## Related

[Release, deploy and rollback](release-deploy-and-rollback.md),
[Owner alerts and digest](owner-alerts-and-digest.md), ADR 0045.
