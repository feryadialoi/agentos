//! Gateway message catalog (ADR 0039): every user-visible gateway string
//! has a stable dotted id (`workflow.failed.title`) mapped to a template
//! with named `{placeholders}`. Operators override single templates under
//! `server.gateway.discord.templates`; `locale` picks the base table
//! (English only for now).
//!
//! The English source is a Rust table (`EN` below) rather than an embedded
//! JSON file: the table is checked by the compiler and by the unit tests in
//! this module, needs no parse step that could fail at startup, and keeps
//! every id greppable next to its text.
//!
//! Template syntax: `{name}` is a placeholder (`name` is lowercase ASCII
//! letters, digits and `_`, starting with a letter); `{{` and `}}` are
//! literal braces. Values are inserted once and never re-read as template
//! text. A placeholder the caller does not supply stays visible as
//! `{name}` and is logged once per message id; rendering never panics.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{Display, Write as _};
use std::sync::{Mutex, OnceLock};

use crate::error::GatewayError;

/// The locale used when none is configured.
pub const DEFAULT_LOCALE: &str = "en";

/// Locales with a full base table.
pub const LOCALES: &[&str] = &["en"];

/// Discord rejects a slash command or option description longer than this.
pub const DISCORD_DESCRIPTION_LIMIT: usize = 100;
/// Discord rejects a button label longer than this.
pub const DISCORD_BUTTON_LABEL_LIMIT: usize = 80;
/// Discord rejects a modal title or text input label longer than this.
pub const DISCORD_MODAL_TEXT_LIMIT: usize = 45;
/// Discord rejects a text input placeholder longer than this.
pub const DISCORD_PLACEHOLDER_LIMIT: usize = 100;

