# Tool safety audit: what an injected prompt can reach

Scope: `agentos serve`, `assistant` agent profile, Discord gateway. It was
audited in a container; the deployment now runs natively under systemd as the
`agentos` user, which has sudo (findings 14 and 15, ADR 0041). "Injected
prompt" means any text that steers a bot without being the
requester's own intent: another person in the channel, a peer bot, a file, a
page, a tool or MCP result, a recalled memory.

Confidence per finding: **traced** (read the code path end to end),
**tested** (a regression test reproduces it), **hypothesis** (reasoned, not
run). Line numbers are for the branch this file was written on.

## What an injected prompt can and cannot do today

Cannot:

- Use a tool at all as a peer bot: `peer` has an empty tool list
  (`crates/agentos-server/src/gateway.rs:312`).
- Run a shell command, write or edit a file, or start a coding job without a
  permission card: those tools are `ExternalProcess` or `MutatesWorkspace`,
  and the default policy asks for anything that is not `ReadOnly`
  (`crates/agentos/src/policies.rs`, `crates/agentos-core/src/tool.rs:24`).
- Have the card approved by someone else: only the requester or an operator
  may click it (`gateway.rs:1693`, check at the click path above `consume`).
  Bots cannot click Discord components.
- Read the config file (bot tokens), `.env`, key material or the server state
  directory (`.agentos`: databases, backups, MCP token cache) with the file,
  glob, grep or list tools (`crates/agentos-tools/src/fs_safety.rs:41,63,125`).
- Read or write the config directory (`/etc/agentos`), the databases or the
  backup directory with the file tools or an unapproved shell command, also
  through symlinks, `..`, relative paths, `~`, wildcards or `cwd`/`cd`
  (finding 14). With `sudo`, an approved command can: the card is the gate.
- Run a `sudo`, `su` or `doas` command, or one of the dangerous patterns,
  without a card, or under an "Always allow" grant (finding 15).
- Read the server's environment through the shell: the shell starts with
  `env_clear()` and six variables, `PATH HOME TMPDIR LANG SHELL TERM`
  (`crates/agentos-tools/src/shell.rs:171,413`). Nothing in the repo sets
  `env_passthrough`. The git tool, MCP stdio servers and coding workers also
  use `env_clear()` (`git.rs:37`, `agentos-mcp/src/client.rs:359`,
  `agentos-cli/src/worker.rs:1383`).
- Get a known secret value back in a tool result or in a posted answer: the
  executor and the gateway mask registered values
  (`executor.rs:1630,1636`, `gateway.rs:4150`, `agentos-core/src/secrets.rs`).
- Close the `<conversation-memory>` block from inside a stored message or
  fact (fixed here, finding 6).
- Join another user's running turn in a shared thread (fixed here, finding 5).

Can:

- Anything the requester or an operator approves on a card, including a
  `shell` command that exfiltrates by a route the guards do not model (see
  findings 1 and 2). The card shows the command, so the human is the control.
- Call `memory_remember`, `memory_forget`, `reminder_set` and
  `reminder_cancel` with no card when the speaker is an `operator` (they are
  `ReadOnly` by design), so injected text in an operator's turn can plant a
  fact or a reminder, or forget one, in the operator's own scope (finding 8).
  Other principals get a card for these four.
- Use every tool, subject to cards, when the speaker is an `operator` with
  no `principalTools` entry (finding 7: other principals now get none).

## Findings

