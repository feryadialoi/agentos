//! Channel-agnostic rendering: view models + the active identity
//! snapshot become [`OutboundMessage`]s.
//!
//! Personality may set preamble, colors, and order; identifiers, error
//! text, counts, and commands are transcribed exactly (nothing here
//! rewrites AgentOS strings). Gateway copy comes from the message
//! [`Catalog`] (ADR 0039).

use crate::actions::{
    ApprovalSummary, ProviderReadiness, StatusReport, WorkflowDetail, WorkflowSummary,
};
use crate::domain::{ConversationAddress, MessageKind, OutboundMessage, Severity};
use crate::i18n::Catalog;
use crate::identity::IdentitySnapshot;

fn base(
    catalog: &Catalog,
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
        title: Some(catalog.render(
            "card.title",
            &[
                ("identity", &persona.display_name),
                ("title", &title.into()),
            ],
        )),
        body: String::new(),
        fields: Vec::new(),
        actions: Vec::new(),
        link: None,
        replaces: None,
        reply_to: None,
    }
}

fn degraded_note(catalog: &Catalog, persona: &IdentitySnapshot) -> Option<String> {
    persona.degraded.then(|| catalog.text("identity.degraded"))
}

fn provider_line(
    catalog: &Catalog,
    providers: Option<&[ProviderReadiness]>,
) -> Option<crate::domain::MessageField> {
    providers.map(|providers| {
        let ready = providers.iter().filter(|provider| provider.ready).count();
        crate::domain::MessageField {
            label: catalog.text("status.field.providers"),
            value: catalog.render(
                "status.providers",
                &[("ready", &ready), ("total", &providers.len())],
            ),
        }
    })
}

/// One-line form of an MCP server summary for list output: name,
/// transport, status, then the disabled flag and tool count when known.
fn mcp_line(catalog: &Catalog, summary: &crate::actions::McpServerSummary) -> String {
    let mut parts = vec![
        summary.name.clone(),
        summary.transport.clone(),
        summary.status.clone(),
    ];
    if !summary.enabled {
        parts.push(catalog.text("mcp.state.disabled"));
    }
    if let Some(count) = summary.tool_count {
        parts.push(catalog.render("mcp.tool_count", &[("count", &count)]));
    }
    parts.join(" · ")
}

/// `/status`.
pub fn render_status(
    catalog: &Catalog,
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    report: &StatusReport,
    degraded_upstream: bool,
) -> OutboundMessage {
    let mut message = base(
        catalog,
        conversation,
        persona,
        catalog.text("status.title"),
        MessageKind::Status,
        if report.failed_count > 0 || degraded_upstream {
            Severity::Attention
        } else {
            Severity::Information
        },
    );
    message.fields.push(crate::domain::MessageField {
        label: catalog.text("status.field.workflows"),
        value: catalog.render(
            "status.workflows",
            &[
                ("total", &report.workflows_total),
                ("active", &report.active_count),
                ("failed", &report.failed_count),
                ("blocked", &report.blocked_count),
            ],
        ),
    });
    message.fields.push(crate::domain::MessageField {
        label: catalog.text("status.field.pending_approvals"),
        value: report.pending_approvals.to_string(),
    });
    if let Some(provider_line) = provider_line(catalog, report.providers.as_deref()) {
        message.fields.push(provider_line);
    }
    if let Some((used, limit)) = report.tokens_today {
        message.fields.push(crate::domain::MessageField {
            label: catalog.text("status.field.tokens"),
            value: match limit {
                Some(limit) => catalog.render(
                    "status.tokens.limited",
                    &[("used", &used), ("limit", &limit)],
                ),
                None => catalog.render("status.tokens", &[("used", &used)]),
            },
        });
    }
    if degraded_upstream {
        message.fields.push(crate::domain::MessageField {
            label: catalog.text("status.field.diagnostics"),
            value: catalog.text("status.diagnostics.degraded"),
        });
    }
    if let Some(note) = degraded_note(catalog, persona) {
        message.fields.push(crate::domain::MessageField {
            label: catalog.text("status.field.identity"),
            value: note,
        });
    }
    message
}

