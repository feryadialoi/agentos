//! Builder for [`Agent`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentos_core::ids::RunId;
use agentos_core::model::{ModelRequest, RequestOrigin};
use agentos_core::permission::{ApprovalHandler, PermissionPolicy};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_core::tool::Tool;

use agentos_provider::anthropic::Secret;
use agentos_provider::retry::RetryPolicy;
use agentos_provider::{
    AnthropicConfig, AnthropicProvider, FallbackProvider, FallbackTarget, MockProvider,
    OpenAiConfig, OpenAiProvider, RetryingProvider,
};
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
        "missing credential: no key is available for any configured provider; set the \
         credential environment variable declared for the selected provider in \
         agentos.jsonc (e.g. OPENAI_API_KEY or ANTHROPIC_API_KEY) or register a \
         provider instance with `with_provider`"
    )]
    MissingApiKey,
    #[error(
        "provider {0:?} is not available; register it with `with_provider`, \
         declare it in agentos.jsonc under `providers`, or use one of the known \
         provider prefixes"
    )]
    UnknownProvider(String),
    #[error(
        "{0}; set an explicit model like `<provider>/<model-id>` via `.model(..)`, \
         the `--model` CLI flag, the `model` key in agentos.jsonc or the \
         AGENTOS_MODEL environment variable"
    )]
    AmbiguousModel(String),
    #[error(
        "missing credential for provider instance {instance:?}: set the `{env}` \
         environment variable or declare another credential source"
    )]
    MissingCredential { instance: String, env: String },
    #[error("workspace {0:?}: {1}")]
    Workspace(PathBuf, std::io::Error),
    #[error("tool or provider setup failed: {0}")]
    Setup(String),
    #[error("tool registration: {0}")]
    ToolList(String),
    #[error("invalid model specification {0:?}; use \"provider/model\" or \"model\"")]
    InvalidModelSpec(String),
    #[error(
        "fallback model {entry:?} cannot be used: {reason}; every `fallback_models` entry \
         must be `<provider>/<model-id>` with a provider that resolves like the primary's"
    )]
    FallbackModel { entry: String, reason: String },
    #[error("config error: {0}")]
    Config(crate::config::ConfigError),
    #[error("provider registration: {0}")]
    Registry(crate::providers::RegistryError),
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

/// The historical default model. Retained for compatibility, but it is
/// no longer applied implicitly: resolution is provider-neutral and
/// requires an explicit model or an unambiguous provider configuration.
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
    async fn complete_stream_for(
        &self,
        request: ModelRequest,
        origin: RequestOrigin,
    ) -> Result<ModelStream, ProviderError> {
        self.0.complete_stream_for(request, origin).await
    }
    fn serves(&self, origin: &RequestOrigin) -> bool {
        self.0.serves(origin)
    }
    fn run_finished(&self, run: RunId) {
        self.0.run_finished(run);
    }
}

/// Chains held by a [`ModelFallback`], keyed by primary model spec and
/// fallback list.
type SharedChains = Arc<std::sync::Mutex<HashMap<String, Arc<FallbackProvider>>>>;

/// The fallback models of a process and the health of their chains, shared
/// by every agent built with [`AgentBuilder::model_fallback`].
///
/// Agents with the same primary model and the same fallback list get the
/// same [`FallbackProvider`], so a cool-down learned by one agent (a failed
/// primary) is honoured by all of them. Clones share the chains.
#[derive(Clone)]
pub struct ModelFallback {
    models: Vec<String>,
    cooldown: std::time::Duration,
    chains: SharedChains,
}

impl Default for ModelFallback {
    fn default() -> Self {
        Self::new(
            Vec::new(),
            agentos_provider::fallback::DEFAULT_FALLBACK_COOLDOWN,
        )
    }
}

impl std::fmt::Debug for ModelFallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelFallback")
            .field("models", &self.models)
            .field("cooldown", &self.cooldown)
            .finish_non_exhaustive()
    }
}

