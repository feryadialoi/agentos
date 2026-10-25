//! Structured inter-agent communication (§3C).
//!
//! Mailbox transport (`agentos-multi`) carries bounded free-text frames;
//! this module defines the typed envelope those frames carry, with
//! correlation identifiers, sender, recipient, task context, and
//! timestamps, persisted through the workflow store for recovery and
//! audit. The engineering-message taxonomy maps 1:1 onto kinds below:
//! task assignment, progress updates, questions/clarifications, artifact
//! handoff, review feedback, completion/failure reports, escalation.

use serde::{Deserialize, Serialize};

/// Message taxonomy (constructor misuse impossible — see [`MessageKind`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    /// Supervisor → agent: explicit task assignment.
    TaskAssignment,
    /// Agent → supervisor: periodic progress.
    ProgressUpdate,
    /// Agent → supervisor: blocking question / clarification request.
    Question,
    /// Supervisor/agent → agent: clarification answer.
    Answer,
    /// Agent → integrator: artifact ready for controlled integration.
    ArtifactHandoff,
    /// Reviewer → supervisor: review verdict + findings.
    ReviewFeedback,
    /// Agent → supervisor: task completed (with artifacts).
    CompletionReport,
    /// Agent → supervisor: task failed (with reason).
    FailureReport,
    /// Agent → supervisor → human: escalation request.
    Escalation,
}

impl MessageKind {
    /// Directory-ish label for text rendering.
    pub fn label(self) -> &'static str {
        match self {
            MessageKind::TaskAssignment => "task-assignment",
            MessageKind::ProgressUpdate => "progress",
            MessageKind::Question => "question",
            MessageKind::Answer => "answer",
            MessageKind::ArtifactHandoff => "artifact-handoff",
            MessageKind::ReviewFeedback => "review-feedback",
            MessageKind::CompletionReport => "completion-report",
            MessageKind::FailureReport => "failure-report",
            MessageKind::Escalation => "escalation",
        }
    }
}

/// Review polarity for structured reviewer feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    /// Gate PASS: proceed.
    Pass,
    /// Gate FAIL: findings drive bounded rework.
    Fail,
}

/// Typed payloads. Envelopes avoid free-form-only coordination; plain
/// text remains valid for progress notes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessagePayload {
    /// Unstructured-but-scoped text.
    Text { text: String },
    /// Controlled artifact handoff: what was produced and where.
    Artifact {
        /// Commit SHA on the task branch (worktree-isolated tasks).
        commit: Option<String>,
        /// Task branch name on the parent repo.
        branch: Option<String>,
        /// Worktree path (informational; removed at cleanup).
        worktree: Option<String>,
        /// Files the agent claims to have touched.
        files_touched: Vec<String>,
        /// Summary for the integrator/reviewer.
        summary: String,
    },
    /// Structured review result.
    Review {
        verdict: ReviewVerdict,
        findings: Vec<String>,
    },
    /// Question needing an answer to proceed.
    Question { question: String },
    /// Escalation description (why the agent cannot proceed).
    Escalation { reason: String },
}

impl MessagePayload {
    /// Compact text rendering for prompts/transport frames.
    pub fn render(&self) -> String {
        match self {
            MessagePayload::Text { text } => text.clone(),
            MessagePayload::Artifact {
                commit,
                branch,
                files_touched,
                summary,
                ..
            } => format!(
                "artifact: commit={commit:?} branch={branch:?} files={}; summary: {summary}",
                files_touched.join(", ")
            ),
            MessagePayload::Review { verdict, findings } => format!(
                "review: {verdict:?}; findings: {}",
                if findings.is_empty() {
                    "none".into()
                } else {
                    findings.join("; ")
                }
            ),
            MessagePayload::Question { question } => format!("question: {question}"),
            MessagePayload::Escalation { reason } => format!("escalation: {reason}"),
        }
    }
}

/// The typed, durable communication envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMessage {
    /// Unique id (uuid v7; time-ordered).
    pub id: String,
    /// Owning workflow.
    pub workflow_id: crate::WorkflowId,
    /// Message type.
    pub kind: MessageKind,
    /// Sender identity: an agent name or `"supervisor"`.
    pub from: String,
    /// Recipient identity: agent name, `"supervisor"`, or `"integrator"`.
    pub to: String,
    /// Task context the message belongs to (when scoped).
    pub task_id: Option<String>,
    /// Correlation id tying request/response histories together
    /// (`<workflow>/<task>/<round>` by engine convention).
    pub correlation_id: String,
    /// Unix epoch milliseconds.
    pub created_at_ms: u64,
    /// Typed payload.
    pub payload: MessagePayload,
}

