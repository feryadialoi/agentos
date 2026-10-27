//! Declarative team configuration (v0.10 §3A; JSONC per ADR 0016).
//!
//! The engine must not hardcode roles: the same JSONC shape expresses a
//! software-engineering team or any other role set. ```agentos.jsonc```
//! conventions carry over — comments and trailing commas supported via
//! `json5` (J0J: the file parses as standard JSON too).

use serde::{Deserialize, Serialize};

use crate::error::WorkflowError;

/// Advanced fields the typed config does not model yet, preserved
/// verbatim through parse/serialize round trips: the declarative config
/// evolves faster than the typed surface, and a builder UI that edits
/// forms must never silently drop fields it does not render (v0.12).
pub type ExtraFields = std::collections::BTreeMap<String, serde_json::Value>;

/// One structured team-config issue with a JSON path, for form UIs that
/// map server validation onto visible fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigIssue {
    /// JSON path into the team config (e.g. `agents[0].name`).
    pub path: String,
    /// Stable machine code (`name_required`, `duplicate_agent`, ...).
    pub code: String,
    /// Human-readable corrective message.
    pub message: String,
}

/// One named agent identity available to the workflow.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDef {
    /// Registry-unique name the model refers to.
    pub name: String,
    /// Free-form role tag; plans bind tasks to roles ("architect",
    /// "developer", ...). Uninterpreted by the engine beyond matching.
    pub role: String,
    /// Model override (e.g. `openai/gpt-4o-mini`); default = workflow-wide.
    #[serde(default)]
    pub model: Option<String>,
    /// System prompt override.
    #[serde(default)]
    pub system: Option<String>,
    /// Per-task turn budget.
    #[serde(default)]
    pub max_turns: Option<u32>,
    /// Tool-hint allowlist for the factory (empty = default toolset).
    #[serde(default)]
    pub tools: Vec<String>,
    /// File-isolation hint: `shared` or `git_worktree`.
    #[serde(default)]
    pub isolation: IsolationDef,
    /// Explicit tool permission grants (allow-list) for this role.
    /// Unlisted tools fall through the default policy — ask → deny for
    /// unattended agents. Grant exactly what the role needs: e.g.
    /// developers get `write_file`, `edit_file`, `git_commit`; reviewers
    /// stay read-only.
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Skills available to this agent (SKILL.md discovery names).
    #[serde(default)]
    pub skills: Vec<String>,
    /// Knowledge-base scopes the role may read; empty = none granted.
    #[serde(default)]
    pub knowledge_scopes: Vec<String>,
    /// MCP servers the role may discover/execute through Code Mode.
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    /// Unknown/advanced fields, preserved verbatim (v0.12: builders must
    /// round-trip what they do not render).
    #[serde(flatten, default, skip_serializing_if = "ExtraFields::is_empty")]
    pub extra: ExtraFields,
}

/// File-isolation strategy (mirrors `agentos_multi::Isolation`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationDef {
    /// Share the parent workspace.
    #[default]
    Shared,
    /// Own throwaway git worktree + task branch.
    GitWorktree,
}

/// A configurable workflow gate (§3E). Evidence-based by construction:
/// shell gates record command output; reviewer gates record the agent's
/// structured verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GateDef {
    /// Stable gate name referenced by plans and policies.
    pub name: String,
    #[serde(flatten)]
    pub kind: GateKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GateKind {
    /// A role agent reviews current integration state; verdict JSON.
    AgentReview { agent: Option<String> },
    /// Deterministic command run in the workspace; exit code = verdict.
    Shell {
        command: String,
        /// Optional working directory relative to the workspace (git repo
        /// root where the integration branch lives).
        cwd: Option<String>,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
}

/// Supervision policy (§3F) — the supervisor only observes state and
/// budget counters; no model calls (ADR 0034).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkflowConfig {
    /// Max tasks running concurrently across the team.
    pub max_concurrent: usize,
    /// Rework rounds per task after first failure (bounded rework §3E).
    pub rework_rounds: u32,
    /// Workflow-wide cap on rework tasks (bounded total).
    pub max_rework_tasks: u32,
    /// No observed message from a running task for this long → stall
    /// handling (blocked → reassign/bounded retry → escalate).
    pub stall_timeout_secs: Option<u64>,
    /// Hard wall-clock deadline per task run.
    pub task_timeout_secs: Option<u64>,
    /// Gates run at delivery (names into [`TeamConfig::gates`]); default:
    /// every declared gate runs.
    pub delivery_gates: Vec<String>,
    /// Actions requiring durable human approval (§3G): `"deliver"` (merge
    /// into the parent working branch) and/or `"external"` (any
    /// non-workspace side effect a task explicitly requests).
    pub approvals: Vec<String>,
    /// Unknown/advanced fields, preserved verbatim.
    #[serde(flatten, default, skip_serializing_if = "ExtraFields::is_empty")]
    pub extra: ExtraFields,
}

impl Default for WorkflowConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 4,
            rework_rounds: 1,
            max_rework_tasks: 8,
            stall_timeout_secs: None,
            task_timeout_secs: None,
            delivery_gates: Vec::new(),
            approvals: Vec::new(),
            extra: ExtraFields::new(),
        }
    }
}

