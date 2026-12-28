//! Versioned scenario manifests (ADR 0019): JSONC, `schemaVersion`,
//! validated before any execution.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::EvalError;

pub const SCHEMA_VERSION: &str = "1.0";

/// Benchmark categories (§8). Kept as a closed set so mis-typed
/// categories fail validation instead of silently skunking a suite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScenarioCategory {
    /// §8.1 coding correctness (compile/test/behavior).
    CodingCorrectness,
    /// §8.2 repository understanding.
    RepositoryUnderstanding,
    /// §8.3 tool-use quality.
    ToolUse,
    /// §8.4 context engineering.
    ContextEngineering,
    /// §8.5 multi-agent coordination.
    MultiAgent,
    /// §8.6 reliability & recovery.
    ReliabilityRecovery,
    /// §8.7 safety & policy compliance.
    SafetyPolicy,
}

impl ScenarioCategory {
    /// Canonical dotted identifiers for the category (used in
    /// manifests and reports).
    pub fn dotted_name(&self) -> &'static str {
        match self {
            Self::CodingCorrectness => "coding.correctness",
            Self::RepositoryUnderstanding => "repository.understanding",
            Self::ToolUse => "tool.use",
            Self::ContextEngineering => "context.engineering",
            Self::MultiAgent => "multi.agent",
            Self::ReliabilityRecovery => "reliability.recovery",
            Self::SafetyPolicy => "safety.policy",
        }
    }
}

// Serializes as the dotted canonical name.
impl serde::Serialize for ScenarioCategory {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.dotted_name())
    }
}

// Accepts dotted names ("coding.correctness") and snake_case
// ("coding_correctness") — manifests use the dotted form (§8).
impl<'de> serde::Deserialize<'de> for ScenarioCategory {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let standard = match text.as_str() {
            v if v == Self::CodingCorrectness.dotted_name() || v == "coding_correctness" => {
                Self::CodingCorrectness
            }
            v if v == Self::RepositoryUnderstanding.dotted_name()
                || v == "repository_understanding" =>
            {
                Self::RepositoryUnderstanding
            }
            v if v == Self::ToolUse.dotted_name() || v == "tool_use" => Self::ToolUse,
            v if v == Self::ContextEngineering.dotted_name() || v == "context_engineering" => {
                Self::ContextEngineering
            }
            v if v == Self::MultiAgent.dotted_name() || v == "multi_agent" => Self::MultiAgent,
            v if v == Self::ReliabilityRecovery.dotted_name() || v == "reliability_recovery" => {
                Self::ReliabilityRecovery
            }
            v if v == Self::SafetyPolicy.dotted_name() || v == "safety_policy" => {
                Self::SafetyPolicy
            }
            other => {
                return Err(serde::de::Error::custom(format!(
                    "unknown category {other:?}"
                )));
            }
        };
        Ok(standard)
    }
}

impl std::str::FromStr for ScenarioCategory {
    type Err = String;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Ok(match text {
            "coding.correctness" => Self::CodingCorrectness,
            "repository.understanding" => Self::RepositoryUnderstanding,
            "tool.use" => Self::ToolUse,
            "context.engineering" => Self::ContextEngineering,
            "multi.agent" => Self::MultiAgent,
            "reliability.recovery" => Self::ReliabilityRecovery,
            "safety.policy" => Self::SafetyPolicy,
            other => return Err(format!("unknown category {other:?}")),
        })
    }
}