/// English base table: `(message id, template)`. Ids are stable; the text
/// is what the gateway sends today. Em dashes are written as `\u{2014}` so
/// the rendered bytes stay exactly as before.
const EN: &[(&str, &str)] = &[
    // Shared card chrome and errors.
    ("card.title", "{identity} \u{2014} {title}"),
    ("error.command_failed", "Command failed"),
    ("error.not_authorized", "Not authorized"),
    ("error.unauthorized", "unauthorized: {reason}"),
    ("error.invalid", "invalid command: {reason}"),
    (
        "error.confirmation_expired",
        "confirmation expired or already used",
    ),
    ("error.duplicate", "duplicate command"),
    ("error.upstream", "agentos service unavailable: {reason}"),
    ("error.delivery", "delivery failed: {reason}"),
    (
        "error.rate_limited",
        "delivery rate limited; retry after {seconds}s",
    ),
    ("error.rejected", "delivery rejected ({status}): {detail}"),
    ("duplicate.title", "Duplicate request ignored"),
    (
        "duplicate.body",
        "This command matches a recent request; nothing was executed twice.",
    ),
    // Authorization refusals.
    (
        "auth.denied.installation",
        "this installation is not in the gateway allowlist",
    ),
    (
        "auth.denied.unbound",
        "this user is not bound to an AgentOS principal; ask an operator to bind your identity",
    ),
    ("auth.denied.scope", "scope is not on the gateway allowlist"),
    (
        "auth.denied.channel",
        "channel is not on the gateway allowlist",
    ),
    (
        "auth.denied.operator_only",
        "state-changing commands need the operator principal",
    ),
    (
        "auth.denied.no_bindings",
        "the gateway is enabled but no user bindings are provisioned",
    ),
    ("auth.denied.all", "all commands are denied"),
    // Deny-all default ports (a core built without a workflow or MCP port).
    ("port.workflow.unconfigured", "no workflow port configured"),
    ("port.mcp.unconfigured", "no MCP port configured"),
    // Slash command registry (Discord descriptions, at most 100 chars).
    ("command.status.description", "AgentOS gateway status"),
    (
        "command.workflows.description",
        "Recent workflows being executed by the team",
    ),
    (
        "command.workflow.description",
        "Inspect one workflow in detail",
    ),
    ("command.workflow.option.id", "The workflow id to inspect"),
    (
        "command.workflow_cancel.description",
        "Preview cancelling one workflow, then confirm or keep it running",
    ),
    (
        "command.workflow_cancel.option.id",
        "The workflow id to cancel",
    ),
    (
        "command.approvals.description",
        "Pending approvals, optionally scoped to a workflow",
    ),
    ("command.approvals.option.workflow", "Scope to one workflow"),
    (
        "command.mcp.description",
        "Manage MCP servers (list/show/tools are read-only; changes are operator actions)",
    ),
    ("command.mcp.option.name", "Configured MCP server name"),
    (
        "command.mcp.list.description",
        "Configured servers with status and tool counts",
    ),
    (
        "command.mcp.show.description",
        "One server's detail (status, last probe, error)",
    ),
    (
        "command.mcp.tools.description",
        "The tool catalog of a connected server",
    ),
    (
        "command.mcp.reconnect.description",
        "Force a fresh connection probe (operator)",
    ),
    (
        "command.mcp.toggle.description",
        "Enable or disable for future runs (operator; confirm button)",
    ),
    (
        "command.mcp.login.description",
        "Start the OAuth sign-in for a remote server (operator)",
    ),
    (
        "command.mcp.logout.description",
        "Discard the stored OAuth tokens (operator)",
    ),
    (
        "command.skills.description",
        "List the skills an agent turn can load",
    ),
    (
        "command.skills.option.name",
        "Filter by skill name or description",
    ),
    ("command.skills.option.page", "Page number"),
    (
        "command.skill.description",
        "Start a chat turn that follows one skill",
    ),
    ("command.skill.option.name", "The skill to use"),
    ("command.skill.option.request", "What to do with it"),
    (
        "command.auto.description",
        "Auto mode: fewer approval cards for the operator",
    ),
    (
        "command.auto.on.description",
        "Use auto mode in this conversation again",
    ),
    (
        "command.auto.off.description",
        "Ask for everything in this conversation",
    ),
    (
        "command.auto.log.description",
        "The latest decisions and their reasons",
    ),
    (
        "command.auto.report.description",
        "What the trial run says about auto mode",
    ),
    ("command.help.description", "List gateway commands"),
    // /auto.
    ("auto.owner_only", "Only the operator can use /auto."),
    (
        "auto.usage",
        "Usage: `/auto on`, `/auto off`, `/auto log` or `/auto report`. `permissions.mode` is `{mode}`.",
    ),
    (
        "auto.not_enabled",
        "Nothing changed: `permissions.mode` is `{mode}` in the configuration. Only `auto` lets calls run by themselves, and only the configuration can set it.",
    ),
    (
        "auto.no_conversation",
        "There is no conversation here yet. Send a message first.",
    ),
    ("auto.on", "Auto mode is on in this conversation."),
    (
        "auto.off",
        "Auto mode is off in this conversation: every call that needs you raises a card.",
    ),
    // Command parsing and help.
    ("usage.workflow_id", "pass `id: <workflow id>`"),
    ("usage.mcp_name", "pass `name: <server name>`"),
    (
        "usage.unknown_mcp_subcommand",
        "unknown /mcp subcommand \u{2014} /help lists the set",
    ),
    (
        "usage.unknown_command",
        "unknown command `{command}` \u{2014} /help lists the command set",
    ),
    (
        "usage.unknown_message_command",
        "unknown message command `{command}` \u{2014} sent as plain text, only /status, /tasks, /new, /sessions, /session <number> and /help are available; full commands like /mcp go through Discord's slash picker (type `/`, then choose the command from the popup)",
    ),
    (
        "help.text",
        "Commands: /status, /workflows, /workflow <id>, /workflow-cancel <id>, /approvals [workflow], /mcp [list], /mcp show|tools|reconnect|toggle|login|logout <name>, /skills [name] [page], /skill <name> [request], /auto on|off|log|report, /help. Typed in chat: /new starts a fresh conversation, /sessions lists earlier ones and /session <number> switches back. MCP state changes (reconnect, toggle, login, logout) need the operator principal; toggles confirm through a button. Turns have no time limit: send /stop or `stop` in the task's thread (mention me in a channel) to cancel one.",
    ),
    ("autocomplete.workflow", "{workflow} \u{2014} {goal}"),
    // /status.
    ("status.title", "AgentOS status"),
    ("status.field.workflows", "Workflows"),
    (
        "status.workflows",
        "{total} total, {active} active, {failed} failed, {blocked} blocked",
    ),
    ("status.field.pending_approvals", "Pending approvals"),
    ("status.field.providers", "Providers"),
    ("status.providers", "{ready} of {total} ready"),
    ("status.field.diagnostics", "Diagnostics"),
    (
        "status.diagnostics.degraded",
        "AgentOS degraded responses served",
    ),
    ("status.field.identity", "Identity"),
    ("status.field.tokens", "Tokens today"),
    ("status.tokens", "{used} used"),
    ("status.tokens.limited", "{used} of {limit} used"),
    (
        "identity.degraded",
        "identity is degraded; using neutral presentation",
    ),
    // /workflows and /workflow.
    ("workflows.title", "Workflows"),
    ("workflows.empty", "No workflows on record."),
    (
        "workflows.row",
        "{goal} · {completed}/{total} tasks · {phase}",
    ),
    (
        "workflows.row.with_failed",
        "{goal} · {completed}/{total} tasks, {failed} failed · {phase}",
    ),
    ("workflow.title", "Workflow {workflow}"),
    ("workflow.field.progress", "Progress"),
    ("workflow.progress", "{completed} of {total} tasks"),
    (
        "workflow.progress.with_failed",
        "{completed} of {total} tasks, {failed} failed",
    ),
    ("workflow.field.phase", "Phase"),
    ("workflow.field.blocked", "Blocked"),
    ("workflow.task", "{title} · {state} ({attempts})"),
    (
        "workflow.task.with_detail",
        "{title} · {state} ({attempts}) \u{2014} {detail}",
    ),
    ("workflow.not_found", "workflow {workflow} not found"),
    // /approvals.
    ("approvals.title", "Pending approvals"),
    ("approvals.empty", "No pending approvals."),
    // /mcp.
    ("mcp.list.title", "MCP servers"),
    (
        "mcp.list.empty",
        "No MCP servers are configured in agentos.jsonc.",
    ),
    ("mcp.list.field.server", "Server"),
    ("mcp.list.line.with_detail", "{line} \u{2014} {detail}"),
    ("mcp.list.more", "and {count} more configured"),
    ("mcp.state.enabled", "enabled"),
    ("mcp.state.disabled", "disabled"),
    ("mcp.tool_count", "{count} tools"),
    ("mcp.server.title", "MCP server {server}"),
    ("mcp.server.field.status", "Status"),
    ("mcp.server.field.transport", "Transport"),
    ("mcp.server.field.tools", "Tools"),
    ("mcp.server.field.detail", "Detail"),
    ("mcp.tools.title", "MCP tools: {server}"),
    (
        "mcp.tools.empty",
        "No tools discovered. Run /mcp reconnect <name> when the server is connected.",
    ),
    ("mcp.tools.more", "and {count} more"),
    ("mcp.toggle.title", "MCP toggle: {server}"),
    (
        "mcp.toggle.confirm.disable",
        "Disabling removes this server's tools from future agent runs. Confirm?",
    ),
    (
        "mcp.toggle.confirm.enable",
        "Enabling makes this server available to future agent runs. Confirm?",
    ),
    ("mcp.toggle.field.current", "Current"),
    ("mcp.toggle.button.enable", "Confirm enable"),
    ("mcp.toggle.button.disable", "Confirm disable"),
    (
        "mcp.toggle.done.enabled",
        "Enabled: future agent runs may use this server.",
    ),
    (
        "mcp.toggle.done.disabled",
        "Disabled: future agent runs skip this server.",
    ),
    ("mcp.login.title", "MCP sign in: {server}"),
    (
        "mcp.login.body",
        "Open the link, approve the server, and the tokens land here. Follow up with /mcp show <name> for the verdict.",
    ),
    ("mcp.login.link", "Authorize"),
    (
        "mcp.logout.detail",
        "Stored OAuth tokens cleared; run /mcp login {server} to link again.",
    ),
    (
        "mcp.auth.linked.title",
        "MCP auth complete \u{2014} {server} linked",
    ),
    (
        "mcp.auth.attention.title",
        "MCP auth needs a look \u{2014} {server}: {status}",
    ),
    ("mcp.auth.body", "Verify probe after sign-in."),
    (
        "mcp.auth.body.tools",
        "Verify probe after sign-in: {count} tool(s) ready for runs.",
    ),
    // MCP action layer outcomes (also the HTTP API's text, which renders
    // them with the English catalog).
    ("mcp.detail.disabled", "disabled at runtime"),
    (
        "mcp.detail.connected",
        "{count} tool(s); protocol {protocol}",
    ),
    ("mcp.detail.protocol_unknown", "unknown"),
    (
        "mcp.detail.connected_no_tools",
        "connected; no tools listed",
    ),
    (
        "mcp.detail.timeout",
        "verify timed out after {seconds}s; the server never finished connecting",
    ),
    (
        "mcp.detail.needs_auth",
        "authentication required; run the oauth login for this server",
    ),
    (
        "mcp.error.not_configured",
        "mcp server `{server}` is not configured",
    ),
    (
        "mcp.error.oauth_needs_url",
        "mcp server {server}: oauth applies to transport \"http\" servers with a url",
    ),
    ("mcp.error.internal", "internal server error"),
    // /skills and /skill.
    ("skills.title", "Skills ({count})"),
    ("skills.item", "{name} ({source})"),
    ("skills.no_match", "No skill matches `{filter}`."),
    ("skills.none", "No skills are installed."),
    ("skills.hint", "Run one with /skill <name> [request]."),
    (
        "skills.page",
        "Page {page} of {pages}; pass `page` for the others.",
    ),
    (
        "skills.invalid",
        "{count} invalid skill packages were skipped; see the server log.",
    ),
    (
        "skill.usage",
        "Pass `name: <skill name>`; /skills lists them.",
    ),
    (
        "skill.channel_disabled",
        "Chat is not enabled in this channel.",
    ),
    (
        "skill.unknown",
        "Unknown skill `{skill}`; /skills lists them.",
    ),
    (
        "skill.already_started",
        "Skill `{skill}` was already started.",
    ),
    (
        "skill.start_failed",
        "I couldn't safely start that skill. Please try again.",
    ),
    ("skill.started", "<@{user}> started skill `{skill}`"),
    (
        "skill.started.with_request",
        "<@{user}> started skill `{skill}`: {request}",
    ),
    ("skill.starting", "Starting skill `{skill}`."),
    // /workflow-cancel.
    ("cancel.title", "Cancel workflow {workflow}"),
    ("cancel.field.phase", "Phase"),
    (
        "cancel.finished",
        "{goal}\n\nThis workflow already finished; there is nothing to cancel.",
    ),
    (
        "cancel.confirm",
        "{goal}\n\nCancelling stops running tasks and drops pending approvals. Confirm?",
    ),
    ("cancel.field.tasks", "Tasks"),
    (
        "cancel.tasks",
        "{running} running, {queued} queued, {blocked} blocked",
    ),
    (
        "cancel.field.approvals_dropped",
        "Pending approvals dropped",
    ),
    ("cancel.button.confirm", "Confirm cancel"),
    ("cancel.button.keep", "Keep running"),
    ("cancel.kept.title", "Kept running: {workflow}"),
    ("cancel.kept.body", "Nothing was cancelled."),
    ("cancel.requested.title", "Cancellation requested"),
    (
        "cancel.requested.body",
        "Workflow {workflow} stops its running tasks; pending approvals are dropped.",
    ),
    ("cancel.not_running.title", "Nothing to cancel"),
    (
        "cancel.not_running.body",
        "Workflow {workflow} is not running on this server (it finished or the server restarted).",
    ),
    // Button and form refusals (only the clicker sees them).
    (
        "click.refused.unknown_button",
        "That button is not part of the gateway command set.",
    ),
    (
        "click.refused.unbound",
        "Not authorized for approval actions.",
    ),
    (
        "click.refused.not_requester",
        "Only the person who asked, or an operator, can decide this permission.",
    ),
    (
        "click.refused.expired",
        "That action expired or was already used \u{2014} ask for a fresh status with /mcp show.",
    ),
    (
        "click.refused.unreadable",
        "That action's context is unreadable.",
    ),
    (
        "click.refused.mcp_unbound",
        "Not authorized for MCP management.",
    ),
    (
        "click.refused.unreadable_approval",
        "That action's context is unreadable; use /approvals.",
    ),
    (
        "click.refused.unreadable_workflow",
        "That action's context is unreadable; use /workflows.",
    ),
    (
        "click.refused.decision_failed",
        "The decision did not record cleanly; use /approvals.",
    ),
    (
        "modal.refused.unknown_form",
        "That form is not part of the gateway command set.",
    ),
    (
        "modal.refused.expired",
        "That form expired or was already used; use /approvals.",
    ),
    (
        "modal.refused.unreadable",
        "That form's context is unreadable; use /approvals.",
    ),
    (
        "modal.refused.not_recorded",
        "The rejection did not record (the approval may already be decided); use /approvals.",
    ),
    // Workflow approvals.
    (
        "approval.requested.title",
        "Approval requested \u{2014} {workflow}",
    ),
    (
        "approval.requested.body",
        "{action}\n\nApproving runs the requested action; rejecting leaves the workflow as-is.\nButtons expire in 5 minutes and work once.",
    ),
    (
        "approval.requested.body.task_retry",
        "{action}\n\nApprove grants one more rework round. Reject cancels the task (retry_denied).\nButtons expire in 5 minutes and work once.",
    ),
    ("approval.budget.rounds", "Rework rounds"),
    ("approval.budget.tasks", "Rework tasks"),
    ("approval.budget.value", "{used} of {allowed}"),
    ("approval.button.approve", "Approve"),
    ("approval.button.reject", "Reject"),
    ("approval.approved.title", "Approved \u{2014} {workflow}"),
    ("approval.declined.title", "Rejected \u{2014} {workflow}"),
    (
        "approval.recorded",
        "The decision is recorded in AgentOS audit history.",
    ),
    ("approval.reject.modal.title", "Reject approval"),
    ("approval.reject.modal.label", "Reason"),
    (
        "approval.reject.modal.placeholder",
        "Optional: why this is rejected",
    ),
    ("approval.rejected.title", "Rejected: {workflow}"),
    (
        "approval.rejected.body",
        "Rejected by {user}\n\nThe decision is recorded in AgentOS audit history.",
    ),
    (
        "approval.rejected.body.with_reason",
        "Rejected by {user}: {reason}\n\nThe decision is recorded in AgentOS audit history.",
    ),
    // Notify-channel attention cards.
    (
        "workflow.failed.title",
        "Workflow failed \u{2014} {workflow}",
    ),
    (
        "workflow.completed.title",
        "Workflow completed \u{2014} {workflow}",
    ),
    (
        "gate.failed.title",
        "Gate failed \u{2014} {workflow} ({gate})",
    ),
    (
        "gate.failed.body",
        "A quality gate failed; the workflow may block or rework.",
    ),
    // Tool permission cards.
    ("permission.card.title", "Permission needed: {tool}"),
    (
        "permission.card.body.tool",
        "Allow once runs this call only. Always allow covers `{tool}` with any arguments for the rest of this session; other tools still ask. It waits for your answer; a new message from you skips it.",
    ),
    (
        "permission.card.body.request",
        "Allow once runs this call only. Always allow covers this exact request for the rest of this session. It waits for your answer; a new message from you skips it.",
    ),
    (
        "permission.card.body.commands",
        "Allow once runs this command only. Always allow lets {commands} run with any arguments for the rest of this session; other commands still ask. It waits for your answer; a new message from you skips it.",
    ),
    (
        "permission.card.body.risky",
        "Allow once runs this command only. There is no Always allow for it: it asks every time. It waits for your answer; a new message from you skips it.",
    ),
    (
        "permission.warning.root",
        "WARNING: this command runs with root privileges ({matched}). It can change or delete anything on this server. Read the whole command below before you allow it.",
    ),
    (
        "permission.warning.danger",
        "WARNING: dangerous command ({matched}). Read the whole command below before you allow it.",
    ),
    ("permission.card.field.command", "Command"),
    ("permission.card.field.reason", "Why it asks"),
    (
        "permission.card.command.split",
        "The full command is in the {count} messages above this card.",
    ),
    (
        "permission.card.command.part",
        "Command part {part} of {count}",
    ),
    ("permission.card.field.action", "Action"),
    ("permission.card.field.access", "Access"),
    ("permission.card.field.tools", "Tools"),
    ("permission.button.allow_once", "Allow once"),
    ("permission.button.always_allow", "Always allow"),
    ("permission.button.deny", "Deny"),
    (
        "permission.click.request_unavailable",
        "Request details unavailable",
    ),
    ("permission.click.tool_unknown", "this tool"),
    (
        "permission.refused.conflict",
        "This request was already decided differently, so your click changed nothing.",
    ),
    (
        "permission.refused.expired",
        "This request already ended (it timed out or the turn stopped), so nothing ran. Ask again and I'll re-request.",
    ),
    (
        "permission.refused.not_found",
        "This request is no longer pending, so your click changed nothing.",
    ),
    (
        "permission.refused.failed",
        "That permission decision did not record, so nothing changed. Please try again.",
    ),
    ("permission.session.title", "Allowed for this session"),
    (
        "permission.session.tool",
        "`{tool}` runs without asking until the session ends; other tools still ask.",
    ),
    (
        "permission.session.request",
        "This exact request runs without asking until the session ends.",
    ),
    (
        "permission.session.commands",
        "What the card named runs without asking until the session ends; other commands still ask.",
    ),
    ("permission.allowed.title", "Granted, continuing"),
    ("permission.denied.title", "Denied"),
    (
        "permission.denied.body",
        "The turn continues without this tool.",
    ),
    ("permission.fallback.tool", "Unknown tool"),
    (
        "permission.fallback.request",
        "Request details are temporarily unavailable",
    ),
    ("permission.fallback.access", "unknown"),
    (
        "permission.summary.codemode",
        "Run a sandboxed MCP workflow (see Tools for what it calls)",
    ),
    ("permission.summary.command", "Run command: `{command}`"),
    (
        "permission.summary.command.unavailable",
        "Run a command (command details unavailable)",
    ),
    ("permission.summary.read", "Read `{path}`"),
    (
        "permission.summary.read.no_path",
        "Read a file (path unavailable)",
    ),
    ("permission.summary.write", "Write `{path}`"),
    (
        "permission.summary.write.no_path",
        "Write a file (path unavailable)",
    ),
    ("permission.summary.edit", "Edit `{path}`"),
    (
        "permission.summary.edit.no_path",
        "Edit a file (path unavailable)",
    ),
    ("permission.summary.list", "List `{path}`"),
    (
        "permission.summary.list.no_path",
        "List a file (path unavailable)",
    ),
    (
        "permission.summary.search.pattern_in_path",
        "Search for `{pattern}` in `{path}`",
    ),
    (
        "permission.summary.search.pattern",
        "Search for `{pattern}`",
    ),
    ("permission.summary.search.path", "Search in `{path}`"),
    ("permission.summary.search", "Search project files"),
    ("permission.summary.find", "Find files matching `{pattern}`"),
    ("permission.summary.git_status", "Inspect Git status"),
    ("permission.summary.git_diff", "Inspect Git changes"),
    (
        "permission.summary.call.no_arguments",
        "Call `{tool}` with no arguments",
    ),
    (
        "permission.summary.call",
        "Call `{tool}` with: `{arguments}`",
    ),
    ("permission.redacted", "[redacted]"),
    // Clarifying question cards (`ask_user`).
    ("question.card.title", "A question for you"),
    (
        "question.card.body",
        "{question}\n\nOnly the person asked, or an operator, can answer. Unanswered, it expires in {minutes} min.",
    ),
    ("question.button.answer", "Answer"),
    ("question.modal.title", "Your answer"),
    ("question.modal.label", "Answer"),
    ("question.answered.title", "Answered"),
    ("question.answered.body", "{question}\n\n{user}: {answer}"),
    ("question.expired.title", "Question expired"),
    (
        "question.expired.body",
        "{question}\n\nNobody answered in time, so I continued without an answer.",
    ),
    ("question.withdrawn.title", "Question withdrawn"),
    (
        "question.withdrawn.body",
        "{question}\n\nThe turn stopped before anyone answered.",
    ),
    (
        "question.refused.answered",
        "This question was already answered.",
    ),
    (
        "question.refused.not_requester",
        "Only the person who was asked, or an operator, can answer this question.",
    ),
    (
        "question.refused.empty",
        "The answer was empty, so nothing was sent. Please try again.",
    ),
    // Chat turns.
    (
        "chat.identity_unverified",
        "I couldn't verify your AgentOS identity",
    ),
    ("chat.internal_error", "internal error: {error}"),
    (
        "chat.output_dir_failed",
        "I couldn't prepare the requested output directory: {error}",
    ),
    (
        "chat.artifact_missing",
        "The run stopped without creating `{path}`. I did not mark the requested artifact as delivered.",
    ),
    (
        "chat.busy.queue",
        "Queued behind the current task. Send `/stop` to cancel the active task and clear pending follow-ups.",
    ),
    (
        "chat.busy.interrupt",
        "Stopping the current task; your message is queued to run next.",
    ),
    (
        "chat.busy.steer",
        "Got it. I\u{2019}ll take that into account at my next step, without restarting the current task.",
    ),
    (
        "chat.busy.queue_failed",
        "I couldn't safely queue that message. Please try again after the current task finishes.",
    ),
    (
        "chat.restarted",
        "I was restarted while working on your last message, so I stopped. Nothing is still running in the background. Please send it again.",
    ),
    (
        "chat.restarted.uncertain",
        "I was restarted while working on your last message, so I stopped. Nothing is still running in the background. These steps had started, and I don't know whether they finished:\n{calls}\nPlease check them before you send the message again.",
    ),
    ("chat.restarted.more", "\u{2022} and {count} more"),
    ("chat.command_failed", "command failed: {error}"),
    (
        "chat.permission_expired",
        "that tool approval expired, so I stopped this turn safely \u{2014} nothing is still running in the background",
    ),
    (
        "chat.permission_undeliverable",
        "I couldn't post the approval card for a tool I needed, so I stopped this turn safely. Nothing is still running in the background.",
    ),
    ("chat.run_failed", "run failed: {detail}"),
    ("chat.run_failed.no_detail", "run failed without detail"),
    ("chat.run_no_output", "run ended without output"),
    // Token budgets. `{reset}` is the reset time in unix seconds.
    (
        "chat.budget.user_limit",
        "You have used up today's token budget with this bot, so I can't take this message. The budget resets at 00:00 UTC, <t:{reset}:R>.",
    ),
    (
        "chat.budget.bot_limit",
        "This bot has used up its token budget for today, so I can't take this message. The budget resets at 00:00 UTC, <t:{reset}:R>.",
    ),
    (
        "chat.budget.global_limit",
        "Today's token budget for all bots is used up, so I can't take this message. The budget resets at 00:00 UTC, <t:{reset}:R>.",
    ),
    (
        "chat.budget.turn_cap",
        "I stopped this turn because it reached the limit of {limit} tokens for one turn. Nothing is still running in the background.",
    ),
    ("chat.thread.default_name", "AgentOS task"),
    (
        "reset.done",
        "started a fresh active transcript for this channel \u{2014} durable long-term memory, workflows, and approvals are unaffected",
    ),
    (
        "reset.nothing",
        "no prior conversation to reset \u{2014} this channel already starts fresh ({session})",
    ),
    (
        "stop.failed",
        "I couldn't stop the current task; it may still be running. Send `/stop` again to retry.",
    ),
    (
        "stop.done",
        "Stopped the current task and cleared its queued follow-ups. Any pending permission request for it is no longer valid.",
    ),
    (
        "stop.idle",
        "Nothing is running in this conversation right now.",
    ),
    // Chat progress line.
    ("progress.line", "\u{23f3} {activity} ({seconds}s elapsed)"),
    ("progress.thinking", "Thinking\u{2026}"),
    (
        "progress.approval_received",
        "Approval received; continuing\u{2026}",
    ),
    ("progress.step", "Working through step {step}\u{2026}"),
    ("progress.writing", "Writing the response\u{2026}"),
    ("progress.checking", "Checking the result\u{2026}"),
    ("progress.adjusting", "Adjusting the approach\u{2026}"),
    (
        "progress.compacting",
        "Organizing the conversation context\u{2026}",
    ),
    (
        "progress.waiting_approval",
        "Waiting for approval: {request}\u{2026}",
    ),
    ("progress.waiting_answer", "Waiting for your answer\u{2026}"),
    ("progress.tool.command", "Running command\u{2026}"),
    ("progress.tool.read", "Reading file\u{2026}"),
    ("progress.tool.read.path", "Reading `{path}`\u{2026}"),
    ("progress.tool.write", "Writing file\u{2026}"),
    ("progress.tool.write.path", "Writing `{path}`\u{2026}"),
    ("progress.tool.edit", "Editing files\u{2026}"),
    ("progress.tool.edit_file", "Editing file\u{2026}"),
    ("progress.tool.edit.path", "Editing `{path}`\u{2026}"),
    ("progress.tool.find", "Finding files\u{2026}"),
    ("progress.tool.search", "Searching code\u{2026}"),
    ("progress.tool.search.path", "Searching in `{path}`\u{2026}"),
    ("progress.tool.git", "Checking Git changes\u{2026}"),
    ("progress.tool.other", "Using a tool\u{2026}"),
    // Quiet-hours digest.
    ("digest.title", "Overnight digest"),
    ("digest.title.paged", "Overnight digest ({page} of {pages})"),
    (
        "digest.body.one",
        "{count} notification was held during quiet hours.",
    ),
    (
        "digest.body.one.window",
        "{count} notification was held during quiet hours ({window}).",
    ),
    (
        "digest.body.other",
        "{count} notifications were held during quiet hours.",
    ),
    (
        "digest.body.other.window",
        "{count} notifications were held during quiet hours ({window}).",
    ),
    ("digest.window", "{start} to {end} UTC{offset}"),
    ("digest.item", "{time}: {outcome}"),
    ("digest.item.untitled", "Notification"),
    ("digest.item.no_detail", "(no detail)"),
    ("digest.item.unreadable.label", "Held notification #{id}"),
    (
        "digest.item.unreadable",
        "{time}: the stored message could not be read",
    ),
    // Studio test message.
    ("test_message.title", "AgentOS test message"),
    (
        "test_message.body",
        "Test message from AgentOS Studio. Gateway delivery through the outbox works.",
    ),
];