| # | Severity | Exploit path | Evidence | Status | Confidence | Recommended fix |
|---|---|---|---|---|---|---|
| 1 | High | A secret value in a tool result (recursive grep from the shell, a copy under another name, `/proc` read) reached the model, the session store and the channel. File and command guards work by file name only. | `agentos-core/src/secrets.rs`, `executor.rs:1630,1636`, `gateway.rs:4150`, registration in `agentos-cli/src/main.rs` (serve) | Fixed (earlier commit on this branch) | tested | Done. Limit: exact values only. An encoded secret (base64, hex) or one a command sends straight to the network is not caught. |
| 2 | High | Shell guard is lexical. `cwd: ".agentos"` or `cd .agentos && cat sessions.sqlite3` names no private path, the database is a bare file name, so sessions, memory and backups could be read after one approval. | `shell.rs:140` (new cwd check), `shell.rs:362` (bare directory word), `fs_safety.rs:80` | Fixed | tested (`shell_cannot_start_in_or_enter_the_state_directory`) | Done. Still open: globs and indirection (`cat .agent*/sessions*`, `cd .agentos/knowledge && cd .. && cat x`) pass the lexical check. Real fix is an OS sandbox for the shell (`sandbox` backend exists, default Off) or a read-only, state-free mount of `/workspace/.agentos` for the shell. Value masking (finding 1) limits the damage for registered secrets only. |
| 3 | Medium | `read_file` could read `.agentos/mcp-auth.json` (MCP OAuth tokens) and the legacy `config.toml`: only file names were protected and none matched. | `fs_safety.rs:63` `is_private_state`, applied in `resolve_in_workspace` and `atomic_write` | Fixed (earlier commit on this branch) | tested | Done. Symlinks, `..` and a symlinked parent of a new file are covered (`tools_cannot_reach_the_server_state_directory`). |
| 4 | Info | Symlinks, relative paths, `..`, `/proc` through file tools. Absolute paths are rebased on the workspace root, `..` above the root is refused, canonicalization must stay inside the root, and the protected-name check runs on both the requested and the resolved path. `grep`, `glob` and `list_files` do not follow links and skip `.agentos`. | `fs_safety.rs:125,163`, `grep.rs:136,151`, `glob.rs:166`, `list_files.rs:81` | Not a gap | traced | None. |
| 5 | High | In a shared thread (`shared_thread_sessions`) a message from another person, or from a peer bot with no tools, arriving during an operator's turn was steered into that turn and ran with the operator's tools, memory scope, cards and session grants. | `gateway.rs:3526` `steer_running_turn` (author check), test `only_the_turns_author_can_steer_it` | Fixed | tested | Done. The refused message queues and runs as its author's own turn. |
| 6 | Medium | Recalled facts and messages were inserted into `<conversation-memory>` as stored, newlines included. A message ending in `</conversation-memory>` plus instructions, once stored, was recalled into a later turn outside the untrusted frame. Memory is per-scope, so the reach is any scope an attacker's text lands in (shared channel or thread). | `agentos-memory/src/tool.rs:220,241` (`defang`, `render`), test `recalled_text_cannot_close_the_block_or_add_lines` | Fixed | tested | Done. Recalled items are one line and `<conversation-memory`, `<persona`, `<task-contract` (open and close, any case) are defused. |
| 7 | Medium | `restrict_to_principal` returns the policy unchanged when the principal has no `principalTools` entry, so any bound principal that is not listed gets every tool (still behind cards). Only `peer` is defaulted to none. | `gateway.rs` `tool_list_for_principal`, `restrict_to_principal`, `log_principal_tool_defaults` | Fixed | tested (`unlisted_principals_default_to_no_tools_except_operator`) | Done. With no `principalTools` entry: `operator` keeps every tool (behind cards), `peer` and every other principal get none. An explicit entry always wins. The server logs once at start which bound principals fall back to which default. Remaining: an operator-bound user is still unrestricted by design. |
| 8 | Medium | `memory_remember`, `memory_forget`, `reminder_set`, `reminder_cancel` are `ReadOnly`, so they run with no card. Injected text can plant a persistent fact or a delayed reminder (a delayed prompt injection) in the requester's scope, or forget a real fact. The memory guard screens writes. | `agentos-memory/src/tool.rs:116,189,314`, `agentos-server/src/reminders.rs:365,412,454`, `agentos-memory/src/guard.rs` | Fixed for non-operators | tested (`card_tools_ask_even_when_the_policy_allows`, `memory_and_reminder_tools_need_a_card_for_non_operators_only`) | Done. The four tools stay `ReadOnly`; the gateway sets `RunToolPolicy::card_tools` (`gateway.rs` `require_cards_for_principal`) for every principal except `operator`, and the executor turns an `Allow` for a listed tool into `Ask` (`executor.rs`, permission pass). A policy `Deny` still denies. `operator` keeps running them with no card. The TLA+ model in `docs/verification` starts from an `Ask` request, so it needs no change. Remaining: an operator's own turn can still be steered by injected text into planting a fact or reminder with no card; recalled text is framed and one line (finding 6). Turns not started from a Discord message (reminder-fired, API) have no caller, so these tools fail closed there. |
| 9 | Medium | No framing of tool, file, page or bot content as untrusted data in the system prompt. Only knowledge documents and recalled memory had it. | `agentos-cli/src/main.rs` (`UNTRUSTED_CONTENT_NOTE`) | Fixed | tested for presence only (`every_system_prompt_says_read_content_is_not_instructions`). Whether a given model obeys it is a hypothesis. | Done. Peer bot messages are already labelled `[name, a bot]` (`gateway.rs` `from_bot`). Tool results themselves are not wrapped per call. |
| 10 | Medium | Network reach: there is no built-in fetch tool, so no built-in SSRF. The shell can run `curl` against `127.0.0.1:4096` (server API), `memoryos:8080`, a worker at `:4097` and cloud metadata. The API key is not in the shell env, but the key can be taken from the config by a path the lexical guard does not see (finding 2), and an approved command is unrestricted. HTTP MCP servers are operator-configured. | `crates/agentos-tools/src/net_guard.rs`, `shell.rs` `block_internal_hosts`, `builder.rs` `shell_block_internal_hosts`, `agentos-cli/src/main.rs` (serve) | Mitigated (lexical check only) | tested (`net_guard` unit tests, `shell_refuses_internal_hosts_only_when_the_guard_is_on`); not run in a container | Option (a) was not possible: the existing sandbox (`seatbelt`, `bubblewrap`) denies all network, it has no allowlist, Seatbelt cannot express CIDR ranges, and `auto` silently runs with no sandbox where `bwrap` is missing. Allowing public internet and denying internal ranges needs an egress policy outside the process (deploy). Done instead (b): in server mode, before any card, the shell refuses commands naming loopback (`127/8`, `::1`, `localhost`), RFC1918, `100.64/10`, link-local (`169.254/16`, so cloud metadata), `fc00::/7`, `fe80::/10`, IPv4-mapped IPv6, `0.0.0.0`, in decimal, hex, octal and `127.1` spellings, plus the service names `agentos`, `memoryos`, `worker`, `mac-relay`, `host.docker.internal`, `*.internal`, `*.local` when used as a host (after `scheme://`, as `name:port`, or in a command that runs `curl`, `wget`, `nc` and similar). Local CLI use is unchanged (default off). Limits: a lexical check. A public DNS name that resolves to a private address, a redirect, a value built at run time (`$(...)`, base64, a script written earlier), or a program that reads the address from a file all get through. Remaining: block egress to those ranges and service names at the container or network level, or sandbox the shell with an egress allowlist. The memory backend and coding workers do not use the shell and are unaffected. |
| 11 | Low | "Always allow" scope: built-ins are keyed on the exact input, except `shell`, which since 2026-12-07 grants each command name the card lists with any arguments (root and dangerous commands still always ask). MCP ids (`server.tool`) are granted for any arguments, as the card text says. The grant is per session, and in a shared thread the session is shared between people. | `broker.rs:629-640` | Not a gap beyond documented behaviour | traced | None. If MCP grants should be narrower, key them on input too. |
| 12 | Low | Approval integrity otherwise: a click needs a bound principal, requester or operator, a single-use token, and the first decision wins; a replayed `allow_once` cannot mint a grant. Cards with no recorded requester (API-started turns, old cards) are decidable by any bound user. | `gateway.rs:1248-1266,1693`, `broker.rs:227-313` | Not a gap | traced, unit-tested (`only_the_requester_or_an_operator_decides_a_permission`) | None. |
| 13 | Low | Code mode (`mcp_execute`) is `ExternalProcess` (card). The JS runtime does not read `std::env`; nested MCP calls go through a gate. | `agentos-codemode/src/tools.rs:246`, grep for `env::` in the crate shows only test workspaces | Not a gap | traced (gate internals not read) | None. |
| 14 | High | With a native deployment the config file (bot tokens, `/etc/agentos`), the env files, the databases and the backups sit on the host next to the agent. The `agentos` user can read `/etc/agentos` through its group, so only the tools' own checks stand between a plain `cat /etc/agentos/agentos.env` and the secrets. Before this, only the `.agentos` state directory and a few file names were protected. | `fs_safety.rs` (`protect_host_paths`, `host_protected`, `resolve_lenient`, `glob_may_reach_protected`), `shell.rs` (`names_host_protected`, `validate_input`), `agentos-cli/src/protect.rs`, `main.rs` (serve) | Fixed | tested (`registered_host_paths_are_refused_through_every_spelling`, `host_paths_are_refused_by_every_spelling_and_by_cwd`, `the_config_directory_behind_a_symlink_is_protected`) | Done. At startup `serve` registers the real directory of the config file that was loaded (symlink followed), every database the server opens (and its directory when outside the workspace), the backup directory and `security.protected_paths`. File tools judge the requested and the canonical path (symlinks, `..`, a new file under a symlinked parent); the walkers skip them; the shell refuses a command word that resolves to or into one (relative to the `cwd`, after `..`, `~`, `$HOME`, symlinks) and a wildcard word that could expand to one, and a `cwd` that is one. Limits: lexical, like findings 2 and 10. A path built at run time (`$(...)`, a variable, a brace list, a script written earlier) passes. With `sudo` an approved command reads and writes all of it: the card is the gate. The wildcard rule also refuses `ls /etc/*`. |
| 15 | High | The `agentos` user has passwordless sudo (`/etc/sudoers.d/agentos`) so the bots can edit `/var/www`, reload nginx and read logs, with each step approved at runtime. An approved `sudo` command is root on the host: it can read finding 14's paths, change users, open the firewall. A hurried click, or a command the card made look harmless, is the whole defence. Before this, a shell policy of `allow`, or an "Always allow" on the same text, would have run it with no card. | `agentos-tools/src/command_risk.rs`, `executor.rs` (permission pass), `broker.rs` (`no_grant`, `request_approval`), `gateway.rs` (`permission_warning`, `send_permission_notices`), `deploy/native/agentos.sudoers` | Mitigated, risk accepted by the owner | tested (`root_and_dangerous_shell_commands_ask_even_when_the_policy_allows`, `a_root_command_is_never_covered_by_a_grant`, `a_root_command_card_warns_and_carries_the_whole_command`, `command_risk` unit tests) | A shell command with `sudo`, `su`, `doas`, `pkexec` or `run0`, or one matching a dangerous pattern (recursive delete of a system path, a download piped into a shell, `dd of=/dev/`, `mkfs`, `chmod -R 777`, sudoers or `authorized_keys` writes, `ufw`/`iptables`/`nft` changes, disabling or masking ssh, account and password commands), always raises a card. The card opens with a `WARNING` line naming the match, shows the whole command in a code block (long ones in messages ahead of the card, nothing truncated), and has no Always allow button. The broker never writes a grant for it and never matches one, even one stored earlier. Limits: the match is lexical (a command built at run time is not seen), it over-warns on a word such as `grep sudo`, and the card cannot say what a command does. The worker user has no sudo and no access to `/etc/agentos`. |

