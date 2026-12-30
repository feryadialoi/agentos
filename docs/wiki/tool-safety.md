---
title: Tool safety
last_synthesized: 2026-12-29
sources: [ADR 0049, ADR 0041, ADR 0003, ADR 0014, ADR 0043, specs/web-fetch.md]
---

# Tool safety

## Purpose

A bot reads text it does not control: other people, peer bots, files, web pages,
tool results, recalled memory. Any of it can try to steer the bot. The defaults
limit what such text can reach through tools. The full audit, with a confidence
level per finding, is `docs/security/tool-safety-audit.md`.

## How it works

- **Secret masking.** `agentos serve` registers the secrets it starts with. The
  executor masks a registered value in every tool result and error; the gateway
  masks it in posted answers and in what it records to memory. Exact values only.
- **Protected state directory.** File tools refuse paths under `.agentos`, except
  `knowledge/` and `worktrees/`, and refuse config, `.env`, `*.key`, `*.pem`.
  The shell refuses commands naming those paths or `/proc/<pid>/environ`, and
  refuses the state directory as cwd or command word, before any card.
- **Shell environment.** The shell starts with `env_clear()` and six variables
  (`PATH HOME TMPDIR LANG SHELL TERM`). Git, MCP stdio servers and coding workers
  also clear their environment.
- **No tools by default.** A principal with no `principal_tools` entry gets every
  tool only if it is `operator`; `peer`, `member` and any other role get none. An
  explicit entry wins. The server logs the fallbacks once at start.
- **Cards for writes.** Non-operators need a card for `memory_remember`,
  `memory_forget`, `reminder_set`, `reminder_cancel`
  ([Permissions](permissions-and-approval-cards.md)).
- **Internal address guard.** In server mode the shell refuses commands naming
  loopback, RFC1918, `100.64/10`, link-local and metadata addresses (decimal, hex,
  octal, `127.1`, IPv4-mapped IPv6) and the compose service names when used as
  hosts. Default off for local CLI use.
- **Web pages.** `web_fetch` (coding profile only) resolves the name itself, refuses
  such addresses, and dials the ones it checked, so a public name that leads inside
  does not pass. It uses no proxy. It asks per host, and a redirect to another host is
  not followed (`crates/agentos-tools/src/web_fetch.rs`, `specs/web-fetch.md`).
- **Trust labelling.** Both system prompts say content read from tools, files,
  pages and bots is data and only the person gives instructions. Peer messages are
  labelled `[name, a bot]`. Recalled memory is one line per item with wrapper tags
  defused. Knowledge documents are framed as untrusted.
- **Host paths (ADR 0041).** At start `agentos serve` also protects the real
  directory of the loaded config file (bot tokens), every database it opens and its
  directory, the backup directory, and `security.protected_paths`. File tools check
  the requested and the canonical path; the shell refuses a command word, wildcard
  or cwd that reaches one. A `sudo` command the owner approves can still reach them:
  the card is the gate there.
- **Root and dangerous commands.** `sudo`, `su`, `doas`, recursive deletes of system
  paths, `curl ... | sh`, `dd of=/dev/`, `mkfs`, `chmod -R 777`, sudoers and
  `authorized_keys` writes, firewall changes, disabling ssh and account commands always
  raise a card with a WARNING line and the full command, never offer Always allow, and
  never match a stored grant (`crates/agentos-tools/src/command_risk.rs`).
- **Steering.** In a shared thread only a turn's author can steer it.
- **Tool inventory** and the default gate per tool are in the audit.

## Configuration

`principal_tools`, `user_bindings`, `peer_bots` (Discord safety section of
`docs/guides/configuration.md`). The shell guard is switched on by `agentos serve`
(`crates/agentos/src/builder.rs` `shell_block_internal_hosts`, set from `crates/agentos-cli/src/main.rs`); there is no separate key.
The shell sandbox backend (`seatbelt`, `bubblewrap`) exists and defaults to off (ADR 0014).

## Failure modes

Limits stated in the audit, not fixed:

- The shell guard is lexical. A DNS name that resolves to a private address, a
  redirect, a value built at run time (`$(...)`, base64, a script written earlier)
  or a glob such as `cat .agent*/sessions*` passes. Real fixes: block egress at the
  container network, or sandbox the shell with an egress policy.
- Masking misses encoded secrets and values sent straight to the network. Whether
  it covers streamed tool events and the audit log: unconfirmed.
- An `operator` turn can still be steered by injected text into planting a fact or
  reminder with no card.
- Whether a model obeys the data-not-instructions note is a hypothesis; only its
  presence is tested.
- Not run in a real container; identity package paths and the MCP HTTP client's
  handling of internal addresses were not traced.

Fixed findings: secret value reaching the model (High), shell reading the state
directory by bare file name (High), another user steering an operator's turn
(High), `read_file` on `.agentos/mcp-auth.json`, recalled text closing the memory
block, unlisted principals getting every tool.

## Source pointers

- `crates/agentos-core/src/secrets.rs`; `crates/agentos-runtime/src/executor.rs`
  (masking, card pass).
- `crates/agentos-tools/src/fs_safety.rs` (`is_private_state`), `shell.rs`,
  `net_guard.rs`.
- `crates/agentos-server/src/gateway.rs`: `tool_list_for_principal`,
  `restrict_to_principal`, `require_cards_for_principal`, `steer_running_turn`.
- `crates/agentos-memory/src/tool.rs`: `defang`, `render`.
- `crates/agentos-cli/src/main.rs`: `UNTRUSTED_CONTENT_NOTE`, secret registration.

## Related

[Permissions and approval cards](permissions-and-approval-cards.md),
[Memory](memory.md), [Coding handoff](coding-handoff.md),
`docs/security/threat-model.md`, ADR 0049.
