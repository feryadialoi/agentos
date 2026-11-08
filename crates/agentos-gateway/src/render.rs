//! Channel-agnostic rendering: view models + the active identity
//! snapshot become [`OutboundMessage`]s.
//!
//! Personality may set preamble, colors, and order; identifiers, error
//! text, counts, and commands are transcribed exactly (nothing here
//! rewrites AgentOS strings).

use crate::actions::{
    ApprovalSummary, ProviderReadiness, StatusReport, WorkflowDetail, WorkflowSummary,
};
use crate::domain::{ConversationAddress, MessageKind, OutboundMessage, Severity};
use crate::identity::IdentitySnapshot;

fn base(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    title: impl Into<String>,
    kind: MessageKind,
    severity: Severity,
) -> OutboundMessage {
    OutboundMessage {
        conversation: conversation.clone(),
        kind,
        severity,
        // A preamble identifying the active identity; the neutral
        // snapshot says so honestly instead of pretending otherwise.
        title: Some(format!("{} — {}", persona.display_name, title.into())),
        body: String::new(),
        fields: Vec::new(),
        actions: Vec::new(),
        link: None,
        replaces: None,
        reply_to: None,
    }
}

fn degraded_note(persona: &IdentitySnapshot) -> Option<&'static str> {
    persona
        .degraded
        .then_some("identity is degraded; using neutral presentation")
}

fn provider_line(providers: Option<&[ProviderReadiness]>) -> Option<crate::domain::MessageField> {
    providers.map(|providers| {
        let ready = providers.iter().filter(|provider| provider.ready).count();
        crate::domain::MessageField {
            label: "Providers".into(),
            value: format!("{ready} of {} ready", providers.len()),
        }
    })
}

/// One-line form of an MCP server summary for list output.
fn mcp_line(summary: &crate::actions::McpServerSummary) -> String {
    let mut line = format!(
        "{} · {} · {}",
        summary.name, summary.transport, summary.status
    );
    if !summary.enabled {
        line.push_str(" · disabled");
    }
    if let Some(count) = summary.tool_count {
        line.push_str(&format!(" · {count} tools"));
    }
    line
}

/// `/status`.
pub fn render_status(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    report: &StatusReport,
    degraded_upstream: bool,
) -> OutboundMessage {
    let mut message = base(
        conversation,
        persona,
        "AgentOS status",
        MessageKind::Status,
        if report.failed_count > 0 || degraded_upstream {
            Severity::Attention
        } else {
            Severity::Information
        },
    );
    message.fields.push(crate::domain::MessageField {
        label: "Workflows".into(),
        value: format!(
            "{} total, {} active, {} failed, {} blocked",
            report.workflows_total, report.active_count, report.failed_count, report.blocked_count
        ),
    });
    message.fields.push(crate::domain::MessageField {
        label: "Pending approvals".into(),
        value: report.pending_approvals.to_string(),
    });
    if let Some(provider_line) = provider_line(report.providers.as_deref()) {
        message.fields.push(provider_line);
    }
    if degraded_upstream {
        message.fields.push(crate::domain::MessageField {
            label: "Diagnostics".into(),
            value: "AgentOS degraded responses served".into(),
        });
    }
    if let Some(note) = degraded_note(persona) {
        message.fields.push(crate::domain::MessageField {
            label: "Identity".into(),
            value: note.into(),
        });
    }
    message
}

