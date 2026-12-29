# ADR 0055: Runs that go on after a restart

Date: 2026-12-28
Status: Accepted. Built for API runs, Discord turns and permission cards.

Spec: `specs/durable-execution.md`. Code: `crates/agentos-core/src/run_journal.rs`,
`resume_in_session` in `crates/agentos-runtime/src/executor.rs`,
`crates/agentos-server/src/run_record.rs`, `go_on` and `pause` in
`crates/agentos-server/src/supervisor.rs`, and the tables in `crates/agentos-server/src/persist.rs`.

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

**The conversation is the checkpoint.** A run goes on from its stored messages, not from a copy of its state.
What the messages cannot say is saved beside them: where the run begins (`began`, a position, because stored
messages keep no ids), its turns, tokens and last stop reason, and the calls.

**One path for new and resumed runs.** An answer that is stored already takes the place of the model request.
The code after it is the same, so limits, permissions and the finish check cannot differ.

**An unknown call is never repeated by itself.** Only tools with `Tool::repeatable()` run again. It is `false`
unless a tool says otherwise, because `SideEffect::ReadOnly` also stands on tools that act, such as
`reminder_set`. For the others the model reads that the call may have partly run. When it makes the same call
again, a person decides, whatever grant, rule or auto mode would allow it.

**A planned stop pauses.** The run ends the step it is in and starts no new one. It gets no final status, and
open event streams end without `closed`, so that nobody waits for an end that comes after the restart.

**A crash is a run that is still `running` at boot.** A planned stop leaves none. Three crashes in a row
without a new saved step end the run, because it may be what crashes the server. The steps are counted at
boot, so counting costs no write while the run works.

**Off by default.** `server.execution.resume_after_restart` switches all of it on. With it off, nothing is
saved and every cut-off run ends as failed.

**A Discord run is saved with its address.** The start of the run holds the conversation, the message to reply
to, the author and the reminder, so there is never a run whose answer has nowhere to go. A run without an
address, or whose bot is no longer configured, does not go on. New and resumed turns are followed by the same
code (`follow_turn` in `gateway.rs`). Which follow-ups the run had read is taken from the conversation, not
from an extra write. An answer is posted under a nonce made from the run id, so sending it again after a crash
does not show it twice within the minutes that Discord checks nonces.

**A waiting card stays open.** Its request is saved with the id of the call that asks. At boot the broker
takes over the requests of the runs that go on, so a click counts before the run asks again. The run then finds
the request by its call id and raises no second card. An answer counts only for a call that had not started.
The permission rules run before that, so a rule that denies now wins, and the card is closed. The buttons are
saved in `gateway_card_tokens` until the run ends. A call made by a script has no id and asks again.

## Alternatives rejected

- **Read it from the events.** They are written by a queue after the fact, some are left out under load, and
  they do not hold results.
- **Write the results to the conversation one by one.** Providers want all results of a response in one
  message, and compaction and pairing depend on that.
- **Copy the arguments into the steps.** The conversation already has them under the same call id.
- **A workflow engine such as Temporal.** A second service to run on one VPS, for three tables.
- **Columns in `executions`.** A new table lets an older version start on the same database after a rollback.
- **A timer that writes signs of life.** The newest event or step is good enough for the age limit.

## Consequences

- Each tool call costs two more small writes, and they wait for the same write lock as everything else.
- Each model answer costs one more write.
- A single call that ran for over an hour before a crash counts as too old, and its run ends.
- After a crash a command can still be running. The model is told so.
- Event numbers jump by 100,000 at a restart. A client may have seen events that were never saved.
- Calls of subagents and of Code Mode scripts are not saved one by one, only the call that started them.
- The finish check is not saved. It runs again.
