# ADR 0049: Tool safety defaults for chat turns

Date: 2026-11-15
Status: Accepted

Builds on ADR 0003 (permission model), 0006 (workspace containment), 0014
(shell sandbox) and 0036 (MCP tool policy). Findings, evidence and confidence
levels are in `docs/security/tool-safety-audit.md`. Implemented in PR #31.

## Context

An audit asked what an injected prompt can reach through tools (another person
in the channel, a peer bot, a file, a page, a tool result, a recalled memory).
The audit lists 13 findings (3 High, 6 Medium, 3 Low, 1 Info). The decisions
below fix or mitigate the High and Medium ones.

## Decision

- **Secret masking.** `agentos serve` registers the secrets it starts with
  (tokens and keys in config files, environment variables the config names, and
  every secret-named environment variable). The executor masks a registered
  value in every tool result and error; the gateway masks it in the answer it
  posts and records to memory (`agentos-core/src/secrets.rs`). Exact values
  only.
- **Protected state directory.** File tools refuse paths under `.agentos`
  (databases, backups, MCP token cache), except `knowledge/` and `worktrees/`.
  The shell refuses a command that names such a path or `/proc/<pid>/environ`,
  and refuses the state directory as cwd or as a command word, before any card.
- **Roles without `principal_tools` get no tools, except `operator`.** An
  explicit entry always wins. The server logs once at start which principals
  fall back to which default.
- **Cards for memory and reminder writes from non-operators.**
  `memory_remember`, `memory_forget`, `reminder_set` and `reminder_cancel` stay
  `ReadOnly`, but `RunToolPolicy::card_tools` makes the executor turn an Allow
  into Ask. The gateway sets it for every principal except `operator`. A policy
  Deny still denies.
- **Shell internal address guard.** In server mode (`agentos serve` turns it
  on; default off for local CLI) the shell refuses commands naming loopback,
  RFC1918, `100.64/10`, link-local and metadata addresses in common spellings
  (decimal, hex, octal, `127.1`, IPv4-mapped IPv6), and the compose service names
  (`agentos`, `memoryos`, `worker`, `mac-relay`, `host.docker.internal`,
  `*.internal`, `*.local`) when used as hosts (`crates/agentos-tools/src/net_guard.rs`).
- **Trust labelling.** Both system prompts say that content read from tools,
  files, pages and other bots is data and only the person gives instructions
  (`UNTRUSTED_CONTENT_NOTE`). Recalled memory is one line per item with its
  wrapper tags defused, so a stored message cannot close `<conversation-memory>`.
- **Only a turn's author steers it** in a shared thread (ADR 0043).

## Alternatives rejected

- **A network allowlist through the existing sandbox.** Not possible: the
  `seatbelt` and `bubblewrap` backends deny all network and have no allowlist,
  Seatbelt cannot express CIDR ranges, and `auto` runs with no sandbox where
  `bwrap` is missing. The lexical check was done instead.
- **Cards for operator memory writes.** Not done: `operator` keeps running them
  with no card, so injected text in an operator's turn can still plant a fact or
  a reminder in the operator's own scope.

## Consequences

Limits, all documented in the audit:

- The shell guard is lexical. A public DNS name that resolves to a private
  address, a redirect, a value built at run time, or a glob such as
  `cat .agent*/sessions*` passes. The real fix is egress blocking at the
  container network or an OS sandbox with an egress policy (deploy work, not
  done).
- Masking is for exact values. An encoded secret, or one sent straight to the
  network, is not caught. Whether masking covers streamed tool events and the
  audit log was not read (unconfirmed).
- Whether a given model obeys the data-not-instructions note is a hypothesis;
  only its presence is tested.
- Not run in a real container (audit, "Not verified").