/// `/workflows`.
pub fn render_workflows(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    workflows: &[WorkflowSummary],
) -> OutboundMessage {
    let failed = workflows.iter().any(|workflow| workflow.tasks_failed > 0);
    let blocked = workflows
        .iter()
        .any(|workflow| workflow.blocked_reason.is_some());
    let mut message = base(
        conversation,
        persona,
        "Workflows",
        MessageKind::WorkflowSummary,
        if failed || blocked {
            Severity::Attention
        } else {
            Severity::Information
        },
    );
    if workflows.is_empty() {
        message.body = "No workflows on record.".into();
        return message;
    }
    message.fields = workflows
        .iter()
        .map(|workflow| crate::domain::MessageField {
            label: workflow.id.clone(),
            value: {
                let failed_note = if workflow.tasks_failed > 0 {
                    format!(", {} failed", workflow.tasks_failed)
                } else {
                    Default::default()
                };
                format!(
                    "{} · {}/{} tasks{failed_note} · {}",
                    truncate(&workflow.goal, 48),
                    workflow.tasks_completed,
                    workflow.tasks_total,
                    workflow.phase,
                )
            },
        })
        .collect();
    message
}

/// `/workflow <id>`.
pub fn render_workflow(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    detail: &WorkflowDetail,
) -> OutboundMessage {
    let summary = &detail.summary;
    let severity = if summary.tasks_failed > 0 || summary.blocked_reason.is_some() {
        Severity::Attention
    } else {
        Severity::Information
    };
    let mut message = base(
        conversation,
        persona,
        format!("Workflow {}", summary.id),
        MessageKind::WorkflowDetail,
        severity,
    );
    message.body = summary.goal.clone();
    message.fields.push(crate::domain::MessageField {
        label: "Progress".into(),
        value: format!(
            "{} of {} tasks{}",
            summary.tasks_completed,
            summary.tasks_total,
            if summary.tasks_failed > 0 {
                format!(", {} failed", summary.tasks_failed)
            } else {
                String::new()
            },
        ),
    });
    message.fields.push(crate::domain::MessageField {
        label: "Phase".into(),
        value: summary.phase.clone(),
    });
    if let Some(reason) = &summary.blocked_reason {
        message.fields.push(crate::domain::MessageField {
            label: "Blocked".into(),
            value: reason.clone(),
        });
    }
    message.fields = detail
        .tasks
        .iter()
        .take(25)
        .map(|task| crate::domain::MessageField {
            label: task.id.clone(),
            value: format!(
                "{} · {} ({}){}",
                task.title,
                task.state,
                task.attempts,
                task.detail
                    .as_ref()
                    .map(|detail| format!(" — {detail}"))
                    .unwrap_or_default(),
            ),
        })
        .chain(message.fields)
        .collect();
    message
}

/// `/approvals`.
pub fn render_approvals(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    approvals: &[ApprovalSummary],
) -> OutboundMessage {
    let mut message = base(
        conversation,
        persona,
        "Pending approvals",
        MessageKind::ApprovalNotice,
        if approvals.is_empty() {
            Severity::Information
        } else {
            Severity::Attention
        },
    );
    if approvals.is_empty() {
        message.body = "No pending approvals.".into();
        return message;
    }
    message.fields = approvals
        .iter()
        .map(|approval| crate::domain::MessageField {
            label: format!("{} · {}", approval.workflow_id, approval.action_kind),
            value: truncate(&approval.action_display, 120),
        })
        .collect();
    message
}

/// `/mcp`: every configured server, one line each (cap per embed).
pub fn render_mcp_list(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    servers: &[crate::actions::McpServerSummary],
) -> OutboundMessage {
    let mut message = base(
        conversation,
        persona,
        "MCP servers",
        MessageKind::Status,
        if servers.iter().any(|s| {
            let degraded = s.status == "failed" || s.status == "needs-auth";
            degraded || !s.enabled
        }) {
            Severity::Attention
        } else {
            Severity::Information
        },
    );
    if servers.is_empty() {
        message.body = "No MCP servers are configured in agentos.jsonc.".into();
        return message;
    }
    for summary in servers.iter().take(10) {
        // A failing detail rides onto its line, truncated, so the
        // operator sees the reason without a second command.
        let mut line = mcp_line(summary);
        if let Some(detail) = &summary.detail {
            line.push_str(&format!(" — {}", truncate(detail, 80)));
        }
        message.fields.push(crate::domain::MessageField {
            label: "Server".into(),
            value: truncate(&line, 200),
        });
    }
    if servers.len() > 10 {
        message.body = format!("and {} more configured", servers.len() - 10);
    }
    message
}