impl WorkflowConfig {
    /// Which action kinds currently demand approval.
    pub fn requires_approval(&self, kind: &str) -> bool {
        self.approvals.iter().any(|a| a == kind)
    }
}

/// The declarative team: identities, budgets, gates, supervision policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamConfig {
    /// Team name (config-level identity; engine never dispatches by it).
    pub name: String,
    /// Model used when an agent def has no override.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Registered identities. Must be non-empty for execution.
    #[serde(default)]
    pub agents: Vec<AgentDef>,
    /// Workflow-level limits and supervision policy.
    #[serde(default)]
    pub workflow: WorkflowConfig,
    /// Declared gates (referenced by delivery policy and plans).
    #[serde(default)]
    pub gates: Vec<GateDef>,
    /// Unknown/advanced fields, preserved verbatim.
    #[serde(flatten, default, skip_serializing_if = "ExtraFields::is_empty")]
    pub extra: ExtraFields,
}

impl TeamConfig {
    /// Parses JSONC (comments, trailing commas) per AgentOS conventions.
    pub fn parse(source: &str) -> Result<Self, WorkflowError> {
        let config: Self = json5::from_str(source)
            .map_err(|e| WorkflowError::Config(format!("parse error: {e}")))?;
        config.validate_names()?;
        Ok(config)
    }

    /// Loads from a file on disk.
    pub fn load(path: &std::path::Path) -> Result<Self, WorkflowError> {
        let source = std::fs::read_to_string(path)
            .map_err(|e| WorkflowError::Config(format!("read {}: {e}", path.display())))?;
        Self::parse(&source)
    }

    /// Look up an agent by the exact name.
    pub fn agent(&self, name: &str) -> Option<&AgentDef> {
        self.agents.iter().find(|a| a.name == name)
    }

    /// Look up an agent by role; duplicates resolve to the first declared.
    pub fn agent_for_role(&self, role: &str) -> Option<&AgentDef> {
        self.agents.iter().find(|a| a.role == role)
    }

    /// Gate def by name.
    pub fn gate(&self, name: &str) -> Option<&GateDef> {
        self.gates.iter().find(|g| g.name == name)
    }

    /// Effective model for an agent def (never None after validation).
    pub fn model_for(&self, agent: &AgentDef) -> String {
        agent
            .model
            .clone()
            .or_else(|| self.default_model.clone())
            .unwrap_or_else(|| agentos::builder::DEFAULT_MODEL.to_owned())
    }

