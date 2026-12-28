# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

AgentOS is a Rust coding agent SDK and runtime (Cargo workspace, edition 2024, stable toolchain), with a CLI (`agentos`), an Axum HTTP server, a Discord gateway with persona bots, and an optional Next.js web UI in `agent-studio/`.

## Rules from AGENTS.md

- Read `docs/wiki/INDEX.md` first, then the wiki page for the feature you touch. When behaviour changes, update that page as `docs/wiki/CONVENTIONS.md` says, including its `last_synthesized` date. When a page and the code disagree, the code is right.
- Change code with the edit tool only. Never append or rewrite code through Python scripts, `sed`, `awk`, `echo >>` or similar. If an edit fails to match, read the file again and fix the match.

## Commands

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                                         # all three gates must pass, as in CI

cargo test -p agentos-server                                   # one crate
cargo test -p agentos-cli --bin agentos tui::                  # tests in the binary crate, filtered by path
cargo test -p agentos-runtime some_test_name                   # tests whose path contains the name

cargo run -q -p agentos-cli -- eval run --suite offline-core --trials 1   # offline eval over the mock provider (CI runs it)
cargo run -p agentos-cli -- serve --config ./agentos.jsonc     # run the server from source
make install                                                   # release build into ~/.cargo/bin, then cargo clean
scripts/generate-config-schema.sh                              # after changing config.rs: regenerates docs/schema/
scripts/check-permission-model.sh                              # TLA+ model check of the permission flow (needs Java, not in CI)
```

Agent Studio: `pnpm lint`, `pnpm exec vitest run` and `pnpm build` in `agent-studio/`.

Format only the lines you changed. Do not run `cargo fmt` over a whole crate to fix one diff.

### Run `cargo clean` regularly

The workspace's `target/` grows to many gigabytes, and the test build once filled a 16 GB CI disk. So:

- Run `cargo clean` when you finish a piece of work in a worktree, and before you remove the worktree.
- Run it in any checkout whose `target/` has grown past a few GB (`du -sh target`).
- While working, use `make lint` and `make test P=<crate>`: they build incrementally and run tests in parallel.
- For one-off and release builds keep `target/` small: `CARGO_PROFILE_DEV_DEBUG=0` (as CI does) and `CARGO_INCREMENTAL=0`.
- `make install` already ends with `cargo clean`.

## Local environment gotchas

- `agentos.jsonc` (real config, may hold bot tokens and keys) and `.agentos/` (local SQLite sessions) are gitignored. Never stage them. `agentos.jsonc.example` and `deploy/agentos.jsonc.example` are the committed templates.
- If the shell sets `AGENTOS_DATABASE_URL` to a Postgres that is not reachable, local commands fail to open the session store. Run with `env -u AGENTOS_DATABASE_URL` to use SQLite in `.agentos/sessions.sqlite3`.

## Architecture

Dependencies point inward:

- `agentos-core` holds the contracts and does no I/O: messages, events, the state machine, and the `Provider`, `Tool`, `PermissionPolicy` and `ApprovalHandler` traits.
- The runtime, tools, providers and sessions implement those contracts.
- `agentos` is the SDK facade (`Agent::builder`) on top of them.
- `agentos-server` and `agentos-cli` sit on the SDK.

Every layer can be replaced in tests. `agentos-provider` has a mock provider for that.

Read these together:

- **A turn.** `agentos-runtime` runs the model, tool, model loop. A tool runs only after the permission engine decides, and the default approval handler denies. Delegation, messaging and MCP tools go through the same engine. Responses stream as typed events, and dropping the stream cancels the run.
- **Building an agent.** `crates/agentos-cli/src/main.rs` resolves config (flags, then `AGENTOS_*` env, then `agentos.jsonc`, then `~/.config/agentos/agentos.jsonc`, then defaults; `config_resolve.rs`) into `Agent::builder`. The same builder path serves `agentos run`, the REPL and `agentos serve`.
- **Server.** `agentos-server` owns executions. They queue under bounded limits, keep running after a client disconnects, persist durably, and are marked `interrupted_by_restart` after a restart rather than re-run. `supervisor.rs` shares the run slots across bots. Durable state covers sessions, executions, approvals, the gateway outbox, reminders and budgets, in SQLite locally and Postgres on servers.
- **Discord.** `agentos-gateway` is provider neutral (commands, authorization, confirmations, message catalog). `agentos-gateway-discord` is the adapter. Persona bots load identity packages (`SOUL.md`) from `identities/` through `agentos-identity`.
- **Multi-agent.** `agentos-multi` handles subagents, delegation, mailboxes and git worktree isolation. `agentos-team` runs planned task DAGs in worktrees, merges and gates them.
- **Design records.** Decisions are ADRs in `docs/adr/`. The failure modes and the runbook are in `docs/reliability/`, and the threat model is in `docs/security/`.

## Release

Versioning and releases belong to the pipeline. `release.yml` runs after a successful CI run on `main`: it stamps the version through `AGENTOS_VERSION`, builds the binaries and the Docker image, and deploys to the VPS with `deploy/release-deploy-native.sh`, rolling back on failed checks. Never tag or bump versions locally. A merge to `main` deploys, so changes reach `main` only through a reviewed PR.