/// `/workflows`.
pub fn render_workflows(
    catalog: &Catalog,
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    workflows: &[WorkflowSummary],
) -> OutboundMessage {
    let failed = workflows.iter().any(|workflow| workflow.tasks_failed > 0);
    let blocked = workflows
        .iter()
        .any(|workflow| workflow.blocked_reason.is_some());
    let mut message = base(
        catalog,
        conversation,
        persona,
        catalog.text("workflows.title"),
        MessageKind::WorkflowSummary,
        if failed || blocked {
            Severity::Attention
        } else {
            Severity::Information
        },
    );
    if workflows.is_empty() {
        message.body = catalog.text("workflows.empty");
        return message;
    }
    message.fields = workflows
        .iter()
        .map(|workflow| crate::domain::MessageField {
            label: workflow.id.clone(),
            value: {
                let goal = truncate(&workflow.goal, 48);
                let args: [crate::i18n::Arg<'_>; 5] = [
                    ("goal", &goal),
                    ("completed", &workflow.tasks_completed),
                    ("total", &workflow.tasks_total),
                    ("failed", &workflow.tasks_failed),
                    ("phase", &workflow.phase),
                ];
                if workflow.tasks_failed > 0 {
                    catalog.render("workflows.row.with_failed", &args)
                } else {
                    catalog.render("workflows.row", &args)
                }
            },
        })
        .collect();
    message
}

/// `/workflow <id>`.
pub fn render_workflow(
    catalog: &Catalog,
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
        catalog,
        conversation,
        persona,
        catalog.render("workflow.title", &[("workflow", &summary.id)]),
        MessageKind::WorkflowDetail,
        severity,
    );
    message.body = summary.goal.clone();
    let progress: [crate::i18n::Arg<'_>; 3] = [
        ("completed", &summary.tasks_completed),
        ("total", &summary.tasks_total),
        ("failed", &summary.tasks_failed),
    ];
    message.fields.push(crate::domain::MessageField {
        label: catalog.text("workflow.field.progress"),
        value: if summary.tasks_failed > 0 {
            catalog.render("workflow.progress.with_failed", &progress)
        } else {
            catalog.render("workflow.progress", &progress)
        },
    });
    message.fields.push(crate::domain::MessageField {
        label: catalog.text("workflow.field.phase"),
        value: summary.phase.clone(),
    });
    if let Some(reason) = &summary.blocked_reason {
        message.fields.push(crate::domain::MessageField {
            label: catalog.text("workflow.field.blocked"),
            value: reason.clone(),
        });
    }
    message.fields = detail
        .tasks
        .iter()
        .take(25)
        .map(|task| crate::domain::MessageField {
            label: task.id.clone(),
            value: match &task.detail {
                Some(detail) => catalog.render(
                    "workflow.task.with_detail",
                    &[
                        ("title", &task.title),
                        ("state", &task.state),
                        ("attempts", &task.attempts),
                        ("detail", detail),
                    ],
                ),
                None => catalog.render(
                    "workflow.task",
                    &[
                        ("title", &task.title),
                        ("state", &task.state),
                        ("attempts", &task.attempts),
                    ],
                ),
            },
        })
        .chain(message.fields)
        .collect();
    message
}