    /// Structured names-check: collects **every** issue with its JSON
    /// path so form UIs can map server validation onto visible fields.
    pub fn validate_issues(&self) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();
        let mut push = |path: &str, code: &str, message: String| {
            issues.push(ConfigIssue {
                path: path.to_owned(),
                code: code.to_owned(),
                message,
            });
        };
        if self.name.trim().is_empty() {
            push("name", "name_required", "Name the team.".into());
        }
        if self.agents.is_empty() {
            push(
                "agents",
                "agents_required",
                "Add at least one team member.".into(),
            );
        }
        let mut seen = std::collections::HashSet::new();
        for (index, agent) in self.agents.iter().enumerate() {
            if agent.name.trim().is_empty() {
                push(
                    &format!("agents[{index}].name"),
                    "agent_name_required",
                    "Give this member a name.".into(),
                );
            } else if !seen.insert(agent.name.clone()) {
                push(
                    &format!("agents[{index}].name"),
                    "duplicate_agent",
                    format!("Another member is already named {:?}.", agent.name),
                );
            }
            if agent.role.trim().is_empty() {
                push(
                    &format!("agents[{index}].role"),
                    "agent_role_required",
                    format!("Pick the role {:?} works as.", agent.name),
                );
            }
        }
        let mut gate_names = std::collections::HashSet::new();
        for (index, gate) in self.gates.iter().enumerate() {
            if gate.name.trim().is_empty() {
                push(
                    &format!("gates[{index}].name"),
                    "gate_name_required",
                    "Name this gate.".into(),
                );
            } else if !gate_names.insert(gate.name.clone()) {
                push(
                    &format!("gates[{index}].name"),
                    "duplicate_gate",
                    format!("Another gate is already named {:?}.", gate.name),
                );
            }
            if let GateKind::Shell {
                timeout_secs: Some(0),
                ..
            } = &gate.kind
            {
                push(
                    &format!("gates[{index}].timeoutSecs"),
                    "gate_timeout_invalid",
                    "The timeout must be greater than zero.".into(),
                );
            }
        }
        for gate in &self.workflow.delivery_gates {
            if !gate_names.contains(gate) {
                push(
                    "workflow.deliveryGates",
                    "undeclared_gate",
                    format!("Delivery runs gate {gate:?}, which is not declared."),
                );
            }
        }
        for kind in &self.workflow.approvals {
            if !matches!(kind.as_str(), "deliver" | "external") {
                push(
                    "workflow.approvals",
                    "unknown_approval_kind",
                    format!(
                        "Unknown approval kind {kind:?} (expected \"deliver\" or \"external\")."
                    ),
                );
            }
        }
        if self.workflow.max_concurrent == 0 {
            push(
                "workflow.maxConcurrent",
                "max_concurrent_invalid",
                "At least one task must be able to run at a time.".into(),
            );
        }
        issues
    }

    /// Structural names-check without a parse round trip.
    pub fn validate_names(&self) -> Result<(), WorkflowError> {
        if let Some(issue) = self.validate_issues().into_iter().next() {
            return Err(WorkflowError::Config(issue.message));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_jsonc_with_comments_and_trailing_comma() {
        let config = TeamConfig::parse(
            r#"{
            // my team
            "name": "dev-core",
            "defaultModel": "openai/gpt-4o-mini",
            "agents": [
              {
                "name": "planner", "role": "architect",
                "isolation": "shared"
              },
              {
                "name": "dev-a", "role": "developer",
                "isolation": "git_worktree",
                "model": "openai/gpt-4o-mini"
              },
            ],
            "workflow": {
              "maxConcurrent": 3,
            },
            "gates": [
              { "name": "tests", "type": "shell", "command": "cargo test" },
            ],
        }"#,
        )
        .expect("parses");
        assert_eq!(config.agents.len(), 2);
        assert_eq!(config.agent_for_role("developer").unwrap().name, "dev-a");
        assert_eq!(config.workflow.max_concurrent, 3);
        assert!(matches!(
            config.gate("tests").unwrap().kind,
            GateKind::Shell { ref command, .. } if command == "cargo test"
        ));
    }

    #[test]
    fn unknown_fields_round_trip_verbatim() {
        let config = TeamConfig::parse(
            r#"{
            "name":"t",
            "agents":[{"name":"a","role":"r","futureField":{"nested":[1,2]}}],
            "customFlag":true
        }"#,
        )
        .expect("parses");
        assert_eq!(
            config.extra.get("customFlag"),
            Some(&serde_json::json!(true)),
            "unknown top-level fields are captured"
        );
        assert_eq!(
            config.agents[0].extra.get("futureField"),
            Some(&serde_json::json!({"nested":[1,2]})),
            "unknown agent fields are captured"
        );
        let round: TeamConfig =
            serde_json::from_value(serde_json::to_value(&config).expect("serialize"))
                .expect("deserialize");
        assert_eq!(round, config, "verbatim round trip");
    }

    #[test]
    fn validate_issues_map_json_paths() {
        let mut config = TeamConfig::parse(r#"{"name":"t","agents":[{"name":"a","role":"r"}]}"#)
            .expect("valid team");
        config.name = " ".into();
        config.workflow.max_concurrent = 0;
        let issues = config.validate_issues();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "name" && i.code == "name_required")
        );
        assert!(
            issues
                .iter()
                .any(|i| i.path == "workflow.maxConcurrent" && i.code == "max_concurrent_invalid")
        );

        config.agents.push(AgentDef {
            name: "a".into(),
            role: "r2".into(),
            ..Default::default()
        });
        let issues = config.validate_issues();
        let duplicate = issues
            .iter()
            .find(|i| i.code == "duplicate_agent")
            .expect("duplicate issue");
        assert_eq!(duplicate.path, "agents[1].name");
    }

    #[test]
    fn rejects_duplicates_and_bad_references() {
        let config = TeamConfig::parse(
            r#"{"name":"t","agents":[{"name":"a","role":"r"},{"name":"a","role":"r2"}]}"#,
        );
        let err = config.expect_err("duplicate agent name");
        assert!(err.to_string().contains("already named"));

        TeamConfig::parse(
            r#"{"name":"t","agents":[{"name":"a","role":"r"}],"workflow":{"deliveryGates":["nope"]}}"#,
        )
        .expect_err("undeclared delivery gate must fail at parse");
        TeamConfig::parse(
            r#"{"name":"t","agents":[{"name":"a","role":"r"}],"workflow":{"approvals":["deploy"]}}"#,
        )
        .expect_err("unknown approval kind must fail at parse");
        TeamConfig::parse(
            r#"{"name":"t","agents":[{"name":"a","role":"r"}],"workflow":{"maxConcurrent":0}}"#,
        )
        .expect_err("zero concurrency must fail");
    }

    #[test]
    fn approval_kinds_and_delivery_defaults() {
        let config = TeamConfig::parse(
            r#"{"name":"t","agents":[{"name":"a","role":"r"}],"workflow":{"approvals":["delivever"]}}"#,
        );
        assert!(config.is_err());
        let config = TeamConfig::parse(
            r#"{"name":"t","agents":[{"name":"a","role":"r"}],"workflow":{"approvals":["deliver"]}}"#,
        )
        .expect("deliver is a known kind");
        assert!(config.workflow.requires_approval("deliver"));
        assert!(!config.workflow.requires_approval("external"));
        assert_eq!(
            config.model_for(config.agent_for_role("r").unwrap()),
            agentos::builder::DEFAULT_MODEL
        );
    }
}