impl ModelFallback {
    /// Fallback entries (`"provider/model"`, in order) and the time a failed
    /// model is skipped before it is probed again.
    pub fn new(models: Vec<String>, cooldown: std::time::Duration) -> Self {
        Self {
            models,
            cooldown,
            chains: Arc::default(),
        }
    }

    /// The fallback entries, in order.
    pub fn models(&self) -> &[String] {
        &self.models
    }

    /// Whether no fallback model is configured.
    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    /// Number of chains built so far (one per primary model spec).
    pub fn chain_count(&self) -> usize {
        self.chains.lock().map_or(0, |chains| chains.len())
    }
}

/// Builds an [`Agent`].
pub struct AgentBuilder {
    name: String,
    model: Option<String>,
    fallback_models: Vec<String>,
    fallback_cooldown: std::time::Duration,
    /// Set by [`AgentBuilder::model_fallback`]: where the chain of this
    /// agent is kept, so other agents with the same primary reuse it.
    fallback_chains: Option<SharedChains>,
    registry: crate::providers::ProviderRegistry,
    registration_errors: Vec<crate::providers::RegistryError>,
    workspace: Option<PathBuf>,
    tools: Vec<Arc<dyn Tool>>,
    default_tools: bool,
    policy: Option<Arc<dyn PermissionPolicy>>,
    approval: Option<Arc<dyn ApprovalHandler>>,
    permission_overrides: HashMap<String, crate::policies::Decision>,
    system: Option<String>,
    persona: Option<String>,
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
    midstream_retry_attempts: u32,
    /// Stuck-loop guard threshold (`ExecutionConfig::stuck_call_threshold`).
    /// Off here until the server maps the stuck stop to its own error
    /// class; today it would surface as a retryable internal error.
    stuck_call_threshold: u32,
    /// v0.7: byte-exact unchanged-read elision for the default `read_file`
    /// tool. Off by default (Jev-consulted); see ADR 0026.
    read_file_elide_unchanged: bool,
    shell_block_internal_hosts: bool,
    mcp_hub: Option<Arc<crate::mcp_hub::McpHub>>,
    extensions: Option<Arc<dyn agentos_runtime::extension::Extensions>>,
    owner_runs: bool,
    project_rules: bool,
    finish_check: Option<String>,
    undoable: bool,
    host_files: Option<Arc<dyn agentos_tools::host::HostFiles>>,
}

impl Default for AgentBuilder {
    fn default() -> Self {
        Self {
            name: "agentos-agent".into(),
            model: None,
            fallback_models: Vec::new(),
            fallback_cooldown: agentos_provider::fallback::DEFAULT_FALLBACK_COOLDOWN,
            fallback_chains: None,
            registry: crate::providers::ProviderRegistry::new(),
            registration_errors: Vec::new(),
            workspace: None,
            tools: Vec::new(),
            default_tools: false,
            policy: None,
            approval: None,
            permission_overrides: HashMap::new(),
            system: None,
            persona: None,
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
            midstream_retry_attempts: 4,
            stuck_call_threshold: 0,
            read_file_elide_unchanged: false,
            shell_block_internal_hosts: false,
            mcp_hub: None,
            extensions: None,
            owner_runs: false,
            project_rules: false,
            finish_check: None,
            undoable: false,
            host_files: None,
        }
    }
}

impl AgentBuilder {
    /// Declares that every run of this agent is made for the owner of the
    /// deployment. True for a program only its owner uses, such as the CLI.
    /// A server that answers several people leaves it off (the default) and
    /// marks each run instead ([`agentos_runtime::RunToolPolicy::owner`]).
    pub fn owner_runs(mut self, owner: bool) -> Self {
        self.owner_runs = owner;
        self
    }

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

    /// Models tried in order when the primary fails after its retries
    /// with an error another provider could fix (transport, timeout, 5xx,
    /// rate limit, authentication or quota). Each entry is
    /// `"provider/model"` and must resolve at `build()`. Empty (the
    /// default) keeps the single-model behaviour.
    pub fn fallback_models(mut self, models: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.fallback_models = models.into_iter().map(Into::into).collect();
        self
    }