/// `/approvals`.
pub fn render_approvals(
    catalog: &Catalog,
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    approvals: &[ApprovalSummary],
) -> OutboundMessage {
    let mut message = base(
        catalog,
        conversation,
        persona,
        catalog.text("approvals.title"),
        MessageKind::ApprovalNotice,
        if approvals.is_empty() {
            Severity::Information
        } else {
            Severity::Attention
        },
    );
    if approvals.is_empty() {
        message.body = catalog.text("approvals.empty");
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
    catalog: &Catalog,
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    servers: &[crate::actions::McpServerSummary],
) -> OutboundMessage {
    let mut message = base(
        catalog,
        conversation,
        persona,
        catalog.text("mcp.list.title"),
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
        message.body = catalog.text("mcp.list.empty");
        return message;
    }
    for summary in servers.iter().take(10) {
        // A failing detail rides onto its line, truncated, so the
        // operator sees the reason without a second command.
        let mut line = mcp_line(catalog, summary);
        if let Some(detail) = &summary.detail {
            line = catalog.render(
                "mcp.list.line.with_detail",
                &[("line", &line), ("detail", &truncate(detail, 80))],
            );
        }
        message.fields.push(crate::domain::MessageField {
            label: catalog.text("mcp.list.field.server"),
            value: truncate(&line, 200),
        });
    }
    if servers.len() > 10 {
        message.body = catalog.render("mcp.list.more", &[("count", &(servers.len() - 10))]);
    }
    message
}

/// `/mcp show <name>` and `/mcp reconnect <name>`: one server's view.
pub fn render_mcp_server(
    catalog: &Catalog,
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    summary: &crate::actions::McpServerSummary,
) -> OutboundMessage {
    let mut message = base(
        catalog,
        conversation,
        persona,
        catalog.render(
            "mcp.server.title",
            &[("server", &truncate(&summary.name, 60))],
        ),
        MessageKind::Status,
        if summary.status == "failed" || summary.status == "needs-auth" {
            Severity::Attention
        } else {
            Severity::Information
        },
    );
    message.fields.push(crate::domain::MessageField {
        label: catalog.text("mcp.server.field.status"),
        value: if summary.enabled {
            summary.status.clone()
        } else {
            [summary.status.clone(), catalog.text("mcp.state.disabled")].join(" · ")
        },
    });
    message.fields.push(crate::domain::MessageField {
        label: catalog.text("mcp.server.field.transport"),
        value: summary.transport.clone(),
    });
    if let Some(count) = summary.tool_count {
        message.fields.push(crate::domain::MessageField {
            label: catalog.text("mcp.server.field.tools"),
            value: count.to_string(),
        });
    }
    if let Some(detail) = &summary.detail {
        message.fields.push(crate::domain::MessageField {
            label: catalog.text("mcp.server.field.detail"),
            value: truncate(detail, 300),
        });
    }
    message
}

/// `/mcp tools <name>`: the discovered tool catalog (capped).
pub fn render_mcp_tools(
    catalog: &Catalog,
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    server: &str,
    tools: &[crate::actions::McpToolSummary],
) -> OutboundMessage {
    let mut message = base(
        catalog,
        conversation,
        persona,
        catalog.render("mcp.tools.title", &[("server", &truncate(server, 60))]),
        MessageKind::Status,
        Severity::Information,
    );
    if tools.is_empty() {
        message.body = catalog.text("mcp.tools.empty");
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
        message.body = catalog.render("mcp.tools.more", &[("count", &(tools.len() - shown))]);
    }
    message
}

/// Skills on one `/skills` page. Each field stays short, so a page fits a
/// single Discord embed.
const SKILLS_PER_PAGE: usize = 10;

/// `/skills [name] [page]`: one bounded page of the active catalog, with the
/// way to reach the next page stated.
pub fn render_skills(
    messages: &Catalog,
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
        messages,
        conversation,
        persona,
        messages.render("skills.title", &[("count", &matching.len())]),
        MessageKind::Status,
        Severity::Information,
    );
    for skill in matching
        .iter()
        .skip((page - 1) * SKILLS_PER_PAGE)
        .take(SKILLS_PER_PAGE)
    {
        message.fields.push(crate::domain::MessageField {
            label: messages.render(
                "skills.item",
                &[("name", &skill.name), ("source", &skill.source)],
            ),
            value: truncate(&skill.description, 150),
        });
    }
    let mut notes = Vec::new();
    if matching.is_empty() {
        notes.push(match filter {
            Some(filter) => {
                messages.render("skills.no_match", &[("filter", &truncate(filter, 60))])
            }
            None => messages.text("skills.none"),
        });
    } else {
        notes.push(messages.text("skills.hint"));
    }
    if pages > 1 {
        notes.push(messages.render("skills.page", &[("page", &page), ("pages", &pages)]));
    }
    if catalog.invalid > 0 {
        notes.push(messages.render("skills.invalid", &[("count", &catalog.invalid)]));
    }
    message.body = notes.join(" ");
    message
}

/// `/mcp toggle <name>`: the confirm prompt. The flip itself happens
/// only through the single-use confirmation button.
pub fn render_mcp_toggle_confirm(
    catalog: &Catalog,
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    summary: &crate::actions::McpServerSummary,
    actions: Vec<crate::domain::MessageAction>,
) -> OutboundMessage {
    let mut message = base(
        catalog,
        conversation,
        persona,
        catalog.render(
            "mcp.toggle.title",
            &[("server", &truncate(&summary.name, 60))],
        ),
        MessageKind::ConfirmationPrompt,
        Severity::Attention,
    );
    message.body = if summary.enabled {
        catalog.text("mcp.toggle.confirm.disable")
    } else {
        catalog.text("mcp.toggle.confirm.enable")
    };
    message.fields.push(crate::domain::MessageField {
        label: catalog.text("mcp.toggle.field.current"),
        value: if summary.enabled {
            catalog.text("mcp.state.enabled")
        } else {
            catalog.text("mcp.state.disabled")
        },
    });
    message.actions = actions;
    message
}

