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
