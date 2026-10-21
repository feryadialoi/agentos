//! Builder for [`Agent`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentos_core::model::ModelRequest;
use agentos_core::permission::{ApprovalHandler, PermissionPolicy};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_core::tool::Tool;

use agentos_provider::anthropic::Secret;
use agentos_provider::retry::RetryPolicy;
use agentos_provider::{AnthropicConfig, AnthropicProvider, MockProvider, RetryingProvider};
use agentos_runtime::ExecutionConfig;
use agentos_session::SessionStore;
use agentos_tools::{
    EditFileTool, GitCommitTool, GitDiffTool, GitStatusTool, GlobTool, GrepTool, ListFilesTool,
    ReadFileTool, ToolRegistry, WriteFileTool,
};

#[cfg(unix)]
use agentos_tools::ShellTool;

use crate::Agent;
use crate::policies::{ApprovalChoice, MapPolicy, SideEffectPolicy};

/// Errors raised while building an [`Agent`].
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error(
        "no ANTHROPIC_API_KEY is configured; set the variable or register a provider with `with_provider`"
    )]
    MissingApiKey,
    #[error("provider {0:?} is not available; register it with `with_provider`")]
    UnknownProvider(String),
    #[error("workspace {0:?}: {1}")]
    Workspace(PathBuf, std::io::Error),
    #[error("tool or provider setup failed: {0}")]
    Setup(String),
    #[error("tool registration: {0}")]
    ToolList(String),
    #[error("invalid model specification {0:?}; use \"provider/model\" or \"model\"")]
    InvalidModelSpec(String),
    #[error("config error: {0}")]
    Config(crate::config::ConfigError),
}

impl From<agentos_core::tool::ToolError> for BuildError {
    fn from(error: agentos_core::tool::ToolError) -> Self {
        BuildError::Setup(error.to_string())
    }
}

/// Registers one tool, converting registry errors into build errors.
fn register_tool(registry: &mut ToolRegistry, tool: Arc<dyn Tool>) -> Result<(), BuildError> {
    registry
        .register(tool)
        .map_err(|e| BuildError::ToolList(e.to_string()))
}

/// The default model used when none is configured.
pub const DEFAULT_MODEL: &str = "claude-sonnet-4-5";

/// Compaction strategies selectable by name (config / builder).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionChoice {
    /// Keep the conversation as-is / fail fast on overflow (default).
    None,
    /// Drop the oldest pairable exchanges, keep a breadcrumb.
    SlidingWindow,
    /// Summarize dropped exchanges with a model call; falls back to
    /// the sliding-window behavior on provider failure.
    Summarize,
}

impl std::str::FromStr for CompactionChoice {
    type Err = BuildError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(CompactionChoice::None),
            "sliding" | "sliding_window" => Ok(CompactionChoice::SlidingWindow),
            "summarize" | "summarization" => Ok(CompactionChoice::Summarize),
            other => Err(BuildError::Setup(format!(
                "invalid compaction strategy {other:?}; expected none, sliding or summarize"
            ))),
        }
    }
}

/// Adapts an `Arc<dyn Provider>` into an owned `Box<dyn Provider>` without
/// copying the implementation.
struct ProviderBox(Arc<dyn Provider>);

#[async_trait::async_trait]
impl Provider for ProviderBox {
    fn name(&self) -> &str {
        self.0.name()
    }
    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.0.complete_stream(request).await
    }
}

/// Builds an [`Agent`].
pub struct AgentBuilder {
    name: String,
    model: Option<String>,
    providers: Vec<Arc<dyn Provider>>,
    workspace: Option<PathBuf>,
    tools: Vec<Arc<dyn Tool>>,
    default_tools: bool,
    policy: Option<Arc<dyn PermissionPolicy>>,
    approval: Option<Arc<dyn ApprovalHandler>>,
    permission_overrides: HashMap<String, crate::policies::Decision>,
    system: Option<String>,
    max_turns: u32,
    max_output_tokens: u32,
    temperature: Option<f32>,
    tool_concurrency: usize,
    api_key: Option<String>,
    retry_policy: Option<RetryPolicy>,
    session_store: Option<Arc<dyn SessionStore>>,
    max_context_tokens: Option<u64>,
    compaction: Option<CompactionChoice>,
    compaction_threshold: Option<u64>,
}

impl Default for AgentBuilder {
    fn default() -> Self {
        Self {
            name: "agentos-agent".into(),
            model: None,
            providers: Vec::new(),
            workspace: None,
            tools: Vec::new(),
            default_tools: false,
            policy: None,
            approval: None,
            permission_overrides: HashMap::new(),
            system: None,
            max_turns: 32,
            max_output_tokens: 8192,
            temperature: None,
            tool_concurrency: 4,
            api_key: None,
            retry_policy: None,
            session_store: None,
            max_context_tokens: None,
            compaction: None,
            compaction_threshold: None,
        }
    }
}

