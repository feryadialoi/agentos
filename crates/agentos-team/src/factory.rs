//! Role-agent construction: turns team-config identities into runnable
//! [`agentos::Agent`]s with the comm surfaces wired, keeping resource
//! access (tools, skills, knowledge, MCP) per role under explicit hooks
//! (§3H — reuse, never duplicate, those subsystems).

use std::sync::Arc;

use agentos::Agent;

use crate::WorkflowId;
use crate::comm::AgentMessage;
use crate::error::WorkflowError;
use crate::spec::AgentDef;

/// Extension hook so SDK/server code can decorate role agents with
/// subsystem registrations (skills discovery, knowledge tools per
/// scope, MCP/Code Mode surfaces) without the workflow engine knowing
/// about those subsystems. Implementations must stay per-role: the
/// engine builds every agent through this same path, so access
/// boundaries resolve one way (def → enhancements).
#[async_trait::async_trait]
pub trait RoleAgentEnhancer: Send + Sync {
    async fn enhance(
        &self,
        def: &AgentDef,
        builder: agentos::builder::AgentBuilder,
    ) -> Result<agentos::builder::AgentBuilder, WorkflowError>;
}

/// No-op enhancer (offline mode).
pub struct NoEnhancer;

#[async_trait::async_trait]
impl RoleAgentEnhancer for NoEnhancer {
    async fn enhance(
        &self,
        _def: &AgentDef,
        builder: agentos::builder::AgentBuilder,
    ) -> Result<agentos::builder::AgentBuilder, WorkflowError> {
        Ok(builder)
    }
}

/// Agent identity resolution config snapshot the factory builds from.
#[derive(Clone)]
pub struct FactoryResources {
    /// Team model resolution table (default model + per-agent model).
    pub team: crate::spec::TeamConfig,
    /// Optional session store for child agent conversations (same
    /// semantics as the facade's session persistence).
    pub session_store: Option<Arc<dyn agentos::session::SessionStore>>,
    /// Subsystem enhancer chain applied per role.
    pub enhancer: Arc<dyn RoleAgentEnhancer>,
    /// Offline deterministic model scripts, keyed by agent name: each
    /// entry is a list of round scripts; round N runs entry N-1 (the
    /// last entry clamps). When present, the agent runs against a
    /// scripted mock provider instead of a live model — used by tests,
    /// demos, and replay harnesses. Concurrent tasks targeting the same
    /// agent share one round counter; give such a team at most one
    /// concurrent script-sensitive task per agent (or rely on identical
    /// round scripts).
    pub mock_scripts:
        Option<Arc<std::collections::HashMap<String, Vec<Vec<agentos_provider::MockTurn>>>>>,
    /// Current round registry the engine updates before each spawn.
    pub rounds: Arc<RoundRegistry>,
    /// Operator-registered provider instance (gateway credentials);
    /// model specs route as `<name>/<model>` when present.
    pub named_providers: Vec<(String, Arc<dyn agentos_core::provider::Provider>)>,
    /// Fallback models and chains shared with the operator's own agent.
    /// Not applied to scripted (offline) agents.
    pub model_fallback: agentos::ModelFallback,
}

/// The engine's per-agent round bookkeeping (script selection).
#[derive(Default)]
pub struct RoundRegistry(std::sync::Mutex<std::collections::HashMap<String, u32>>);

impl RoundRegistry {
    pub fn set(&self, agent: &str, round: u32) {
        self.0
            .lock()
            .expect("rounds")
            .insert(agent.to_owned(), round);
    }

    pub fn get(&self, agent: &str) -> u32 {
        self.0
            .lock()
            .expect("rounds")
            .get(agent)
            .copied()
            .unwrap_or(1)
    }
}

impl std::fmt::Debug for FactoryResources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FactoryResources").finish_non_exhaustive()
    }
}

/// The workflow agent factory implementing
/// `agentos_multi::AgentFactory`: one fresh run per SpawnContext; model,
/// system prompt, and turn budget resolve per role from the team
/// config — not from text (prompt injection of capability grants is
/// inert: capabilities are decided by the tool/policy layer).
pub struct WorkflowAgentFactory {
    pub workflow_id: WorkflowId,
    pub resources: FactoryResources,
}

impl WorkflowAgentFactory {
    pub fn new(workflow_id: WorkflowId, resources: FactoryResources) -> Self {
        Self {
            workflow_id,
            resources,
        }
    }

