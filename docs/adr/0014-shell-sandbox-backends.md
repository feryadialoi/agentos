# ADR 0014 — Shell sandbox backends (Seatbelt / Bubblewrap)

## Context

The shell tool's containment is cwd binding + env filtering + kill
groups — not an OS sandbox (the module docstring said so from day one).
Phase 6 adds an OS-enforced layer.

## Decision (Jev-assessed, 0.71 — experimental)

- `SandboxPreference { Off, Auto, Seatbelt, Bubblewrap }` on
  `ShellConfig`, `Off` by default (no behavior change).
- **Seatbelt** (macOS): `sandbox-exec -p <profile> sh -c <cmd>` with a
  deny-default profile: broad read/exec allowed (toolchains need it),
  file writes bounded to the workspace and temp dirs, `deny network*`.
  Validated: network call fails inside, command succeeds, workspace
  escape write fails.
- **Bubblewrap** (Linux): `bwrap --unshare-net --die-with-parent`
  skeleton with bind workspace + tmpfs /tmp.
- `Auto` picks the host-native backend; an explicitly requested missing
  backend is a hard execution error (never a silent fallback); metadata
  carries the sandbox label used (`sandbox: seatbelt|bubblewrap|off`).

## Consequences

- Untrusted-ish commands now get an OS-enforced network and write
  boundary where the host supports it; nothing guarantees arbitrary
  build tooling works — the profile is deliberately permissive on reads
  and exec to be practical, and it is still not a strict-zero-trust
  sandbox (that would require keeping tools to dedicated binaries).
- Because the profile bounds *writes* to the workspace, a shell command
  cannot plant files in `~`, `/usr/local` etc., matching the file tools'
  containment model.

## Revisit criteria

Dedicated (per-tool) profiles instead of one generic profile; a stricter
read whitelist; Linux seccomp backend; Windows Job Objects.