impl AgentBuilder {
    /// Display name of the agent, used in its default system prompt.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Model to use, as `"provider/model"` (e.g. `"anthropic/claude-sonnet-4-5"`)
    /// or a bare model id resolved against the default provider.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Workspace root; all tools are contained within it. Defaults to the
    /// current directory.
    pub fn workspace(mut self, root: impl Into<PathBuf>) -> Self {
        self.workspace = Some(root.into());
        self
    }

    /// Registers a custom provider, addressable by its [`Provider::name`]
    /// in the model prefix, e.g. `with_provider(my_provider)` plus
    /// `model("my_provider/my-model")`.
    pub fn with_provider(mut self, provider: Arc<dyn Provider>) -> Self {
        self.providers.push(provider);
        self
    }

    /// Registers the deterministic [`MockProvider`] under the `mock` prefix
    /// for tests and offline use.
    pub fn with_mock_provider(self, turns: Vec<agentos_provider::MockTurn>) -> Self {
        self.with_provider(Arc::new(MockProvider::new(turns)))
    }

    /// Registers the built-in tool set: `read_file`, `list_files` and
    /// (on Unix) `shell`.
    pub fn with_default_tools(mut self) -> Self {
        self.default_tools = true;
        self
    }

    /// Registers an additional custom tool.
    pub fn with_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// Overrides the permission policy. Defaults to [`SideEffectPolicy`]:
    /// read-only tools run freely, everything else asks.
    pub fn with_policy(mut self, policy: Arc<dyn PermissionPolicy>) -> Self {
        self.policy = Some(policy);
        self
    }

    /// Sets a per-tool decision override on top of the effective policy.
    pub fn permission(
        mut self,
        tool: impl Into<String>,
        decision: crate::policies::Decision,
    ) -> Self {
        self.permission_overrides.insert(tool.into(), decision);
        self
    }

    /// Overrides the approval handler used for `ask` decisions. Defaults to
    /// deny-all: an unattended agent never auto-approves.
    pub fn with_approval_handler(mut self, handler: Arc<dyn ApprovalHandler>) -> Self {
        self.approval = Some(handler);
        self
    }

    /// Approves every `ask` decision (interactive CLIs only; never install
    /// this in unattended setups).
    pub fn auto_approve_all(mut self) -> Self {
        self.approval = Some(Arc::new(ApprovalChoice::AutoApprove));
        self
    }

    /// Overrides the system prompt.
    pub fn system_prompt(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    /// Maximum model turns per run.
    pub fn max_turns(mut self, max: u32) -> Self {
        self.max_turns = max;
        self
    }

    /// `max_tokens` for model responses.
    pub fn max_output_tokens(mut self, max: u32) -> Self {
        self.max_output_tokens = max;
        self
    }

    /// Sampling temperature.
    pub fn temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// Concurrent tool executions per turn.
    pub fn tool_concurrency(mut self, limit: usize) -> Self {
        self.tool_concurrency = limit;
        self
    }

    /// Supplies the Anthropic API key directly (otherwise resolved from the
    /// `ANTHROPIC_API_KEY` environment variable).
    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// Overrides the retry policy applied to model requests.
    pub fn retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry_policy = Some(policy);
        self
    }