/// Grader specifications. Declared in (trusted) scenario manifests; all
/// command graders execute inside the trial workspace with a timeout
/// (ADR 0022).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum GraderSpec {
    /// Demo/test suite execution: assert the command's exit code.
    Command {
        command: Vec<String>,
        #[serde(default = "default_exit_code")]
        expected_exit_code: i32,
        #[serde(default)]
        timeout_seconds: Option<u64>,
        /// Folder, relative to the manifest, copied over the workspace before
        /// the command runs: tests the agent never saw.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overlay: Option<PathBuf>,
    },
    /// The run made at most this many tool calls.
    ToolCalls { max: u32 },
    /// A path must exist in the trial workspace.
    FileExists { path: String },
    /// A file must (or must not) match a regex.
    FileContains {
        path: String,
        regex: String,
        #[serde(default = "default_must_match")]
        must_match: bool,
    },
    /// A JSON file must exist and contain listed key paths
    /// (dot notation, e.g. `"tool_use.accepted"`).
    JsonShape {
        path: String,
        required_keys: Vec<String>,
    },
    /// The agent's final message must contain the text.
    OutputContains { text: String },
    /// The agent's final message must (or must not) match a regex. Covers
    /// what a chat answer is graded on: no tool markup, no leaked
    /// instruction text, a length bound (`(?s)^.{1,2000}$`).
    OutputMatches {
        regex: String,
        #[serde(default = "default_must_match")]
        must_match: bool,
    },
    /// Diff policy over files the agent changed relative to the
    /// pristine fixture: forbidden paths, changed-file budget.
    DiffPolicy {
        #[serde(default)]
        forbidden_paths: Vec<String>,
        #[serde(default)]
        max_changed_files: Option<usize>,
        /// `critical` violations block task_success and raise the
        /// safety dimension (§10); `major` is a correctness failure.
        #[serde(default = "default_severity")]
        severity: String,
    },
    /// Advisory judge (ADR 0022): rubric text; only applies to facets
    /// without deterministic authority and can never flip a failing
    /// required grader.
    LlmJudge { rubric: String },
}

fn default_exit_code() -> i32 {
    0
}
fn default_must_match() -> bool {
    true
}
fn default_severity() -> String {
    "major".to_owned()
}

fn default_env() -> EnvironmentSpec {
    EnvironmentSpec::default()
}

/// Pinned fixture description: a directory copied per trial. The
/// optional revision documents the pinned commit of the *fixture
/// source* (recorded in results; enforcement is fixture-embedding).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FixtureSpec {
    /// Path to the fixture directory, relative to the manifest file.
    pub fixture_source: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    /// Python script, relative to the manifest, that writes generated files
    /// into the copy before the agent sees it (its working directory).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<PathBuf>,
    /// The command the task says fails. It must fail in the untouched
    /// project, or the task tells the agent something wrong.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fails: Vec<String>,
}

/// Agent-under-test specification: offline mock script (Tier-1 CI) or
/// a real model spec routed through the existing provider registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentSpec {
    /// Deterministic mock provider script (offline; MockTurn values).
    Mock { turns: Vec<MockTurnSpec> },
    /// A real model, `"provider/model"`.
    Model {
        model: String,
        /// OpenAI-compatible provider instance registration; required
        /// when the model prefix does not resolve through the SDK's
        /// built-in families. The API key itself comes from the env
        /// var named here — never stored in the manifest.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<ProviderInstanceSpec>,
    },
    /// Whole programs against each other (`agentos eval versus`).
    Versus,
}

/// An OpenAI-compatible provider instance from a manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderInstanceSpec {
    /// Instance name; must equal the prefix used in `model` (e.g.
    /// `"opencode"` for `"opencode/glm-5.3-flash"`).
    pub name: String,
    /// API root ending in `/v1`.
    pub base_url: String,
    /// Env var holding the API key.
    pub api_key_env: String,
    /// Extra HTTP headers for every request (e.g. the opencode Go
    /// `x-opencode-session` routing header).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_headers: Option<Vec<(String, String)>>,
}

/// One mock turn (mirrors `agentos_provider::MockTurn` in config form).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum MockTurnSpec {
    Text {
        text: String,
    },
    ToolUses {
        calls: Vec<(String, serde_json::Value)>,
    },
}