/// `/mcp show <name>` and `/mcp reconnect <name>`: one server's view.
pub fn render_mcp_server(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    summary: &crate::actions::McpServerSummary,
) -> OutboundMessage {
    let mut message = base(
        conversation,
        persona,
        format!("MCP server {}", truncate(&summary.name, 60)),
        MessageKind::Status,
        if summary.status == "failed" || summary.status == "needs-auth" {
            Severity::Attention
        } else {
            Severity::Information
        },
    );
    message.fields.push(crate::domain::MessageField {
        label: "Status".into(),
        value: if summary.enabled {
            summary.status.clone()
        } else {
            format!("{} · disabled", summary.status)
        },
    });
    message.fields.push(crate::domain::MessageField {
        label: "Transport".into(),
        value: summary.transport.clone(),
    });
    if let Some(count) = summary.tool_count {
        message.fields.push(crate::domain::MessageField {
            label: "Tools".into(),
            value: count.to_string(),
        });
    }
    if let Some(detail) = &summary.detail {
        message.fields.push(crate::domain::MessageField {
            label: "Detail".into(),
            value: truncate(detail, 300),
        });
    }
    message
}

/// `/mcp tools <name>`: the discovered tool catalog (capped).
pub fn render_mcp_tools(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    server: &str,
    tools: &[crate::actions::McpToolSummary],
) -> OutboundMessage {
    let mut message = base(
        conversation,
        persona,
        format!("MCP tools: {}", truncate(server, 60)),
        MessageKind::Status,
        Severity::Information,
    );
    if tools.is_empty() {
        message.body =
            "No tools discovered. Run /mcp reconnect gateos-style when the server is connected."
                .into();
        return message;
    }
    for tool in tools.iter().take(10) {
        message.fields.push(crate::domain::MessageField {
            label: tool.name.clone(),
            value: truncate(&tool.description, 150),
        });
    }
    let shown = tools.len().min(10);
    if tools.len() > shown {
        message.body = format!("and {} more", tools.len() - shown);
    }
    message
}

/// Skills on one `/skills` page. Each field stays short, so a page fits a
/// single Discord embed.
const SKILLS_PER_PAGE: usize = 10;

/// `/skills [name] [page]`: one bounded page of the active catalog, with the
/// way to reach the next page stated.
pub fn render_skills(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    catalog: &crate::actions::SkillCatalog,
    filter: Option<&str>,
    page: usize,
) -> OutboundMessage {
    let needle = filter.unwrap_or_default().to_lowercase();
    let matching: Vec<_> = catalog
        .skills
        .iter()
        .filter(|skill| {
            skill.name.to_lowercase().contains(&needle)
                || skill.description.to_lowercase().contains(&needle)
        })
        .collect();
    let pages = matching.len().div_ceil(SKILLS_PER_PAGE).max(1);
    let page = page.clamp(1, pages);
    let mut message = base(
        conversation,
        persona,
        format!("Skills ({})", matching.len()),
        MessageKind::Status,
        Severity::Information,
    );
    for skill in matching
        .iter()
        .skip((page - 1) * SKILLS_PER_PAGE)
        .take(SKILLS_PER_PAGE)
    {
        message.fields.push(crate::domain::MessageField {
            label: format!("{} ({})", skill.name, skill.source),
            value: truncate(&skill.description, 150),
        });
    }
    let mut notes = Vec::new();
    if matching.is_empty() {
        notes.push(match filter {
            Some(filter) => format!("No skill matches `{}`.", truncate(filter, 60)),
            None => "No skills are installed.".to_owned(),
        });
    } else {
        notes.push("Run one with /skill <name> [request].".to_owned());
    }
    if pages > 1 {
        notes.push(format!(
            "Page {page} of {pages}; pass `page` for the others."
        ));
    }
    if catalog.invalid > 0 {
        notes.push(format!(
            "{} invalid skill packages were skipped; see the server log.",
            catalog.invalid
        ));
    }
    message.body = notes.join(" ");
    message
}