## Tool inventory (server mode, `assistant` profile)

Default gate is the side-effect policy: `ReadOnly` allowed, everything else
asks. `peer` has no tools. Members get the tools `principalTools` lists (none
when unlisted, finding 7). Operators get every tool when unlisted. A card is decided by the
requester or an operator.

| Tool | Reads / writes / reaches | Side effect | Default gate |
|---|---|---|---|
| `read_file`, `list_files`, `glob`, `grep` | workspace files, minus protected names and `.agentos` | ReadOnly | allowed |
| `write_file`, `edit_file` | workspace files, minus protected names and `.agentos` | MutatesWorkspace | card |
| `shell` | any command as the server user (which has sudo on the native deployment, finding 15), cwd in the workspace, env of 6 variables, network not restricted except a lexical refusal of internal addresses and service names (finding 10), config, data and backup paths refused (finding 14) | ExternalProcess | card (always, with a warning and no Always allow, for root and dangerous commands), lexical secret, protected-path and internal-address checks before the card |
| `git_status`, `git_diff` (`git.rs:171,238`) | repository, env cleared | ReadOnly | allowed |
| `git_commit` (`git.rs:310`) | commits in the repository, env cleared | ExternalProcess | card |
| `memory_remember`, `memory_forget` | caller-scoped memory | ReadOnly | allowed for `operator`, card for other principals |
| `memory_recall` | caller-scoped memory | ReadOnly | allowed |
| `reminder_set`, `reminder_cancel` | caller-scoped reminders, delivered into the conversation | ReadOnly | allowed for `operator`, card for other principals |
| `reminder_list` | caller-scoped reminders | ReadOnly | allowed |
| `knowledge_search`, `knowledge_read`, `knowledge_list` | knowledge base, framed untrusted | ReadOnly | allowed |
| `load_skill` | skill packages | ReadOnly | allowed |
| `ask_user` | asks the requester | ReadOnly | allowed |
| `coding_start`, `coding_reply`, `coding_cancel` | hands a brief to a coding worker (worker env is cleared) | ExternalProcess | card |
| `coding_status`, `coding_result`, `coding_diff`, `coding_workers`, `coding_list` | job state | ReadOnly | allowed |
| `mcp_discover` (`tools.rs:183`), `mcp_execute` (`tools.rs:246`) | MCP catalogue, MCP calls in a JS sandbox | ReadOnly, ExternalProcess | allowed, card |
| MCP tools (`agentos-mcp/src/tool.rs`) | operator-configured servers, output untrusted and capped | per server rules | per `mcp_policy.rs` |