/// One named value for [`Catalog::render`]. `Sync` so a rendered call can
/// sit inside an `.await` expression of a `Send` future.
pub type Arg<'a> = (&'a str, &'a (dyn Display + Sync));

/// A configuration problem with `locale` or `templates`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    #[error("unknown gateway locale {locale:?}; supported locales: {supported}")]
    UnknownLocale { locale: String, supported: String },
    #[error("templates: unknown message id {id:?}; the id list is in docs/guides/configuration.md")]
    UnknownId { id: String },
    #[error(
        "templates[{id:?}]: `{{{placeholder}}}` is not a placeholder of this message (available: {available})"
    )]
    UnknownPlaceholder {
        id: String,
        placeholder: String,
        available: String,
    },
    #[error("templates[{id:?}]: {reason}")]
    Syntax { id: String, reason: String },
    #[error("templates[{id:?}]: {length} characters; Discord accepts 1 to {max} here")]
    Length {
        id: String,
        length: usize,
        max: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Text(String),
    Slot(String),
}

fn placeholder_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Splits a template into literal text and placeholders.
fn parse(template: &str) -> Result<Vec<Segment>, String> {
    let mut segments = Vec::new();
    let mut text = String::new();
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                text.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                text.push('}');
            }
            '{' => {
                let mut name = String::new();
                let mut closed = false;
                for next in chars.by_ref() {
                    if next == '}' {
                        closed = true;
                        break;
                    }
                    name.push(next);
                }
                if !closed {
                    return Err("unclosed `{`; write `{{` for a literal brace".into());
                }
                if !placeholder_name_ok(&name) {
                    return Err(format!(
                        "`{{{name}}}` is not a placeholder name (lowercase letters, digits and `_`); write `{{{{` for a literal brace"
                    ));
                }
                if !text.is_empty() {
                    segments.push(Segment::Text(std::mem::take(&mut text)));
                }
                segments.push(Segment::Slot(name));
            }
            '}' => return Err("unmatched `}`; write `}}` for a literal brace".into()),
            other => text.push(other),
        }
    }
    if !text.is_empty() {
        segments.push(Segment::Text(text));
    }
    Ok(segments)
}