/// `/mcp toggle <name>`: the confirm prompt. The flip itself happens
/// only through the single-use confirmation button.
pub fn render_mcp_toggle_confirm(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    summary: &crate::actions::McpServerSummary,
    actions: Vec<crate::domain::MessageAction>,
) -> OutboundMessage {
    let mut message = base(
        conversation,
        persona,
        format!("MCP toggle: {}", truncate(&summary.name, 60)),
        MessageKind::ConfirmationPrompt,
        Severity::Attention,
    );
    message.body = if summary.enabled {
        "Disabling removes this server's tools from future agent runs. Confirm?".into()
    } else {
        "Enabling makes this server available to future agent runs. Confirm?".into()
    };
    message.fields.push(crate::domain::MessageField {
        label: "Current".into(),
        value: if summary.enabled {
            "enabled".into()
        } else {
            "disabled".into()
        },
    });
    message.actions = actions;
    message
}

/// `/mcp login <name>`: the authorize URL as a tappable link.
pub fn render_mcp_login(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    server: &str,
    url: &str,
) -> OutboundMessage {
    let mut message = base(
        conversation,
        persona,
        format!("MCP sign in: {}", truncate(server, 60)),
        MessageKind::ConfirmationPrompt,
        Severity::Attention,
    );
    message.body = "Open the link, approve the server, and the tokens land \
                    here. Follow up with /mcp show <name> for the verdict."
        .into();
    message.link = Some(crate::domain::MessageLink {
        label: "Authorize".into(),
        url: url.to_owned(),
    });
    message
}

/// `/workflow-cancel <id>`: what cancelling stops, with confirm/keep
/// actions; a finished workflow answers without actions.
pub fn render_cancel_preview(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    preview: &crate::actions::CancelPreview,
) -> OutboundMessage {
    let mut message = base(
        conversation,
        persona,
        format!("Cancel workflow {}", preview.workflow_id),
        MessageKind::ConfirmationPrompt,
        if preview.finished {
            Severity::Information
        } else {
            Severity::Attention
        },
    );
    message.fields.push(crate::domain::MessageField {
        label: "Phase".into(),
        value: preview.phase.clone(),
    });
    if preview.finished {
        message.body = format!(
            "{}\n\nThis workflow already finished; there is nothing to cancel.",
            truncate(&preview.goal, 300)
        );
        return message;
    }
    message.body = format!(
        "{}\n\nCancelling stops running tasks and drops pending approvals. Confirm?",
        truncate(&preview.goal, 300)
    );
    message.fields.push(crate::domain::MessageField {
        label: "Tasks".into(),
        value: format!(
            "{} running, {} queued, {} blocked",
            preview.running, preview.queued, preview.blocked
        ),
    });
    message.fields.push(crate::domain::MessageField {
        label: "Pending approvals dropped".into(),
        value: preview.pending_approvals.to_string(),
    });
    message.actions = preview.actions.clone();
    message
}

/// Errors surface exact, safe gateway/AgentOS messages.
pub fn render_error(
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    context: &str,
    error: &str,
) -> OutboundMessage {
    let mut message = base(
        conversation,
        persona,
        context,
        MessageKind::Error,
        Severity::Failure,
    );
    message.body = error.to_string();
    message
}