    /// Configures durable sessions with the given store. Runs then create
    /// or resume sessions automatically (see [`Agent::run_resuming`]).
    pub fn with_session_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.session_store = Some(store);
        self
    }

    /// Approximate conversation token budget before runs fail fast
    /// (context overflow guard). `None` = unguarded.
    pub fn max_context_tokens(mut self, limit: u64) -> Self {
        self.max_context_tokens = Some(limit);
        self
    }

    /// Compaction strategy; runs compact when the soft threshold is passed.
    pub fn with_compaction(mut self, choice: CompactionChoice) -> Self {
        self.compaction = Some(choice);
        self
    }

    /// Soft token threshold that triggers compaction (default: 80% of
    /// `max_context_tokens` when a compactor is installed).
    pub fn compaction_threshold(mut self, tokens: u64) -> Self {
        self.compaction_threshold = Some(tokens);
        self
    }

    /// Builds the agent. The workspace is canonicalized, the provider is
    /// resolved, and the default permission policy is installed here.
    pub fn build(self) -> Result<Agent, BuildError> {
        let root_raw = self.workspace.clone().unwrap_or_else(|| PathBuf::from("."));
        let workspace =
            std::fs::canonicalize(&root_raw).map_err(|e| BuildError::Workspace(root_raw, e))?;

        let model_spec = self
            .model
            .clone()
            .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
        let (provider_inner, model) = self.resolve_provider(&model_spec).map_err(|e| match e {
            BuildError::Setup(msg) => BuildError::Setup(msg),
            other => other,
        })?;
        let provider: Arc<dyn Provider> = Arc::new(RetryingProvider::new(
            provider_inner,
            self.retry_policy.unwrap_or_default(),
        ));

        let mut registry = ToolRegistry::new();
        if self.default_tools {
            register_tool(&mut registry, Arc::new(ReadFileTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(ListFilesTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(WriteFileTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(EditFileTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(GrepTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(GlobTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(GitStatusTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(GitDiffTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(GitCommitTool::new(&workspace)?))?;
            #[cfg(unix)]
            register_tool(&mut registry, Arc::new(ShellTool::new(&workspace)?))?;
        }
        for tool in self.tools {
            registry
                .register(tool)
                .map_err(|e| BuildError::Setup(e.to_string()))?;
        }

        let base_policy: Arc<dyn PermissionPolicy> = match self.policy {
            Some(policy) => policy,
            None => Arc::new(SideEffectPolicy),
        };
        let policy: Arc<dyn PermissionPolicy> = if self.permission_overrides.is_empty() {
            base_policy
        } else {
            Arc::new(MapPolicy::new(self.permission_overrides, base_policy))
        };

        let approval: Arc<dyn ApprovalHandler> = self
            .approval
            .unwrap_or_else(|| Arc::new(ApprovalChoice::DenyAll));

        let system = self
            .system
            .unwrap_or_else(|| default_system_prompt(&self.name, &workspace));

        let registry = Arc::new(registry);
        let provider_for_executor: Arc<dyn Provider> = provider;
        let compactor: Option<Arc<dyn agentos_runtime::compaction::ContextCompactor>> =
            match self.compaction {
                Some(CompactionChoice::None) | None => None,
                Some(CompactionChoice::SlidingWindow) => Some(Arc::new(
                    agentos_runtime::compaction::SlidingWindowCompactor,
                )),
                Some(CompactionChoice::Summarize) => Some(Arc::new(
                    agentos_runtime::compaction::SummarizingCompactor::new(
                        provider_for_executor.clone(),
                        model.clone(),
                    ),
                )),
            };

        let executor = agentos_runtime::Executor::new(
            provider_for_executor,
            registry.clone(),
            policy,
            approval,
            workspace.clone(),
            Some(system),
            model.clone(),
            ExecutionConfig {
                max_turns: self.max_turns,
                tool_concurrency: self.tool_concurrency,
                max_output_tokens: self.max_output_tokens,
                temperature: self.temperature,
                max_context_tokens: self.max_context_tokens,
                compaction_threshold: self.compaction_threshold,
                compact_keep_last: 8,
            },
            self.session_store,
            compactor,
        );

        Ok(Agent {
            executor: Arc::new(executor),
            name: self.name,
            model,
            workspace,
            tool_registry: registry,
        })
    }

    fn resolve_provider(&self, spec: &str) -> Result<(Box<dyn Provider>, String), BuildError> {
        if spec.is_empty() {
            return Err(BuildError::InvalidModelSpec(spec.to_owned()));
        }

        if let Some((prefix, model)) = spec.split_once('/') {
            for provider in &self.providers {
                if provider.name() == prefix {
                    return Ok((Box::new(ProviderBox(provider.clone())), model.to_owned()));
                }
            }
            if prefix == "anthropic" {
                let key = self
                    .api_key
                    .clone()
                    .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
                    .ok_or(BuildError::MissingApiKey)?;
                let provider = AnthropicProvider::new(AnthropicConfig {
                    api_key: Secret::new(key),
                    ..AnthropicConfig::default()
                })
                .map_err(|e| BuildError::Setup(e.to_string()))?;
                return Ok((Box::new(provider), model.to_owned()));
            }
            return Err(BuildError::UnknownProvider(prefix.to_owned()));
        }

        // Bare model: default to Anthropic when a key is available, else the
        // single registered custom provider.
        let key = self
            .api_key
            .clone()
            .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok());
        if let Some(key) = key {
            let provider = AnthropicProvider::new(AnthropicConfig {
                api_key: Secret::new(key),
                ..AnthropicConfig::default()
            })
            .map_err(|e| BuildError::Setup(e.to_string()))?;
            return Ok((Box::new(provider), spec.to_owned()));
        }
        if self.providers.len() == 1 {
            return Ok((
                Box::new(ProviderBox(self.providers[0].clone())),
                spec.to_owned(),
            ));
        }
        Err(BuildError::MissingApiKey)
    }
}

fn default_system_prompt(name: &str, workspace: &Path) -> String {
    let shown = workspace.display();
    format!(
        "You are {name}, a coding agent working inside the workspace at {shown}.\n\
         Use the provided tools to read files and run commands before answering questions\n\
         about the repository. Keep changes minimal and explain what you did."
    )
}
