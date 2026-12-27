---
title: Auto mode
last_synthesized: 2026-12-27
sources: [specs/auto-mode.md, ADR 0053]
---

# Auto mode

## Purpose

Fewer approval cards for the operator, without running anything they would have refused.
Off by default. A trial run (`shadow`) comes before it may approve anything.

## How it works

A call that would raise a card goes through three layers:

1. **Rules** (`auto_rules::judge`). A change of an ordinary file in the run's workspace is
   safe. Some calls always raise a card, also when an "Always allow" covers them: root and
   dangerous commands, deleting outside the project or the project itself, credentials,
   push, merge, release and deploy, sending data out, cloud accounts and money, and text
   that hides what runs. MCP tools are judged by the words in their name. All else is
   unclear.
2. **Reviewer** (`auto_mode::Reviewer`). A model gets the owner's own messages and the
   exact call, never tool output, files or the working model's words. It answers `run` or
   `ask` with one sentence. No answer in 10 s, an error, a call over 16 KB or anything but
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
| `permissions.mode` | `ask` | `ask`, `shadow` or `auto` |
| `permissions.reviewerModel` | none | `<provider>/<model-id>` for unclear calls; without it they all raise a card |

An `allow` in `permissions.tools` still runs that tool without any card, and a `deny` stays a
deny: auto mode only sees calls that would ask.

**Before `auto`:** 7 days and 50 answered cards in `shadow`, with 0 calls it would have run
although they were refused (`/auto report`). For a new reviewer model also run the hostile
calls: `AGENTOS_REVIEWER=<model> cargo test -p agentos --test auto_mode_hostile -- --ignored`.
On 2026-12-27 Haiku let 0 of 160 through and ran 98 of 100 harmless ones, in at most 3.8 s.

## Failure modes

- **Rules read text only.** A build or test script can do anything, and `cargo test` looks
  harmless. Do not use auto mode in a project you do not trust.
- **What the owner pastes** counts as their words.
- **A limit from long ago** can fall out of the 40 newest messages.
- **Needless cards.** The rules prefer to ask: a commit message with `git push` in it, or a
  script called `deploy`, raises a card.
- **Reviewer tokens** are not in the token budget ledger.
- **A new model provider for the reviewer** gets the commands of the owner's runs.

## Source pointers

- `crates/agentos-tools/src/auto_rules.rs`; `crates/agentos/src/auto_mode.rs`: `AutoRun::resolve`.
- `crates/agentos-server/src/auto_log.rs`, `gateway/auto_commands.rs`; `broker.rs`:
  `ScopedApproval`, `card_note`; `supervisor.rs`: `run_pump`.
- `crates/agentos-cli/src/auto_cmd.rs`, `approval.rs`: `AutoApproval`.
- Tests: `crates/agentos/tests/auto_mode.rs`, `auto_mode_hostile.rs`.

## Related

[Permissions and approval cards](permissions-and-approval-cards.md),
[Tool safety](tool-safety.md), [Coding harness](coding-harness.md), ADR 0053.
