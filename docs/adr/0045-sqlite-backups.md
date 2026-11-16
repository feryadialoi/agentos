# ADR 0045: SQLite backups

Date: 2026-11-15
Status: Accepted

Implemented in PR #29 (`92ecd11`, `450927b`, `2b0cc91`, `6e1878c`, `e2364a2`).

## Context

Sessions, the gateway inbox and outbox, the audit log, reminders, coding jobs
and (with the local backend) memory live in SQLite files on one Docker volume.
Nothing copied them. A bad migration, a corrupt file or an accidental delete
had no recovery path.

## Decision

**Snapshot sets** (`crates/agentos-server/src/backup.rs`). Every
`backup.interval_hours` (default 6) the server writes one directory per set,
named by UTC time (`20261115T060000Z`), with one file per database and a
`manifest.json`.

- Each file is written with `VACUUM INTO` over its own connection, which reads
  one consistent view while the server keeps writing. Files are never copied
  raw. The snapshot is a reader and does not take the process write lock.
- Each snapshot is checked with `PRAGMA integrity_check`.
- A set is built in a `.tmp-` directory and renamed into place after its
  manifest is written, so a timestamp-named directory is always finished.
- A database that could not be saved, or fails the check, leaves no file and
  marks the set failed. A failed set never counts as good.
- **Absent files.** A configured database whose file does not exist is
  recorded as `absent` in the manifest. It does not fail the set, because it
  holds no data to lose.
- **Retention.** The newest `backup.keep` (default 14) sets are kept. Retention
  never deletes the only good set: if none of the newest `keep` is good, the
  newest good older set is spared.
- The startup run is skipped when a fresh set exists.

**CLI.** `agentos backup run` writes one set from a separate process next to a
running server and exits non-zero when a database could not be saved.
`agentos backup list` and `agentos backup verify <set|latest>` read sets. The
server and the CLI resolve database paths and the backup directory from the
same function.

**Reporting.** Gateway health has a `backup` object (`sets`, `goodSets`,
`lastAttemptMs`, `lastSuccessMs`, `lastError`, `overdue`). The owner watchdog
posts once after two intervals without a good set (ADR 0044). The deploy takes
a snapshot with the running version before it starts a release (ADR 0048); a
failed snapshot there warns and does not stop the deploy.

**Restore** is manual, with the server stopped: copy the snapshot files over
the databases and remove the old `-wal` and `-shm` files
(`docs/guides/vps-deployment.md`).

## Alternatives rejected

- **Copy the database files.** Rejected: a raw copy of a WAL database under
  writes is not consistent.
- **A restore command.** Not provided on purpose: a running server would keep
  writing to the files being replaced.
- **Off-host copies.** Deliberately skipped by the owner for now. The sets are
  on the same volume and disk as the databases. They cover corruption, a bad
  migration and an accidental delete. They do not cover losing the disk or the
  VPS. A cron example is in the VPS guide and is not set up by the deploy.

## Consequences

- Not covered: a PostgreSQL session store and a MemoryOS server (own backups),
  and the standalone `agentos team` workflow store.
- Runs in flight at snapshot time are reported as interrupted after a restore,
  as after any restart.
- Verified on the VPS on 2026-11-16: sets are written on schedule and pass
  `agentos backup verify`, and a restore drill into a scratch workspace read the
  same 11 sessions as the live database. Not done: restoring over the live
  databases of a running server.