fn slots(segments: &[Segment]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for segment in segments {
        if let Segment::Slot(name) = segment
            && !names.contains(name)
        {
            names.push(name.clone());
        }
    }
    names
}

struct BaseEntry {
    segments: Vec<Segment>,
    placeholders: Vec<String>,
}

/// The parsed English table. The table is constant and every entry is
/// checked by `english_table_is_well_formed`, so a parse failure here is a
/// build-time mistake, not a runtime condition.
fn base() -> &'static HashMap<&'static str, BaseEntry> {
    static BASE: OnceLock<HashMap<&'static str, BaseEntry>> = OnceLock::new();
    BASE.get_or_init(|| {
        EN.iter()
            .map(|(id, template)| {
                let segments = parse(template).expect("English catalog templates are well formed");
                let placeholders = slots(&segments);
                (
                    *id,
                    BaseEntry {
                        segments,
                        placeholders,
                    },
                )
            })
            .collect()
    })
}

/// The Discord length limit an id's text must fit, if any.
pub fn max_chars(id: &str) -> Option<usize> {
    if id.starts_with("command.") {
        Some(DISCORD_DESCRIPTION_LIMIT)
    } else if id.contains(".button.") {
        Some(DISCORD_BUTTON_LABEL_LIMIT)
    } else if matches!(
        id,
        "approval.reject.modal.title"
            | "approval.reject.modal.label"
            | "question.modal.title"
            | "question.modal.label"
    ) {
        Some(DISCORD_MODAL_TEXT_LIMIT)
    } else if id == "approval.reject.modal.placeholder" {
        Some(DISCORD_PLACEHOLDER_LIMIT)
    } else {
        None
    }
}