fn truncate(value: &str, max_chars: usize) -> String {
    let clipped: String = value.chars().take(max_chars).collect();
    if value.chars().count() > max_chars {
        format!("{clipped}…")
    } else {
        clipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::neutral_snapshot;

    fn conversation() -> ConversationAddress {
        ConversationAddress {
            provider: crate::domain::MessageProvider::Discord,
            installation_id: "inst-1".into(),
            scope_id: None,
            channel_id: "chan".into(),
            thread_id: None,
        }
    }

    #[test]
    fn skills_render_as_bounded_pages_with_a_way_forward() {
        let catalog = crate::actions::SkillCatalog {
            skills: (0..23)
                .map(|index| crate::actions::SkillSummary {
                    name: format!("skill-{index:02}"),
                    description: "d".repeat(500),
                    source: "global".into(),
                })
                .collect(),
            invalid: 2,
        };
        let persona = neutral_snapshot();
        let first = render_skills(&conversation(), &persona, &catalog, None, 1);
        assert_eq!(first.fields.len(), 10);
        assert_eq!(first.fields[0].label, "skill-00 (global)");
        assert!(first.fields[0].value.chars().count() <= 151);
        assert!(first.body.contains("Page 1 of 3"));
        assert!(first.body.contains("2 invalid skill packages"));

        let last = render_skills(&conversation(), &persona, &catalog, None, 99);
        assert_eq!(last.fields.len(), 3, "an overlarge page clamps to the last");
        let filtered = render_skills(&conversation(), &persona, &catalog, Some("SKILL-07"), 1);
        assert_eq!(filtered.fields.len(), 1);
        assert!(!filtered.body.contains("Page"));
        let none = render_skills(&conversation(), &persona, &catalog, Some("nope"), 1);
        assert!(none.body.contains("No skill matches `nope`"));
    }

    fn summary() -> WorkflowSummary {
        WorkflowSummary {
            id: "wf-123".into(),
            goal: "passwordless authentication".into(),
            phase: "execution".into(),
            tasks_completed: 4,
            tasks_total: 5,
            tasks_failed: 0,
            blocked_reason: None,
            started_ms: 0,
        }
    }

    #[test]
    fn workflow_ids_are_preserved_exactly() {
        let detail = WorkflowDetail {
            summary: summary(),
            tasks: vec![crate::actions::TaskSummary {
                id: "t5".into(),
                title: "blocked step".into(),
                state: "blocked".into(),
                assigned_to: None,
                attempts: 1,
                detail: Some("rework budget exhausted".into()),
            }],
        };
        let message = render_workflow(&conversation(), &neutral_snapshot(), &detail);
        assert!(
            message.fields.iter().all(|field| {
                field.value.contains("t5")
                    || field.label.contains("wf-123")
                    || !field.label.contains("wf")
            }),
            "task rows transcribed"
        );
        let rendered = format!("{:?}", (message.title, message.fields));
        assert!(rendered.contains("t5"));
        assert!(
            rendered.contains("rework budget exhausted"),
            "exact reason preserved"
        );
    }

    #[test]
    fn status_reports_counts_and_providers() {
        let report = StatusReport {
            workflows_total: 3,
            active_count: 1,
            failed_count: 0,
            blocked_count: 0,
            pending_approvals: 2,
            providers: Some(vec![ProviderReadiness {
                name: "anthropic".into(),
                ready: true,
            }]),
        };
        let message = render_status(&conversation(), &neutral_snapshot(), &report, false);
        let values: Vec<String> = message
            .fields
            .iter()
            .map(|field| field.value.clone())
            .collect();
        assert!(values.iter().any(|value| value.contains("3 total")));
        assert!(
            values
                .iter()
                .any(|value| value.contains("pending") || value == "2")
        );
        assert!(values.iter().any(|value| value.contains("1 of 1 ready")));
    }

    #[test]
    fn neutral_fallback_announces_itself() {
        let message = render_status(
            &conversation(),
            &neutral_snapshot(),
            &Default::default(),
            true,
        );
        let values: Vec<String> = message
            .fields
            .iter()
            .map(|field| field.value.clone())
            .collect();
        assert!(values.iter().any(|value| value.contains("degraded")));
    }
}
