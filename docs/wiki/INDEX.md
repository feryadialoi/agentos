# Wiki index

Read this first, then the page for the feature you are working on. Page
format and upkeep rules are in [CONVENTIONS.md](CONVENTIONS.md).

- [Multi-bot Discord gateway and personas](discord-gateway-and-personas.md): several persona bots in one server process, how a message reaches a turn, and how bots talk to each other.
- [Memory](memory.md): what a bot remembers per Discord user, how recall and forget work, and why it never delays a turn.
- [Durable turns and restarts](durable-turns-and-restarts.md): what happens to a message when the server restarts mid-turn, and why a cut-off turn is not re-run.
- [Permissions and approval cards](permissions-and-approval-cards.md): who may decide a tool call, how the card, grants and timeouts work, and the model that checks it.
- [Auto mode](auto-mode.md): which calls of the operator run without a card, how a reviewer model judges unclear ones, and the trial run before it.
- [Tool safety](tool-safety.md): what an injected prompt can and cannot reach through tools, and the defaults that limit it.
- [Coding handoff](coding-handoff.md): how a chat turn hands coding work to a worker (VPS or Mac), and how the job is contained and reported.
- [Coding harness](coding-harness.md): project rules, command output, trusted read-only tools, the check that must pass before work counts as finished, task list, background commands and undo.
- [Chat in the terminal](terminal-chat.md): the full-screen chat that `agentos` opens, its cards, live output and commands.
- [AgentOS in a code editor (ACP server)](acp-server.md): how Zed and the JetBrains IDEs use AgentOS as their agent, its sessions, modes and permission questions.
- [Reminders and morning brief](reminders-and-morning-brief.md): one-shot and recurring reminders, and reminders that run as a model turn.
- [Owner alerts and digest](owner-alerts-and-digest.md): how the owner hears about a dead bot or failing provider, and the daily summary.
- [Backups and restore](backups-and-restore.md): SQLite snapshot sets, their limits, and the manual restore.
- [Model fallback](model-fallback.md): ordered fallback models, which errors trigger a switch, and the cool-down.
- [Claude subscription](claude-subscription.md): the owner's own Claude plan as a model, through the signed-in `claude` program, for the owner only.
- [Token budgets](token-budgets.md): the usage ledger, daily and per-turn limits, and reservations at admission.
- [Release, deploy and rollback](release-deploy-and-rollback.md): how a release is checked on the VPS and when it is rolled back.
- [Harness scoreboard](harness-scoreboard.md): AgentOS against Claude Code on the same tasks, how it stays fair, and what its report may claim.
- [Evals and verification](evals-and-verification.md): property tests, the TLA+ permission model, the memory and persona evals, and what CI asserts.
