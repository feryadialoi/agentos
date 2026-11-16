# ADR 0043: Bot-to-bot turns in shared threads

Date: 2026-11-15
Status: Accepted

Builds on ADR 0035. Implemented in PRs #15, #26 and #31.

## Context

Several persona bots run in one process and share threads
(`shared_thread_sessions`). A message from a sibling bot enters the same
session as the people in the thread. On 2026-11-15 one bot greeted the other
three in a thread. All three answered an old `pwd` request from that thread
instead of the greeting, and one posted `<invoke name="shell">...` as its
message. Three causes (PR #26):

- The model saw `[Orbi] ...` as a plain user line. Nothing said it came from
  a bot, and a greeting has nothing to act on, so it fell back to the last
  actionable request.
- Bot-to-bot turns run as the `peer` principal, which has no tools, and the
  model was not told. One model wrote the tool call as text and the gateway
  posted it.
- Bots can mention each other without end.

Later (PR #31) the deploy smoke test (ADR 0048) needed a bot to answer
another bot's ping in the owner's notify channel, and the hop counter
exhausted itself in a channel nobody types in.

## Decision

- **Peer principal, no tools.** A listed sibling bot (`peer_bots`, `extra_bots`)
  is bound as `peer`. `peer` has no tools unless `principal_tools.peer` grants
  some. It also has its own memory scope inside each bot (ADR 0040 addendum).
- **Labelled and noted.** A sibling bot's message is labelled `[Name, a bot]`
  and the turn gets a turn-only note: this is conversation, not a task; reply
  in your own voice; do not resume earlier requests. The note travels in the
  per-turn context, which is never stored.
- **Tools told.** A turn whose role has no tools says so, so the model does
  not try a call.
- **Tool-call markup stripped.** A tool call written as text is cut from the
  answer. An answer that was nothing else becomes the "no output" line
  (`chat.run_no_output`) for a person and silence for another bot. An empty
  answer is never sent.
- **Hop limit 4, expiring after 10 minutes.** Bots may answer each other 4
  times in a row (`MAX_BOT_HOPS`) before a person has to speak in that channel
  or thread. A hop is counted once per message id. Hops older than 10 minutes
  (`BOT_HOP_WINDOW`) no longer count, so a quiet channel does not run out of
  hops for good.
- **Notify channel ping.** A listed peer bot that mentions a bot in the
  `notify_channel` is answered even when that channel is not on
  `channel_allowlist`. The guild allowlist, the peer binding, the mention and
  the hop limit still apply (`peer_ping_in_notify_channel`).
- **Only the author steers.** In a shared thread a message that arrives while
  a turn runs is steered into it only when its author started the turn;
  otherwise it waits and runs as its author's own turn (PR #31).

## Alternatives rejected

- **Ignore all bot messages.** Rejected: personas are meant to talk to each
  other.
- **Treat a Discord reply to a bot's message as a mention.** Considered and
  dropped (PR #17): the existing test `socket_chat_requires_channel_mention_and_joins_threads`
  states on purpose that a reply without a ping is ignored.
- **A permanent hop limit.** Rejected: the smoke test pings a bot twice per
  deploy, and a channel with no people would stay closed.

## Consequences

- The prompt change is unit tested for its text, and the offline persona suite
  checks what each turn sends to the model. Whether a model behaves naturally
  is checked by the live persona suite (ADR 0050), not guaranteed.
- A bot-to-bot loop ends after 4 replies. The hop state is in memory: a
  restart resets it.
- The notify channel accepts peer pings, so a listed peer bot can make another
  bot answer there. The peer has no tools, so the reach is one chat answer.