impl AgentMessage {
    /// Builds a fresh envelope with a new id and current timestamp.
    pub fn new(
        workflow_id: crate::WorkflowId,
        kind: MessageKind,
        from: impl Into<String>,
        to: impl Into<String>,
        task_id: Option<String>,
        correlation_id: impl Into<String>,
        payload: MessagePayload,
    ) -> Self {
        Self {
            id: uuid::Uuid::now_v7().simple().to_string(),
            workflow_id,
            kind,
            from: from.into(),
            to: to.into(),
            task_id,
            correlation_id: correlation_id.into(),
            created_at_ms: crate::now_ms(),
            payload,
        }
    }

    /// Correlation convention: `<workflow>/<task>/r<round>`.
    pub fn correlation(workflow: &crate::WorkflowId, task: &str, round: u32) -> String {
        format!("{workflow}/{task}/r{round}")
    }

    /// The mailbox frame carrying this envelope (bounded transport).
    pub fn to_mailbox_frame(&self) -> agentos_multi::mailbox::Message {
        agentos_multi::mailbox::Message {
            from: self.from.clone(),
            body: serde_json::to_string(self).unwrap_or_else(|_| self.payload.render()),
        }
    }

    /// Parses an envelope back out of a mailbox frame if it is one.
    pub fn from_mailbox_frame(frame: &agentos_multi::mailbox::Message) -> Option<Self> {
        serde_json::from_str(&frame.body).ok()
    }

    /// Brief one-line rendering for events/prompts.
    pub fn headline(&self) -> String {
        format!(
            "{} {}
→ {}: {}",
            self.kind.label(),
            self.correlation_id,
            self.to,
            self.payload.render()
        )
    }
}

/// Rendering used inside agent prompts (read_inbox dumps).
pub fn render_envelope(m: &AgentMessage) -> String {
    format!("[{}] {}: {}", m.kind.label(), m.from, m.payload.render())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> AgentMessage {
        AgentMessage::new(
            crate::WorkflowId("wf-x".into()),
            MessageKind::ArtifactHandoff,
            "dev-a",
            "integrator",
            Some("t2".into()),
            "wf-x/t2/r1",
            MessagePayload::Artifact {
                commit: Some("abc123".into()),
                branch: Some("agentos/task-t2".into()),
                worktree: Some("/tmp/wt".into()),
                files_touched: vec!["src/lib.rs".into()],
                summary: "feature added".into(),
            },
        )
    }

    #[test]
    fn roundtrips_through_mailbox_frame() {
        let m = sample();
        let frame = m.to_mailbox_frame();
        assert_eq!(frame.from, "dev-a");
        let parsed = AgentMessage::from_mailbox_frame(&frame).expect("envelope parses");
        assert_eq!(parsed, m);
        assert_eq!(parsed.correlation_id, "wf-x/t2/r1");
        assert_eq!(parsed.kind, MessageKind::ArtifactHandoff);
    }

    #[test]
    fn non_envelope_frames_do_not_parse() {
        let frame = agentos_multi::mailbox::Message::new("supervisor", "handwritten note");
        assert!(AgentMessage::from_mailbox_frame(&frame).is_none());
    }

    #[test]
    fn payload_renders() {
        let m = sample();
        let rendered = m.payload.render();
        assert!(rendered.contains("abc123"));
        assert!(rendered.contains("src/lib.rs"));
        assert!(rendered.contains("feature added"));
        let headline = m.headline();
        assert!(headline.contains("artifact-handoff"));
        assert!(headline.contains("integrator"));
    }

    #[test]
    fn serializes_kind_snake_case() {
        let m = sample();
        let json = serde_json::to_value(&m).expect("json");
        assert_eq!(json["kind"], "artifact_handoff");
        assert_eq!(json["payload"]["type"], "artifact");
        assert_eq!(json["correlationId"], "wf-x/t2/r1");
    }
}