    fn spec_for(&self, name: &str) -> Result<&AgentDef, WorkflowError> {
        self.resources
            .team
            .agent(name)
            .ok_or_else(|| crate::WorkflowError::UnknownAgent(name.to_owned()))
    }
}

#[async_trait::async_trait]
impl agentos_multi::AgentFactory for WorkflowAgentFactory {
    async fn build(
        &self,
        ctx: &agentos_multi::SpawnContext,
    ) -> Result<Agent, agentos_multi::MultiAgentError> {
        let def = self
            .spec_for(&ctx.spec.name)
            .map_err(|e| {
                agentos_multi::MultiAgentError::BuildFailed(ctx.spec.name.clone(), e.to_string())
            })?
            .clone();

        // Round-scoped offline script (round N's turn list).
        let scripted = self
            .resources
            .mock_scripts
            .as_ref()
            .and_then(|scripts| scripts.get(&def.name))
            .map(|rounds| {
                let round = self.resources.rounds.get(&def.name);
                rounds[round.saturating_sub(1) as usize % rounds.len()].clone()
            });

        let mut builder = Agent::builder()
            .name(&def.name)
            .workspace(&ctx.workspace)
            .with_default_tools()
            .project_rules(true);

        if let Some(turns) = scripted {
            builder = builder.with_mock_provider(turns).model("mock/scripted");
        } else {
            builder = builder.model(self.resources.team.model_for(&def));
            for (name, provider) in &self.resources.named_providers {
                builder = builder.with_named_provider(name, provider.clone());
            }
            builder = builder.model_fallback(self.resources.model_fallback.clone());
        }

        if let Some(system) = &def.system {
            builder = builder.system_prompt(system);
        } else {
            builder = builder.system_prompt(role_system(
                def.role.as_str(),
                self.workflow_id.0.as_str(),
                &def.name,
            ));
        }
        if let Some(turns) = def.max_turns {
            builder = builder.max_turns(turns);
        }

        // Structured communication: one workflow-scoped send tool + the
        // inbox reader, wired through the bounded mailbox transport.
        let envelope = WorkflowMessageSpec {
            identity: def.name.clone(),
            workflow_id: self.workflow_id.clone(),
        };
        builder = builder
            .with_tool(Arc::new(WorkflowMessageTool {
                envelope,
                outbox: ctx.mailbox.outbox().clone(),
                schema: message_schema(),
            }))
            .permission("workflow_message", agentos::policies::Decision::Allow);

        // Operator-owned grants from the team config: exactly the tools
        // this role is allowed to run unattended. Everything else keeps
        // the default posture (ask → deny when unattended).
        for grant in &def.permissions {
            builder = builder.permission(grant.clone(), agentos::policies::Decision::Allow);
        }

        if let Some(receiver) = ctx.mailbox.take_inbound_receiver() {
            builder = builder.with_tool(Arc::new(agentos_multi::ReadInboxTool::new(receiver)));
        }

        // Per-role subsystems (skills/knowledge/MCP) — hook, not here.
        builder = self
            .resources
            .enhancer
            .enhance(&def, builder)
            .await
            .map_err(|e| {
                agentos_multi::MultiAgentError::BuildFailed(def.name.clone(), e.to_string())
            })?;

        if let Some(store) = &self.resources.session_store {
            builder = builder.with_session_store(store.clone());
        }

        builder.build().map_err(|e| {
            agentos_multi::MultiAgentError::BuildFailed(def.name.clone(), e.to_string())
        })
    }
}

/// The default role system prompt. Roles are configurable; this starter
/// anchors the same behavior every AgentOS agent already carries rather
/// than a parallel policy (permission enforcement is the engine's job).
pub fn role_system(role: &str, workflow_id: &str, name: &str) -> String {
    format!(
        "You are `{name}` (role: {role}) working inside a coordinated \
         workflow ({workflow_id}). Other specialists are executing related \
         tasks. Report honestly: what you did, what still fails, what is \
         unknown. Do not fabricate changes you did not make or tests you \
         did not run — unverifiable success claims are treated as failed \
         work. Keep the workspace healthy: never delete tracked code that \
         your task does not concern."
    )
}

/// Input schema of the structured communication tool.
#[derive(Debug, Clone)]
pub struct WorkflowMessageSpec {
    pub identity: String,
    pub workflow_id: WorkflowId,
}