    /// How long a model that failed is skipped before it is probed again
    /// (default 5 minutes). Zero tries it first on every request.
    pub fn fallback_cooldown(mut self, cooldown: std::time::Duration) -> Self {
        self.fallback_cooldown = cooldown;
        self
    }

    /// Uses the fallback models and cool-down of `fallback`, and keeps this
    /// agent's chain in it: every agent built from the same
    /// [`ModelFallback`] with the same primary model shares one chain and
    /// so one health state. Replaces [`AgentBuilder::fallback_models`] and
    /// [`AgentBuilder::fallback_cooldown`].
    pub fn model_fallback(mut self, fallback: ModelFallback) -> Self {
        self.fallback_models = fallback.models;
        self.fallback_cooldown = fallback.cooldown;
        self.fallback_chains = Some(fallback.chains);
        self
    }

    /// Workspace root; all tools are contained within it. Defaults to the
    /// current directory.
    pub fn workspace(mut self, root: impl Into<PathBuf>) -> Self {
        self.workspace = Some(root.into());
        self
    }

    /// Registers a custom provider instance, addressable by its
    /// [`Provider::name`] in the model prefix, e.g. `with_provider(my_provider)`
    /// plus `model("my_provider/my-model")`. Duplicate instance names are
    /// reported at `build()` time.
    pub fn with_provider(mut self, provider: Arc<dyn Provider>) -> Self {
        if let Err(err) = self.registry.register(provider) {
            self.registration_errors.push(err);
        }
        self
    }

