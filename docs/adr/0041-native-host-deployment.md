# ADR 0041: Native host deployment

Date: 2026-11-16
Status: Accepted

## Context

AgentOS ran on the VPS under Docker Compose: a server container, a worker
container and a relay for the Mac worker. The owner wants the bots to do real
work on the server: edit the sites under `/var/www`, reload nginx, read logs.
Every risky step must be approved by a person, at the moment it happens, in
Discord.

Inside a container the bots cannot do that work. Reaching the host needs
something that is configured before the bot runs.

Safety in AgentOS comes from its own runtime mechanisms: permission cards
decided by the requester or an operator, the tool policies, the refusal of
secret and state paths, and the masking of known secret values. Docker is an
extra layer on top of those, not the control the design relies on.

The worker image also cannot ship opencode or Claude Code. They are installed
and logged in by the owner on a machine, as on the Mac, where `agentos worker`
already runs natively with the host's own CLIs.

## Decision

Run `agentos serve` and `agentos worker` as systemd services on the host.

- `agentos` runs the server. It may use `sudo`, and each use is approved
  through a Discord card.
- `agentos-worker` runs the coding worker with no sudo and its own home for
  clones and worktrees. It uses the CLIs the owner installed for that user.
- Agent tools and the shell refuse the server's own paths: the state
  directory, the directory of the config file that was loaded, the data and
  backup directories and any `security.protected_paths`.
- The approval card warns on `sudo`, `su`, `doas` and a list of dangerous
  commands, shows the command verbatim, and a root command never matches an
  "always allow" grant.
- Releases are a binary attached to the GitHub release. A deploy swaps the
  binary and restarts the units, with the same checks and rollback as before.

## Alternatives rejected

- **Keep Docker with a host operations bridge and a command allowlist.** The
  allowlist is fixed when it is written. The owner wants each risky action
  approved when it is proposed, not decided in advance.
- **Mount host folders into the container.** One mount per need, still decided
  at build time, and a mount that is writable is broad access without a card.
- **Give the container `docker.sock` or the host pid namespace.** Either is
  root on the host with no approval.

## Consequences

- The approval card is the only gate to root. It is mitigated by the warning
  line, the verbatim and unsplit command, and a sudo command never being
  covered by a grant. A person who approves without reading can still lose the
  server. The `agentos` user's sudo rule is a deliberate, documented risk.
- The shell guards are lexical. After the owner approves a `sudo` command,
  that command can read the config, data and backups. The card is the gate.
- Data no longer disappears with a Docker volume prune.
- A deploy swaps a binary instead of building and pulling an image.
- The coding worker runs repository code as an unprivileged host user. That
  user can use anything the host exposes to it, including the owner's CLI
  logins, so it must have no sudo and no access to `/etc/agentos`.
- The Docker image job stays for now so the switch can be undone.
