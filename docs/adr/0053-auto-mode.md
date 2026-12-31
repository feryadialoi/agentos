# ADR 0053: Auto mode for the owner's runs

Date: 2026-12-27
Status: Accepted

Spec: `specs/auto-mode.md`. Code: `crates/agentos-tools/src/auto_rules.rs`,
`crates/agentos/src/auto_mode.rs`, `crates/agentos-server/src/auto_log.rs`.

## Context

Every call that changes something raises an approval card. The owner is flooded with
them, and a person who clicks "Allow" all day stops reading. "Always allow" helps only
for commands that were seen before, and it covers a command with any arguments.

## Decision

**Three layers.** Fixed rules clear ordinary file changes and name the calls that always
need a person. A reviewer model judges the rest. Whatever it does not clear raises the
same card as before.

**The rules have the last word.** Neither the reviewer nor an "Always allow" can overrule
"always ask". The rules say "unclear", never "safe", about a command, because they read its
text and not what it does.

**The reviewer sees only the owner's words and the call.** Tool output, files, web text and
the working model's reasons are left out, because text from a web page must not be able to
argue for an approval. It can only choose between running and asking. Every failure means
asking.

**In front of the card, not instead of it.** Auto mode runs where the approval handler is
asked, so policies, denies, the broker and its checked model (ADR 0050) stay as they are.

**A trial run first.** There was no history of refusals to test against: the server deletes
approval requests after 24 hours. `shadow` mode therefore records what auto mode would have
done beside what the owner decided, for 30 days. The owner switches to `auto` in the
configuration. A chat command cannot.

**Changed on 2026-12-31.** The terminal chat starts in `auto` without the trial, by the owner's
decision: the person sits in front of it. A server still starts in `ask`. A command that only
looks, or only writes text into an ordinary file, is now "safe" by the rules. For some calls the
rules accept an "Always allow" of exactly that call, given in the terminal (`AskFirst`).

## Consequences

- An unclear call costs one short model request, and up to 10 s before its card.
- A person can refuse nothing that auto mode ran. The log and `agentos undo` are what is left.
- A project's own scripts run as soon as the reviewer finds `cargo test` ordinary. Auto mode
  is for projects the owner trusts. A sandbox for commands would be the stronger protection.