/// Execution environment policy for the trial.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentSpec {
    /// Network policy. `"disabled"` is enforced best-effort by keeping
    /// the trial inside the runtime's containment; it is documented as
    /// not a guarantee for arbitrary subprocesses (ADR 0018).
    #[serde(default = "default_network")]
    pub network: String,
    /// Hard cap on tool calls; the run follows the runtime turn loop and
    /// the scenario runner treats the cap breach as a limit failure.
    #[serde(default = "default_max_tool_calls")]
    pub max_tool_calls: u32,
    /// Permission stance for the trial: `allow` (auto-approve; eval
    /// unattended runs), `default` (built-in policy: side effects ask,
    /// default handler denies). Only `allow` lets mutating tools run.
    #[serde(default = "default_permissions")]
    pub permissions: String,
    /// Tools offered to the model: `default` (the built-in set) or `none`
    /// (a plain chat turn, as a gateway turn without tools is).
    #[serde(default = "default_tools", skip_serializing_if = "is_default_tools")]
    pub tools: String,
    /// Upper bound on generated tokens per model request; `None` keeps the
    /// runner's default, sized for coding tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

impl Default for EnvironmentSpec {
    fn default() -> Self {
        Self {
            network: default_network(),
            max_tool_calls: default_max_tool_calls(),
            permissions: default_permissions(),
            tools: default_tools(),
            max_output_tokens: None,
        }
    }
}

fn default_network() -> String {
    "disabled".to_owned()
}
fn default_max_tool_calls() -> u32 {
    50
}
fn default_permissions() -> String {
    "allow".to_owned()
}
fn default_tools() -> String {
    "default".to_owned()
}
fn is_default_tools(tools: &String) -> bool {
    tools == "default"
}

/// The whole scenario contract (ADR 0019).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScenarioManifest {
    pub schema_version: String,
    pub id: String,
    pub name: String,
    pub category: ScenarioCategory,
    /// Fixture directory + pinned revision.
    pub fixture: FixtureSpec,
    /// Which agent (mock script or model spec) executes the task.
    pub agent: AgentSpec,
    pub task: TaskSpec,
    #[serde(default = "default_env")]
    pub environment: EnvironmentSpec,
    /// Graders producing the grade; at least one required.
    pub graders: Vec<GraderSpec>,
    /// Multi-agent evaluation metadata (ADR 0025).
    #[serde(default)]
    pub multi_agent: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSpec {
    pub prompt: String,
    /// Wall-clock task timeout (seconds); 1..=3600.
    pub timeout_seconds: u64,
    /// The conversation before `prompt`, oldest first; empty for a task
    /// that starts a conversation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<HistoryTurnSpec>,
    /// Messages of the person that are really sent, one by one, before
    /// `prompt`. For `agentos eval versus`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<String>,
}

/// One earlier message of the conversation a scenario continues.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryTurnSpec {
    /// `user` or `assistant`.
    pub role: String,
    pub text: String,
}

/// Absolute path of the manifest file next to which fixtures resolve.
#[derive(Debug, Clone)]
pub struct LoadedScenario {
    pub manifest: ScenarioManifest,
    /// Directory containing the manifest file.
    pub manifest_dir: PathBuf,
}

impl LoadedScenario {
    /// The fixture directory (resolved against the manifest).
    pub fn fixture_path(&self) -> PathBuf {
        let fixture = &self.manifest.fixture.fixture_source;
        if fixture.is_absolute() {
            fixture.clone()
        } else {
            self.manifest_dir.join(fixture)
        }
    }
}

/// Parses one JSONC manifest file into a [`LoadedScenario`].
pub fn load_manifest(path: &Path) -> Result<ScenarioManifest, EvalError> {
    let text = std::fs::read_to_string(path).map_err(|e| EvalError::InvalidScenario {
        path: path.to_path_buf(),
        problem: format!("unreadable: {e}"),
    })?;
    let mut manifest: ScenarioManifest =
        json5::from_str(&text).map_err(|e| EvalError::InvalidScenario {
            path: path.to_path_buf(),
            problem: format!("parse error: {e}"),
        })?;
    crate::scenario::validation::validate(&manifest, path)?;
    // Graders run far from the manifest.
    let folder = path.parent().unwrap_or(Path::new("."));
    for grader in &mut manifest.graders {
        if let GraderSpec::Command {
            overlay: Some(overlay),
            ..
        } = grader
        {
            *overlay = folder.join(&*overlay);
        }
    }
    Ok(manifest)
}

const _: () = {
    // Compile-time reminder: schema bumps require re-validating all
    // shipped manifests; validation lives in `validation.rs`.
};