    /// Registers a custom provider instance under an explicit runtime
    /// name, independent of `provider.name()`:
    /// `with_named_provider("ollama", openai_provider)` plus
    /// `model("ollama/qwen3-coder")`.
    pub fn with_named_provider(
        mut self,
        name: impl Into<String>,
        provider: Arc<dyn Provider>,
    ) -> Self {
        if let Err(err) = self.registry.register_named(name, provider) {
            self.registration_errors.push(err);
        }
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

    /// Enables byte-exact unchanged-read elision on the default `read_file`
    /// tool: re-reading a file whose content is identical to an earlier
    /// read in the same run returns a short note instead of duplicating
    /// content already in the conversation (default off, ADR 0026).
    pub fn read_file_elide_unchanged(mut self, enabled: bool) -> Self {
        self.read_file_elide_unchanged = enabled;
        self
    }

    /// Makes the default `shell` tool refuse commands that name loopback,
    /// private, link-local or metadata addresses or the deployment's service
    /// names (default off). A lexical check, see
    /// `agentos_tools::net_guard`; `agentos serve` turns it on.
    pub fn shell_block_internal_hosts(mut self, enabled: bool) -> Self {
        self.shell_block_internal_hosts = enabled;
        self
    }

    /// Makes `read_file`, `write_file` and `edit_file` work on the files of
    /// the program that hosts the agent, such as a code editor.
    pub fn host_files(mut self, files: Arc<dyn agentos_tools::host::HostFiles>) -> Self {
        self.host_files = Some(files);
        self
    }

    /// Registers an additional custom tool.
    pub fn with_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// Attaches the live MCP connections behind this agent's tools, so
    /// hosts can reach them through [`crate::Agent::mcp_hub`].
    pub fn with_mcp_hub(mut self, hub: Arc<crate::mcp_hub::McpHub>) -> Self {
        self.mcp_hub = Some(hub);
        self
    }

    /// Lets extensions call their tools at fixed moments of every run.
    pub fn with_extensions(
        mut self,
        extensions: Option<Arc<dyn agentos_runtime::extension::Extensions>>,
    ) -> Self {
        self.extensions = extensions;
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

    /// Appends an identity persona block after the working system
    /// prompt (or, with no other prompt, after the default). The block
    /// is produced by the identity subsystem; it only shapes how the
    /// agent presents itself, never what it may execute.
    pub fn persona_block(mut self, block: impl Into<String>) -> Self {
        self.persona = Some(block.into());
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

    /// Overrides how often a mid-stream provider failure (SSE truncation,
    /// transport drop) may re-request the *same* turn. `0` disables.
    pub fn midstream_retry_attempts(mut self, attempts: u32) -> Self {
        self.midstream_retry_attempts = attempts;
        self
    }

    /// Turns on the stuck-loop guard: after `calls` consecutive identical
    /// tool calls with identical results the model gets a note, and one
    /// more stops the run. `0` (the builder default) disables it.
    pub fn stuck_call_threshold(mut self, calls: u32) -> Self {
        self.stuck_call_threshold = calls;
        self
    }

    /// Gives the model the rules in the workspace's `AGENTS.md` files (see
    /// [`ExecutionConfig::project_rules`]). Off by default.
    pub fn project_rules(mut self, on: bool) -> Self {
        self.project_rules = on;
        self
    }

    /// A shell command that must pass before a run that changed files may
    /// finish (see [`ExecutionConfig::finish_check`]). Needs the default tools.
    pub fn finish_check(mut self, command: Option<String>) -> Self {
        self.finish_check = command.filter(|command| !command.trim().is_empty());
        self
    }

    /// Makes the default file tools record what a run changes, so that
    /// `agentos_tools::undo::undo` can take it back. Off by default.
    pub fn undoable(mut self, on: bool) -> Self {
        self.undoable = on;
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
    ///
    /// Model resolution is provider-neutral (in precedence order):
    /// 1. an explicit `.model(..)` spec routed through registered provider
    ///    instances,
    /// 2. a known protocol-family prefix (`openai/`, `anthropic/`) backed
    ///    explicitly by that family's credential, when no instance of that
    ///    name is registered,
    /// 3. a bare model id routed to the single registered provider, or to
    ///    the single family whose credential (and only that one) is present
    ///    — never silently chosen among several.
    pub fn build(self) -> Result<Agent, BuildError> {
        let root_raw = self.workspace.clone().unwrap_or_else(|| PathBuf::from("."));
        let workspace =
            std::fs::canonicalize(&root_raw).map_err(|e| BuildError::Workspace(root_raw, e))?;

        if let Some(error) = self.registration_errors.first() {
            return Err(BuildError::Registry(error.clone()));
        }

        let spec = match &self.model {
            Some(model) => model.clone(),
            None => {
                let reason = if self.registry.is_empty() {
                    "no model is configured and no provider is registered".to_owned()
                } else {
                    format!(
                        "no model is configured (registered providers: {})",
                        self.registry.names().join(", ")
                    )
                };
                return Err(BuildError::AmbiguousModel(reason));
            }
        };
        let (provider_inner, model) = self.resolve_provider(&spec)?;
        // Every model of the chain gets its own retry budget: a model is
        // left only after `RetryingProvider` gave up on it.
        let retry_policy = self.retry_policy.clone().unwrap_or_default();
        let primary = RetryingProvider::new(provider_inner, retry_policy.clone());
        let mut fallback = None;
        let provider: Arc<dyn Provider> = if self.fallback_models.is_empty() {
            Arc::new(primary)
        } else {
            // An agent of a shared set reuses the chain another agent with
            // the same primary already built: one health state per primary.
            let key = format!("{spec}>{}", self.fallback_models.join(","));
            let shared = self.fallback_chains.as_ref().and_then(|chains| {
                chains
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(&key)
                    .cloned()
            });
            let chain = match shared {
                Some(chain) => chain,
                None => {
                    let mut targets = vec![FallbackTarget {
                        spec: spec.clone(),
                        model: model.clone(),
                        provider: Box::new(primary),
                    }];
                    for entry in &self.fallback_models {
                        let (inner, fallback_model) = self.resolve_fallback(entry)?;
                        targets.push(FallbackTarget {
                            spec: entry.clone(),
                            model: fallback_model,
                            provider: Box::new(RetryingProvider::new(inner, retry_policy.clone())),
                        });
                    }
                    let built = Arc::new(FallbackProvider::new(targets, self.fallback_cooldown));
                    match &self.fallback_chains {
                        // Two agents built at once: the first one stored wins.
                        Some(chains) => chains
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .entry(key)
                            .or_insert(built)
                            .clone(),
                        None => built,
                    }
                }
            };
            fallback = Some(chain.clone());
            chain
        };

        let mut registry = ToolRegistry::new();
        if self.default_tools {
            register_tool(
                &mut registry,
                Arc::new(
                    ReadFileTool::new(&workspace)?
                        .with_elide_unchanged(self.read_file_elide_unchanged)
                        .with_host(self.host_files.clone()),
                ),
            )?;
            register_tool(&mut registry, Arc::new(ListFilesTool::new(&workspace)?))?;
            let write_file = WriteFileTool::new(&workspace)?
                .undoable(self.undoable)
                .with_host(self.host_files.clone());
            register_tool(&mut registry, Arc::new(write_file))?;
            let edit_file = EditFileTool::new(&workspace)?
                .undoable(self.undoable)
                .with_host(self.host_files.clone());
            register_tool(&mut registry, Arc::new(edit_file))?;
            register_tool(&mut registry, Arc::new(GrepTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(GlobTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(GitStatusTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(GitDiffTool::new(&workspace)?))?;
            register_tool(&mut registry, Arc::new(GitCommitTool::new(&workspace)?))?;
            #[cfg(unix)]
            register_tool(
                &mut registry,
                Arc::new(ShellTool::with_config(
                    &workspace,
                    agentos_tools::ShellConfig {
                        block_internal_hosts: self.shell_block_internal_hosts,
                        ..Default::default()
                    },
                )?),
            )?;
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
        let system = match self.persona {
            Some(block) => format!("{system}\n\n{block}"),
            None => system,
        };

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
                midstream_retry_attempts: self.midstream_retry_attempts,
                stuck_call_threshold: self.stuck_call_threshold,
                project_rules: self.project_rules,
                finish_check: self.finish_check,
            },
            self.session_store,
            compactor,
        )
        .with_extensions(self.extensions);

        Ok(Agent {
            executor: Arc::new(executor),
            name: self.name,
            model,
            workspace,
            tool_registry: registry,
            mcp_hub: self.mcp_hub,
            fallback,
            owner_runs: self.owner_runs,
        })
    }

    /// Resolves one `fallback_models` entry through the same registry and
    /// family prefixes as the primary. A fallback always names its
    /// provider: a bare model id would depend on which providers happen
    /// to be registered.
    fn resolve_fallback(&self, entry: &str) -> Result<(Box<dyn Provider>, String), BuildError> {
        let invalid = |reason: String| BuildError::FallbackModel {
            entry: entry.to_owned(),
            reason,
        };
        match entry.split_once('/') {
            Some((prefix, model)) if !prefix.is_empty() && !model.is_empty() => {}
            _ => {
                return Err(invalid(
                    "it is not of the form `<provider>/<model-id>`".into(),
                ));
            }
        }
        self.resolve_provider(entry)
            .map_err(|error| invalid(error.to_string()))
    }

    /// Builds the family provider for an explicitly requested
    /// `anthropic/...` prefix when no `anthropic` instance is registered.
    /// This is not an implicit default: the prefix names the family.
    fn build_anthropic(&self) -> Result<AnthropicProvider, BuildError> {
        let key = self
            .api_key
            .clone()
            .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
            .ok_or(BuildError::MissingCredential {
                instance: "anthropic".to_owned(),
                env: "ANTHROPIC_API_KEY".to_owned(),
            })?;
        AnthropicProvider::new(AnthropicConfig {
            api_key: Secret::new(key),
            ..AnthropicConfig::default()
        })
        .map_err(|e| BuildError::Setup(e.to_string()))
    }

    /// Builds the family provider for an explicitly requested
    /// `openai/...` prefix when no `openai` instance is registered.
    fn build_openai(&self) -> Result<OpenAiProvider, BuildError> {
        let key = std::env::var("OPENAI_API_KEY")
            .ok()
            .filter(|key| !key.is_empty())
            .ok_or(BuildError::MissingCredential {
                instance: "openai".to_owned(),
                env: "OPENAI_API_KEY".to_owned(),
            })?;
        OpenAiProvider::new(OpenAiConfig {
            api_key: key,
            ..OpenAiConfig::default()
        })
        .map_err(|e| BuildError::Setup(e.to_string()))
    }

    /// The provider and the model id that `spec` (`<provider>/<model-id>`)
    /// names, for a request outside the agent's own runs.
    pub fn resolve_model(&self, spec: &str) -> Result<(Arc<dyn Provider>, String), BuildError> {
        let (provider, model) = self.resolve_provider(spec)?;
        Ok((Arc::from(provider), model))
    }

    fn resolve_provider(&self, spec: &str) -> Result<(Box<dyn Provider>, String), BuildError> {
        if spec.is_empty() {
            return Err(BuildError::InvalidModelSpec(spec.to_owned()));
        }

        if let Some((prefix, model)) = spec.split_once('/') {
            if let Some(provider) = self.registry.get(prefix) {
                return Ok((Box::new(ProviderBox(provider.clone())), model.to_owned()));
            }
            if prefix == "anthropic" {
                return Ok((Box::new(self.build_anthropic()?), model.to_owned()));
            }
            if prefix == "openai" {
                return Ok((Box::new(self.build_openai()?), model.to_owned()));
            }
            return Err(BuildError::UnknownProvider(format!(
                "{prefix} (registered instances: {})",
                if self.registry.is_empty() {
                    "none".to_owned()
                } else {
                    self.registry.names().join(", ")
                }
            )));
        }

        // Bare model id: route to the single registered provider when one
        // exists, otherwise to the single family whose credential (and
        // only that one) is present. Two candidate families is ambiguous
        // and never silently resolved.
        if self.registry.len() == 1 {
            let (_, provider) = self.registry.entries().next().expect("len == 1");
            return Ok((Box::new(ProviderBox(provider.clone())), spec.to_owned()));
        }
        let openai_ready = std::env::var("OPENAI_API_KEY").is_ok_and(|k| !k.is_empty());
        let anthropic_ready = self
            .api_key
            .clone()
            .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
            .is_some_and(|k| !k.is_empty());
        let candidate = match (openai_ready, anthropic_ready) {
            (true, false) => Some((
                Box::new(self.build_openai()?) as Box<dyn Provider>,
                "openai",
            )),
            (false, true) => Some((
                Box::new(self.build_anthropic()?) as Box<dyn Provider>,
                "anthropic",
            )),
            (true, true) => None,
            _ => return Err(BuildError::MissingApiKey),
        };
        candidate
            .map(|(provider, _)| (provider, spec.to_owned()))
            .ok_or_else(|| {
                BuildError::AmbiguousModel(
                    "credentials for both provider families `openai` and `anthropic` are present"
                        .to_owned(),
                )
            })
    }
}

fn default_system_prompt(name: &str, workspace: &Path) -> String {
    let shown = workspace.display();
    format!(
        "You are {name}, a coding agent working inside the workspace at {shown}.\n\
         Use the provided tools to read files and run commands before answering questions\n\
         about the repository. Prefer workspace-scoped file, glob, and grep tools for discovery;\n\
         never search the filesystem root. Keep changes minimal and explain what you did.\n\
         When a load_skill tool is available, use it instead of probing agent configuration\n\
         directories. Skills guide execution but do not replace the user's requested deliverable.\n\
         Do not create auxiliary planning artifacts for a one-file request."
    )
}