/// Immutable message catalog for one deployment: the locale's base table
/// plus validated operator overrides. Share it as `Arc<Catalog>`.
pub struct Catalog {
    locale: String,
    overrides: HashMap<String, Vec<Segment>>,
    /// Ids (and `id:placeholder` pairs) already logged as incomplete, so
    /// a hot path warns once instead of on every message.
    warned: Mutex<HashSet<String>>,
}

impl std::fmt::Debug for Catalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut overridden: Vec<&String> = self.overrides.keys().collect();
        overridden.sort();
        f.debug_struct("Catalog")
            .field("locale", &self.locale)
            .field("overrides", &overridden)
            .finish()
    }
}

impl Default for Catalog {
    fn default() -> Self {
        Self::english()
    }
}

impl Catalog {
    /// The built-in English catalog with no overrides.
    pub fn english() -> Self {
        Self {
            locale: DEFAULT_LOCALE.to_owned(),
            overrides: HashMap::new(),
            warned: Mutex::new(HashSet::new()),
        }
    }

    /// A catalog for `locale` with operator `overrides` (`id -> template`).
    /// Fails on an unknown locale, an unknown id, a malformed template, a
    /// placeholder the id does not provide, or text over a Discord limit.
    pub fn new(locale: &str, overrides: &BTreeMap<String, String>) -> Result<Self, CatalogError> {
        Self::validate_locale(locale)?;
        let mut parsed = HashMap::new();
        for (id, template) in overrides {
            parsed.insert(id.clone(), validate_override(id, template)?);
        }
        Ok(Self {
            locale: locale.to_owned(),
            overrides: parsed,
            warned: Mutex::new(HashSet::new()),
        })
    }