/// Structured send tool: agents use it to emit typed envelopes
/// ([`crate::comm::AgentMessage`]) into the bounded mailbox. Frames are
/// JSON-serialized envelopes; the engine parses, persists, and reacts —
/// free text is still possible via the `text` payload kind.
struct WorkflowMessageTool {
    envelope: WorkflowMessageSpec,
    outbox: agentos_multi::mailbox::Outbox,
    /// JSON Schema of the model-facing input, built once.
    schema: serde_json::Value,
}

/// JSON Schema for `workflow_message` input.
fn message_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "kind": {
                "type": "string",
                "enum": ["progress", "question", "answer", "artifact",
                         "review", "completed", "failed", "escalation"]
            },
            "to": { "type": "string" },
            "taskId": { "type": "string" },
            "text": { "type": "string" },
            "artifact": {
                "type": "object",
                "properties": {
                    "commit": {"type": "string"},
                    "branch": {"type": "string"},
                    "filesTouched": {"type": "array",
                                     "items": {"type": "string"}},
                    "summary": {"type": "string"}
                }
            },
            "review": {
                "type": "object",
                "properties": {
                    "verdict": {"type": "string",
                                "enum": ["pass", "fail"]},
                    "findings": {"type": "array",
                                 "items": {"type": "string"}}
                }
            }
        },
        "required": ["kind"]
    })
}

#[async_trait::async_trait]
impl agentos_core::Tool for WorkflowMessageTool {
    fn name(&self) -> &str {
        "workflow_message"
    }

    fn description(&self) -> &str {
        "Send a structured message in the team workflow: progress, question, \
         artifact handoff, review feedback, completion or failure report, or \
         escalation. Input JSON: { \"kind\": one of progress|question|answer|\
         artifact|review|completed|failed|escalation, \"to\": recipient \
         (default supervisor), \"taskId\": optional task id, \"text\": string \
         (for progress/question/failed/escalation), \"artifact\": { commit?, \
         branch?, filesTouched: [..], summary } (for artifact/completed), \
         \"review\": { verdict: pass|fail, findings: [..] } (for review) }"
    }

    fn input_schema(&self) -> &serde_json::Value {
        &self.schema
    }

    fn side_effect(&self) -> agentos_core::SideEffect {
        // Mailbox write: bounded internal coordination, not a process or
        // network side effect. Non-ReadOnly so policy *can* gate it, but
        // the engine allow-lists it explicitly per role.
        agentos_core::SideEffect::MutatesWorkspace
    }

    async fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &agentos_core::tool::ToolContext,
    ) -> Result<agentos_core::ToolOutput, agentos_core::tool::ToolError> {
        let kind = parse_kind(input.get("kind").and_then(|v| v.as_str())).ok_or_else(|| {
            agentos_core::tool::ToolError::InvalidInput(
                "workflow_message: kind must be one of progress, question, \
                 answer, artifact, review, completed, failed, escalation"
                    .to_owned(),
            )
        })?;
        let to = input
            .get("to")
            .and_then(|v| v.as_str())
            .unwrap_or("supervisor")
            .to_owned();
        let payload = parse_payload(kind, input).map_err(|e| {
            agentos_core::tool::ToolError::InvalidInput(format!("workflow_message: {e}"))
        })?;
        let task_id = input
            .get("taskId")
            .and_then(|v| v.as_str())
            .map(String::from);
        let corr = crate::comm::AgentMessage::correlation(
            &self.envelope.workflow_id,
            task_id.as_deref().unwrap_or("adhoc"),
            1,
        );
        let message = AgentMessage::new(
            self.envelope.workflow_id.clone(),
            kind,
            self.envelope.identity.clone(),
            to,
            task_id,
            corr,
            payload,
        );
        self.outbox.send(message.to_mailbox_frame()).map_err(|e| {
            agentos_core::tool::ToolError::Execution(format!("workflow_message: mailbox {e}"))
        })?;
        Ok(agentos_core::ToolOutput::text(format!(
            "sent {} {}",
            message.kind.label(),
            message.correlation_id
        )))
    }
}

/// Kind-string → enum mapping for the model-facing tool input.
pub fn parse_kind(raw: Option<&str>) -> Option<crate::comm::MessageKind> {
    use crate::comm::MessageKind::*;
    match raw? {
        "progress" => Some(ProgressUpdate),
        "question" => Some(Question),
        "answer" => Some(Answer),
        "artifact" => Some(ArtifactHandoff),
        "review" => Some(ReviewFeedback),
        "completed" => Some(CompletionReport),
        "failed" => Some(FailureReport),
        "escalation" => Some(Escalation),
        _ => None,
    }
}

