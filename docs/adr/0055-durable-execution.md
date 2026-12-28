# ADR 0055: Runs that go on after a restart

Date: 2026-12-28
Status: Accepted. Saving is built. Going on after a restart is not.

Spec: `specs/durable-execution.md`. Code: `crates/agentos-core/src/run_journal.rs`,
`crates/agentos-server/src/run_record.rs`, and the tables in `crates/agentos-server/src/persist.rs`.

## Context

Every merge to `main` restarts the server, and a restart ends every running turn. ADR 0042 decided on
2026-11-15 that such a turn is never continued, because nothing recorded which tools had already acted.
The owner approved on 2026-12-28 to record exactly that and to continue the turn. This replaces that one
decision of ADR 0042 once the setting is on. The rest of ADR 0042 stays.

The rules follow Pi Durable (`@earendil-works/pi-durable` 1.12.0): save the intent before a tool runs, repeat
a tool only when it is declared repeatable, and tell the model when an outcome is unknown.

## Decision

**A call is saved before it runs.** When that fails, the tool does not run, and the model is told. An action
that nobody can look up later must not happen.

**Every result is saved when its call ends.** The conversation stores the results of one response together,
so without this a cut-off call would take the finished calls beside it with it.

**A cancelled call gets no result.** What it did is unknown. Saving "cancelled" would look like an answer.

**The runtime knows a trait, not a database.** `RunJournal` is in `agentos-core`, and the run's policy carries
it, the way it carries the steer queue. The server implements it on the store it already has.

**The run's rights are saved as they were.** `SavedRun` takes `RunToolPolicy` apart field by field. A new
field of the policy does not compile until it is decided whether it is saved, so a forgotten limit cannot
give a resumed run more rights.

**Saved rows live as long as the run.** The transaction that ends a run deletes them. Rows that are left, for
example after a rollback to an older version, are deleted at boot.

**Off by default.** `server.execution.resume_after_restart` switches saving on. With it off, nothing is saved.

## Alternatives rejected

- **Read it from the events.** They are written by a queue after the fact, some are left out under load, and
  they do not hold results.
- **Write the results to the conversation one by one.** Providers want all results of a response in one
  message, and compaction and pairing depend on that.
- **Copy the arguments into the steps.** The conversation already has them under the same call id.
- **A workflow engine such as Temporal.** A second service to run on one VPS, for two tables.

## Consequences

- Each tool call costs two more small writes, and they wait for the same write lock as everything else.
- Until resuming is built, switching the setting on only costs those writes.
- Calls of subagents and of Code Mode scripts are not saved one by one, only the call that started them.
- The finish check is not saved. It runs again.
