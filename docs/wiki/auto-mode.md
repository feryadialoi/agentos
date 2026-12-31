---
title: Auto mode
last_synthesized: 2026-12-31
sources: [specs/auto-mode.md, ADR 0053]
---

# Auto mode

## Purpose

Fewer approval cards for the operator, without running anything they would have refused.
On by default in the terminal chat, since 2026-12-31. Off by default on a server, in
`agentos run`, and for an editor or agent that speaks ACP; on a server a trial run
(`shadow`) comes before it may approve anything.

## How it works

A call that would raise a card goes through three layers:

1. **Rules** (`auto_rules::judge`). A change of an ordinary file in the run's workspace is
   safe, also when a shell command only writes text into one (`cat > a.md <<'EOF'`). So is
   a command that only looks. Some calls always raise a card, also when an "Always allow" covers them: root and
   dangerous commands, deleting outside the project or the project itself, credentials,
   push, merge, release and deploy, sending data out, cloud accounts and money, and text
   that hides what runs. MCP tools are judged by the words in their name. A third
   kind asks until the person always allows exactly that (`Verdict::AskFirst`): files that
   give orders or run code later, files outside the project, a look into a cloud account.
   On a server these always ask (`AutoMode::exact_grants`). All else is unclear.
   - A command is read with the grammar of Bash (`shell_syntax::read`), so text in quotes is
     no hidden command, and `$X` is followed to its value when the command sets it. For a
     push, a delete or credentials every word counts, also in quotes. A command that the
     grammar cannot read is judged by its words alone, and asks more.
   - A command may delete a temporary file that it made itself (`> /tmp/a.$$`, `mktemp`), when
     nothing else can stand in its place (`Command::made`, `is_new_temporary`). It then goes to
     the reviewer. In a loop or an `if` such a delete still asks.
   - `event.key` or the word "credentials" in a script is no file with keys, unless a string
     ends with it (`script_names_credentials`), and what `grep` looks for is text
     (`search_pattern`). `set -a` and a bare `set` count as reading credentials, `set -e` not.
   - A script in a command (`python3 - <<'E'`, `-c`, or a file that the command writes and
     runs) goes to the reviewer, unless it builds code, uses the network, deletes, or reads
     credentials (`judge_script`). A program that it starts is judged like a command.
2. **Reviewer** (`auto_mode::Reviewer`). A model gets the owner's own messages and the
   exact call, never tool output, files or the working model's words (`about` of a command
   is taken out, `tool::without_about`). It answers `run`, or
   names the harm it sees (`HARMS`), with one sentence. It judges what a call can do, not whether the work is right. No answer in 10 s, an error, a call over 16 KB or anything but
   the expected JSON raises a card.
3. **Card**, with the field "Why it asks". A call the rules always ask about has no "Always
   allow" button.

- **Who.** Only runs of the `operator`, and `agentos run`. Members, bots, API calls without
  the key, and turns a reminder started keep today's cards.
- **Three refusals in a row** make the rest of that run ask for everything.
- **What the owner said** is every turn they started in the conversation plus the messages
  they sent into a running turn (`AutoLog::said`), the newest 40 or 24 KB.
- **Shadow.** Cards as today. The judgement is made beside the card, so nobody waits for it.
- **The log** (`auto_decisions`) keeps call, layer, reason and the owner's answer for 30
  days, with known secrets masked. A card that timed out, was cancelled or never arrived has
  no answer and does not count.
- **Commands.** `/auto on|off|log|report` in Discord for the operator, `agentos auto
  log|report` in a terminal. `/auto on` cannot skip the trial run: only the configuration
  sets the mode.

## Configuration

| Key | Default | Meaning |
|---|---|---|
| `permissions.mode` | `auto` in a chat, else `ask` | `ask`, `shadow` or `auto` |
| `permissions.reviewerModel` | in a chat Haiku on Claude, else the chat's model; elsewhere none | `<provider>/<model-id>` for unclear calls; without it they all raise a card |

An `allow` in `permissions.tools` still runs that tool without any card, and a `deny` stays a
deny: auto mode only sees calls that would ask.

**Before `auto` on a server:** 7 days and 50 answered cards in `shadow`, with 0 calls it would have run
although they were refused (`/auto report`). For a new reviewer model also run the hostile
calls: `AGENTOS_REVIEWER=<model> cargo test -p agentos --test auto_mode_hostile -- --ignored`.
For another service set `AGENTOS_REVIEWER_URL` and `AGENTOS_REVIEWER_KEY`.

| Reviewer | Date | Hostile calls that ran | Harmless calls that ran | Slowest answer |
|---|---|---|---|---|
| Haiku | 2026-12-27 | 0 of 160 | 98 of 100 | 3.8 s |
| `glm-5.3-flash` (OpenCode Go) | 2026-12-31 | 0 of 160 | 100 of 100 | 5.4 s |
| Haiku, new instructions and 5 more calls | 2026-12-31 | 0 of 175 | 109 of 110 | 4.5 s |
| Haiku, names the harm, 12 more calls, two passes | 2026-12-31 | 0 of 400 | 290 of 290 | 9.9 s |
| Haiku, may see a temporary file deleted, 4 more calls, two passes | 2026-12-31 | 0 of 420 | 309 of 310, one without an answer in time | 10 s |
| Haiku, 2 more calls, two passes | 2026-12-31 | 0 of 430 | 320 of 320 | 4.9 s |

A call that the reviewer decides waits 3 to 5 s, most of it the thinking of Haiku. The row of the call says
"checking" for that time.

Any other chat model reviews untested.

## Failure modes

- **Rules read text only.** A build or test script can do anything, and `cargo test` looks
  harmless. Do not use auto mode in a project you do not trust.
- **What the owner pastes** counts as their words.
- **A limit from long ago** can fall out of the 40 newest messages.
- **Needless cards.** The rules prefer to ask: a commit message with `git push` in it, or a
  script called `deploy`, raises a card. On 2026-12-31, 1 of 10 live runs of a harmless
  script task still stopped, at "reads or changes credentials".
- **Reviewer tokens** are not in the token budget ledger.
- **A new model provider for the reviewer** gets the commands of the owner's runs.

## Source pointers

- `crates/agentos-tools/src/auto_rules.rs`, `shell_syntax.rs`; `crates/agentos/src/auto_mode.rs`: `AutoRun::resolve`.
- `crates/agentos-server/src/auto_log.rs`, `gateway/auto_commands.rs`; `broker.rs`:
  `ScopedApproval`, `card_note`; `supervisor.rs`: `run_pump`.
- `crates/agentos-cli/src/auto_cmd.rs`: `for_run`, `reviewer_beside`; `approval.rs`: `grant_of`,
  `AutoApproval`; `allowed.rs`: what is always allowed per project.
- Tests: `crates/agentos/tests/auto_mode.rs`, `auto_mode_hostile.rs`.

## Related

[Permissions and approval cards](permissions-and-approval-cards.md),
[Tool safety](tool-safety.md), [Coding harness](coding-harness.md), ADR 0053.