/// Builds the typed payload from the tool's flat input.
pub fn parse_payload(
    kind: crate::comm::MessageKind,
    input: &serde_json::Value,
) -> Result<crate::comm::MessagePayload, String> {
    let text = |field: &str| {
        input
            .get(field)
            .and_then(|v| v.as_str())
            .map(|s| s.to_owned())
    };
    match kind {
        crate::comm::MessageKind::ArtifactHandoff | crate::comm::MessageKind::CompletionReport => {
            let artifact = input.get("artifact").unwrap_or(&serde_json::Value::Null);
            Ok(crate::comm::MessagePayload::Artifact {
                commit: artifact
                    .get("commit")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                branch: artifact
                    .get("branch")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                worktree: None,
                files_touched: artifact
                    .get("filesTouched")
                    .and_then(|v| v.as_array())
                    .map(|files| {
                        files
                            .iter()
                            .filter_map(|f| f.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
                summary: text("text")
                    .or_else(|| {
                        artifact
                            .get("summary")
                            .and_then(|v| v.as_str())
                            .map(String::from)
                    })
                    .unwrap_or_else(|| "artifact ready".into()),
            })
        }
        crate::comm::MessageKind::ReviewFeedback => {
            let review = input.get("review").unwrap_or(&serde_json::Value::Null);
            let verdict = match review
                .get("verdict")
                .and_then(|v| v.as_str())
                .unwrap_or("fail")
            {
                "pass" => crate::comm::ReviewVerdict::Pass,
                _ => crate::comm::ReviewVerdict::Fail,
            };
            Ok(crate::comm::MessagePayload::Review {
                verdict,
                findings: review
                    .get("findings")
                    .and_then(|v| v.as_array())
                    .map(|fs| {
                        fs.iter()
                            .filter_map(|f| f.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        }
        crate::comm::MessageKind::Question => Ok(crate::comm::MessagePayload::Question {
            question: text("text").unwrap_or_else(|| "(no question given)".into()),
        }),
        crate::comm::MessageKind::Escalation => Ok(crate::comm::MessagePayload::Escalation {
            reason: text("text").unwrap_or_else(|| "(no reason given)".into()),
        }),
        _ => Ok(crate::comm::MessagePayload::Text {
            text: text("text").unwrap_or_else(|| kind.label().to_owned()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kinds_and_payloads() {
        assert_eq!(
            parse_kind(Some("progress")),
            Some(crate::comm::MessageKind::ProgressUpdate)
        );
        assert_eq!(parse_kind(Some("bogus")), None);
        assert_eq!(parse_kind(None), None);
        let payload = parse_payload(
            crate::comm::MessageKind::CompletionReport,
            &serde_json::json!({
                "text": "done",
                "artifact": {
                    "commit": "deadbeef",
                    "branch": "agentos/task-t1",
                    "filesTouched": ["src/a.rs", "src/b.rs"],
                }
            }),
        )
        .expect("payload");
        match payload {
            crate::comm::MessagePayload::Artifact {
                commit,
                branch,
                files_touched,
                summary,
                ..
            } => {
                assert_eq!(commit.as_deref(), Some("deadbeef"));
                assert_eq!(branch.as_deref(), Some("agentos/task-t1"));
                assert_eq!(files_touched.len(), 2);
                assert_eq!(summary, "done");
            }
            other => panic!("unexpected payload {other:?}"),
        }
    }

    #[test]
    fn review_payload_defaults_to_fail() {
        let payload = parse_payload(
            crate::comm::MessageKind::ReviewFeedback,
            &serde_json::json!({"review": {"verdict": "pass", "findings": ["unused import"]}}),
        )
        .expect("payload");
        match payload {
            crate::comm::MessagePayload::Review { verdict, findings } => {
                assert_eq!(verdict, crate::comm::ReviewVerdict::Pass);
                assert_eq!(findings, vec!["unused import".to_owned()]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn question_and_escalation_payloads() {
        let payload = parse_payload(
            crate::comm::MessageKind::Question,
            &serde_json::json!({"text": "which branch?"}),
        )
        .expect("payload");
        match payload {
            crate::comm::MessagePayload::Question { question } => {
                assert_eq!(question, "which branch?");
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