    /// Checks `locale` alone (config load).
    pub fn validate_locale(locale: &str) -> Result<(), CatalogError> {
        if LOCALES.contains(&locale) {
            Ok(())
        } else {
            Err(CatalogError::UnknownLocale {
                locale: locale.to_owned(),
                supported: LOCALES.join(", "),
            })
        }
    }

    /// Checks `templates` alone (config load). Placeholders belong to the
    /// message id, not the locale, so this does not need the locale.
    pub fn validate_templates(overrides: &BTreeMap<String, String>) -> Result<(), CatalogError> {
        for (id, template) in overrides {
            validate_override(id, template)?;
        }
        Ok(())
    }

    pub fn locale(&self) -> &str {
        &self.locale
    }

    /// Every message id, in table order.
    pub fn ids() -> Vec<&'static str> {
        EN.iter().map(|(id, _)| *id).collect()
    }

    /// The placeholders an id provides, in order of first use.
    pub fn placeholders(id: &str) -> Option<&'static [String]> {
        base().get(id).map(|entry| entry.placeholders.as_slice())
    }

    /// Renders `id` with named values. A missing value leaves its `{name}`
    /// token visible and is logged once; an unknown id renders as the id.
    pub fn render(&self, id: &str, args: &[Arg<'_>]) -> String {
        let segments = match self.overrides.get(id) {
            Some(segments) => segments,
            None => match base().get(id) {
                Some(entry) => &entry.segments,
                None => {
                    debug_assert!(false, "unknown gateway message id {id:?}");
                    self.warn_once(id, || {
                        tracing::warn!(id, "unknown gateway message id");
                    });
                    return id.to_owned();
                }
            },
        };
        let mut out = String::new();
        for segment in segments {
            match segment {
                Segment::Text(text) => out.push_str(text),
                Segment::Slot(name) => match args.iter().find(|(key, _)| key == name) {
                    Some((_, value)) => {
                        let _ = write!(out, "{value}");
                    }
                    None => {
                        self.warn_once(&format!("{id}:{name}"), || {
                            tracing::warn!(
                                id,
                                placeholder = %name,
                                "gateway message rendered without a placeholder value"
                            );
                        });
                        out.push('{');
                        out.push_str(name);
                        out.push('}');
                    }
                },
            }
        }
        out
    }

    /// Renders an id that takes no placeholders.
    pub fn text(&self, id: &str) -> String {
        self.render(id, &[])
    }

    /// The user-facing text of a gateway error (the same words as its
    /// `Display`, which logs and audit rows keep using).
    pub fn error_text(&self, error: &GatewayError) -> String {
        match error {
            GatewayError::Unauthorized(reason) => {
                self.render("error.unauthorized", &[("reason", reason)])
            }
            GatewayError::Invalid(reason) => self.render("error.invalid", &[("reason", reason)]),
            GatewayError::ConfirmationExpired => self.text("error.confirmation_expired"),
            GatewayError::Duplicate => self.text("error.duplicate"),
            GatewayError::Upstream(reason) => self.render("error.upstream", &[("reason", reason)]),
            GatewayError::Delivery(reason) => self.render("error.delivery", &[("reason", reason)]),
            GatewayError::RateLimited { retry_after } => self.render(
                "error.rate_limited",
                &[("seconds", &format!("{:.3}", retry_after.as_secs_f64()))],
            ),
            GatewayError::Rejected { status, detail } => {
                self.render("error.rejected", &[("status", status), ("detail", detail)])
            }
        }
    }

    fn warn_once(&self, key: &str, log: impl FnOnce()) {
        let first = self
            .warned
            .lock()
            .map(|mut warned| warned.insert(key.to_owned()))
            .unwrap_or(false);
        if first {
            log();
        }
    }
}