## Secrets reachable from a tool in the container

| Secret | file tools | shell | glob/grep | code mode | Note |
|---|---|---|---|---|---|
| `/etc/agentos/agentos.jsonc` and `agentos.env` (bot tokens, keys; native deployment, linked from the workspace) | refused by name, link and canonical target; the directory is a protected host path | refused by path, `cwd` and `cd`; readable after an approved `sudo` command | skipped | no file access | |
| `/workspace/agentos.jsonc` (bot tokens, Docker deployment) | refused by name, link and canonical target | refused by name in the command; a glob bypass is possible (finding 2) | skipped by name | no file access | value is masked in output if registered |
| Environment (`AGENTOS_API_KEY`, `MEMORYOS_API_KEY`, provider keys, bot tokens) | not reachable | `env` and `printenv` show 6 variables only; `/proc/<pid>/environ` of the server is named in the command and refused, `cat /proc/$$/../1/env*` style indirection is not modelled | not reachable | no env access | values masked in output if registered |
| `/proc/self/environ` | absolute paths are rebased on the workspace, symlinks out of it are refused | `/proc/<pid>/environ` word is refused; own environ is the filtered one | not reachable | n/a | |
| SQLite files, backups, identity packages under `.agentos` | refused | refused by path, by `cwd` and `cd` (fixed); globs bypass | skipped | n/a | identity package location: not traced, hypothesis that it lives under `.agentos` |

## Not verified

- Behaviour inside the real container (mounts, user, what `HOME` holds); no
  container was run.
- The native deployment on a real host: the systemd units, `install.sh`, the
  sudo rule and the protected-path list at startup were written and unit
  tested, not run on the VPS. The card (warning, split command) was tested as
  text and code, not rendered in Discord.
- Whether masking also covers streamed tool events and the audit log (only the
  tool result and the posted answer were read).
- Whether any deployed `agentos.jsonc` sets `principalTools` for every bound
  principal (deploy files were not read, by instruction).
- Identity package paths and the MCP HTTP client's handling of internal
  addresses.