/// `/mcp login <name>`: the authorize URL as a tappable link.
pub fn render_mcp_login(
    catalog: &Catalog,
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    server: &str,
    url: &str,
) -> OutboundMessage {
    let mut message = base(
        catalog,
        conversation,
        persona,
        catalog.render("mcp.login.title", &[("server", &truncate(server, 60))]),
        MessageKind::ConfirmationPrompt,
        Severity::Attention,
    );
    message.body = catalog.text("mcp.login.body");
    message.link = Some(crate::domain::MessageLink {
        label: catalog.text("mcp.login.link"),
        url: url.to_owned(),
    });
    message
}

/// `/workflow-cancel <id>`: what cancelling stops, with confirm/keep
/// actions; a finished workflow answers without actions.
pub fn render_cancel_preview(
    catalog: &Catalog,
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    preview: &crate::actions::CancelPreview,
) -> OutboundMessage {
    let mut message = base(
        catalog,
        conversation,
        persona,
        catalog.render("cancel.title", &[("workflow", &preview.workflow_id)]),
        MessageKind::ConfirmationPrompt,
        if preview.finished {
            Severity::Information
        } else {
            Severity::Attention
        },
    );
    message.fields.push(crate::domain::MessageField {
        label: catalog.text("cancel.field.phase"),
        value: preview.phase.clone(),
    });
    let goal = truncate(&preview.goal, 300);
    if preview.finished {
        message.body = catalog.render("cancel.finished", &[("goal", &goal)]);
        return message;
    }
    message.body = catalog.render("cancel.confirm", &[("goal", &goal)]);
    message.fields.push(crate::domain::MessageField {
        label: catalog.text("cancel.field.tasks"),
        value: catalog.render(
            "cancel.tasks",
            &[
                ("running", &preview.running),
                ("queued", &preview.queued),
                ("blocked", &preview.blocked),
            ],
        ),
    });
    message.fields.push(crate::domain::MessageField {
        label: catalog.text("cancel.field.approvals_dropped"),
        value: preview.pending_approvals.to_string(),
    });
    message.actions = preview.actions.clone();
    message
}

/// Errors surface exact, safe gateway/AgentOS messages.
pub fn render_error(
    catalog: &Catalog,
    conversation: &ConversationAddress,
    persona: &IdentitySnapshot,
    context: &str,
    error: &str,
) -> OutboundMessage {
    let mut message = base(
        catalog,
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

    fn en() -> Catalog {
        Catalog::english()
    }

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
        let first = render_skills(&en(), &conversation(), &persona, &catalog, None, 1);
        assert_eq!(first.fields.len(), 10);
        assert_eq!(first.fields[0].label, "skill-00 (global)");
        assert!(first.fields[0].value.chars().count() <= 151);
        assert!(first.body.contains("Page 1 of 3"));
        assert!(first.body.contains("2 invalid skill packages"));

        let last = render_skills(&en(), &conversation(), &persona, &catalog, None, 99);
        assert_eq!(last.fields.len(), 3, "an overlarge page clamps to the last");
        let filtered = render_skills(
            &en(),
            &conversation(),
            &persona,
            &catalog,
            Some("SKILL-07"),
            1,
        );
        assert_eq!(filtered.fields.len(), 1);
        assert!(!filtered.body.contains("Page"));
        let none = render_skills(&en(), &conversation(), &persona, &catalog, Some("nope"), 1);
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
        let message = render_workflow(&en(), &conversation(), &neutral_snapshot(), &detail);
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
            tokens_today: None,
        };
        let message = render_status(&en(), &conversation(), &neutral_snapshot(), &report, false);
        let values: Vec<String> = message
            .fields
            .iter()
            .map(|field| field.value.clone())
            .collect();
        assert!(
            !values.iter().any(|value| value.contains("used")),
            "no token line without budgets"
        );
        for (tokens, line) in [
            ((1200, Some(5000)), "1200 of 5000 used"),
            ((1200, None), "1200 used"),
        ] {
            let report = StatusReport {
                tokens_today: Some(tokens),
                ..report.clone()
            };
            let message =
                render_status(&en(), &conversation(), &neutral_snapshot(), &report, false);
            assert!(message.fields.iter().any(|field| field.value == line));
        }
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
            &en(),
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