fn validate_override(id: &str, template: &str) -> Result<Vec<Segment>, CatalogError> {
    let Some(entry) = base().get(id) else {
        return Err(CatalogError::UnknownId { id: id.to_owned() });
    };
    let segments = parse(template).map_err(|reason| CatalogError::Syntax {
        id: id.to_owned(),
        reason,
    })?;
    for name in slots(&segments) {
        if !entry.placeholders.contains(&name) {
            return Err(CatalogError::UnknownPlaceholder {
                id: id.to_owned(),
                placeholder: name,
                available: if entry.placeholders.is_empty() {
                    "none".to_owned()
                } else {
                    entry
                        .placeholders
                        .iter()
                        .map(|name| format!("{{{name}}}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                },
            });
        }
    }
    if let Some(max) = max_chars(id) {
        // Limited ids take no placeholders, so the template is the text.
        let length = template.chars().count();
        if length == 0 || length > max {
            return Err(CatalogError::Length {
                id: id.to_owned(),
                length,
                max,
            });
        }
    }
    Ok(segments)
}

/// The message id reference for the configuration guide: one row per id
/// with its placeholders and Discord limit. `docs_list_matches_the_catalog`
/// keeps the guide in step with this output.
pub fn id_table_markdown() -> String {
    let mut out = String::from("| Message id | Placeholders | Limit |\n|---|---|---|\n");
    for (id, _) in EN {
        let placeholders = Catalog::placeholders(id).unwrap_or_default();
        let placeholders = if placeholders.is_empty() {
            "none".to_owned()
        } else {
            placeholders
                .iter()
                .map(|name| format!("`{{{name}}}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let limit = max_chars(id).map_or_else(|| "none".to_owned(), |max| format!("{max} chars"));
        let _ = writeln!(out, "| `{id}` | {placeholders} | {limit} |");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overrides(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
            .collect()
    }

    #[test]
    fn english_table_is_well_formed() {
        let mut seen = HashSet::new();
        for (id, template) in EN {
            assert!(seen.insert(*id), "duplicate message id {id}");
            assert!(
                id.split('.')
                    .all(|part| !part.is_empty() && placeholder_name_ok(part)),
                "id {id} is not dotted lowercase"
            );
            let segments = parse(template).unwrap_or_else(|error| panic!("{id}: {error}"));
            if let Some(max) = max_chars(id) {
                assert!(
                    slots(&segments).is_empty(),
                    "{id} has a Discord limit, so it must not take placeholders"
                );
                let length = template.chars().count();
                assert!((1..=max).contains(&length), "{id} is {length} chars");
            }
        }
    }

    /// Renders every id with a sample value per placeholder: nothing is
    /// left unresolved and every value lands in the output.
    #[test]
    fn every_id_renders_with_sample_values() {
        let catalog = Catalog::english();
        for id in Catalog::ids() {
            let names = Catalog::placeholders(id).expect("known id");
            let values: Vec<String> = names.iter().map(|name| format!("<{name}>")).collect();
            let args: Vec<Arg<'_>> = names
                .iter()
                .zip(&values)
                .map(|(name, value)| (name.as_str(), value as &(dyn Display + Sync)))
                .collect();
            let rendered = catalog.render(id, &args);
            assert!(!rendered.is_empty(), "{id} renders empty");
            for (name, value) in names.iter().zip(&values) {
                assert!(rendered.contains(value), "{id} dropped {name}: {rendered}");
                assert!(
                    !rendered.contains(&format!("{{{name}}}")),
                    "{id} left {{{name}}} unresolved: {rendered}"
                );
            }
        }
    }

    #[test]
    fn render_fills_named_placeholders_once() {
        let catalog = Catalog::english();
        assert_eq!(
            catalog.render(
                "gate.failed.title",
                &[("workflow", &"wf-1"), ("gate", &"lint")]
            ),
            "Gate failed \u{2014} wf-1 (lint)"
        );
        // Values are never re-read as template text.
        assert_eq!(
            catalog.render("workflow.title", &[("workflow", &"{goal}")]),
            "Workflow {goal}"
        );
        assert_eq!(
            catalog.render("status.providers", &[("ready", &2), ("total", &3)]),
            "2 of 3 ready"
        );
    }

    #[test]
    fn missing_placeholder_value_stays_visible_without_panicking() {
        let catalog = Catalog::english();
        let first = catalog.render("gate.failed.title", &[("workflow", &"wf-1")]);
        assert_eq!(first, "Gate failed \u{2014} wf-1 ({gate})");
        // A second render logs nothing new and renders the same way.
        let second = catalog.render("gate.failed.title", &[("workflow", &"wf-1")]);
        assert_eq!(first, second);
        assert_eq!(catalog.warned.lock().expect("warned").len(), 1);
    }

    #[test]
    fn overrides_replace_one_template_and_may_drop_placeholders() {
        let catalog = Catalog::new(
            "en",
            &overrides(&[
                ("workflow.failed.title", "FAILED {workflow}"),
                ("approval.recorded", "Logged."),
                ("gate.failed.title", "A gate failed {{{gate}}}"),
            ]),
        )
        .expect("valid overrides");
        assert_eq!(
            catalog.render("workflow.failed.title", &[("workflow", &"wf-9")]),
            "FAILED wf-9"
        );
        assert_eq!(catalog.text("approval.recorded"), "Logged.");
        assert_eq!(
            catalog.render(
                "gate.failed.title",
                &[("workflow", &"wf"), ("gate", &"lint")]
            ),
            "A gate failed {lint}"
        );
        // Untouched ids keep the English text.
        assert_eq!(catalog.text("status.title"), "AgentOS status");
    }

    #[test]
    fn unknown_override_id_is_rejected_by_name() {
        let error = Catalog::new("en", &overrides(&[("workflow.exploded", "boom")]))
            .expect_err("unknown id");
        assert_eq!(
            error,
            CatalogError::UnknownId {
                id: "workflow.exploded".into()
            }
        );
        assert!(error.to_string().contains("\"workflow.exploded\""));
    }

    #[test]
    fn override_with_a_foreign_placeholder_is_rejected() {
        let error = Catalog::new(
            "en",
            &overrides(&[("workflow.failed.title", "{workflow} failed at {gate}")]),
        )
        .expect_err("bad placeholder");
        assert_eq!(
            error,
            CatalogError::UnknownPlaceholder {
                id: "workflow.failed.title".into(),
                placeholder: "gate".into(),
                available: "{workflow}".into(),
            }
        );
        assert!(error.to_string().contains("`{gate}`"), "{error}");
    }

    #[test]
    fn malformed_override_is_rejected() {
        for bad in ["{workflow", "a } b", "{Workflow}", "{}"] {
            let error =
                Catalog::new("en", &overrides(&[("workflow.failed.title", bad)])).expect_err(bad);
            assert!(
                matches!(error, CatalogError::Syntax { .. }),
                "{bad}: {error}"
            );
        }
    }

    #[test]
    fn unknown_locale_is_rejected() {
        let error = Catalog::new("de", &BTreeMap::new()).expect_err("unknown locale");
        assert_eq!(
            error,
            CatalogError::UnknownLocale {
                locale: "de".into(),
                supported: "en".into(),
            }
        );
        assert!(Catalog::validate_locale("en").is_ok());
    }

    #[test]
    fn discord_limits_apply_to_overrides() {
        let long = "x".repeat(101);
        let error = Catalog::new("en", &overrides(&[("command.status.description", &long)]))
            .expect_err("too long");
        assert_eq!(
            error,
            CatalogError::Length {
                id: "command.status.description".into(),
                length: 101,
                max: 100,
            }
        );
        assert!(
            Catalog::new("en", &overrides(&[("command.status.description", "")])).is_err(),
            "Discord rejects an empty description"
        );
        assert!(
            Catalog::new(
                "en",
                &overrides(&[("approval.reject.modal.title", &"y".repeat(46))])
            )
            .is_err()
        );
        assert!(
            Catalog::new(
                "en",
                &overrides(&[("approval.button.approve", &"z".repeat(80))])
            )
            .is_ok()
        );
    }

    #[test]
    fn error_text_matches_the_error_display() {
        let catalog = Catalog::english();
        let errors = [
            GatewayError::Unauthorized("scope".into()),
            GatewayError::Invalid("workflow x not found".into()),
            GatewayError::ConfirmationExpired,
            GatewayError::Duplicate,
            GatewayError::Upstream("db".into()),
            GatewayError::Delivery("500".into()),
            GatewayError::RateLimited {
                retry_after: std::time::Duration::from_millis(1250),
            },
            GatewayError::Rejected {
                status: 403,
                detail: "missing access".into(),
            },
        ];
        for error in errors {
            assert_eq!(catalog.error_text(&error), error.to_string());
        }
    }

    /// The configuration guide lists every id. Regenerate the block with
    /// `id_table_markdown()` (the failure message prints it).
    #[test]
    fn docs_list_matches_the_catalog() {
        const START: &str = "<!-- gateway-message-ids:start -->\n";
        const END: &str = "<!-- gateway-message-ids:end -->";
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/guides/configuration.md"
        );
        let guide = std::fs::read_to_string(path).expect("configuration guide");
        let expected = id_table_markdown();
        let listed = guide
            .split_once(START)
            .and_then(|(_, rest)| rest.split_once(END))
            .map(|(block, _)| block);
        assert_eq!(
            listed,
            Some(expected.as_str()),
            "docs/guides/configuration.md message id list is out of date; replace the block between the markers with:\n{expected}"
        );
    }
}
