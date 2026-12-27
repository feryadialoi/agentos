//! Production agent factory: builds real [`agentos::Agent`]s from specs.
//!
//! Providers resolve like the facade builder: the `model` spec may carry
//! a registered prefix or resolve via `ANTHROPIC_API_KEY`. Nested runs
//! get a `delegate` tool at their own depth through a runtime handle the
//! parent runtime installs after construction ([`RuntimeCell`] keeps the
//! factory/runtime construction order expressible without cycles).

use std::sync::Arc;

use agentos::Agent;

use crate::MultiAgentError;
use crate::runtime::{AgentFactory, SpawnContext};

/// Hold-space for the runtime a factory belongs to; the factory exists
/// before the runtime which is created with it, so the handle is filled
/// right after construction and used only when children build.
#[derive(Default)]
pub struct RuntimeCell(std::sync::OnceLock<Arc<crate::runtime::MultiAgentRuntime>>);

impl std::fmt::Debug for RuntimeCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RuntimeCell")
    }
}

impl RuntimeCell {
    /// Empty cell.
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the owning runtime (called once by the runtime owner).
    pub fn set(&self, runtime: Arc<crate::runtime::MultiAgentRuntime>) {
        let _ = self.0.set(runtime);
    }
}

/// How the children of a runtime resolve and protect their models: the
/// operator's provider instances, the model a spec without one uses, and
/// the process-wide fallback chains.
#[derive(Clone, Default)]
pub struct ChildModels {
    /// Provider instances model specs `<instance>/<model>` resolve against.
    pub providers: Vec<(String, Arc<dyn agentos_core::provider::Provider>)>,
    /// Model of a spec that names none (the parent's model, in a server).
    pub default_model: Option<String>,
    /// Fallback models, shared with the parent agent: a child whose primary
    /// is the parent's primary uses the parent's chain and its cool-down.
    pub fallback: agentos::ModelFallback,
}

impl std::fmt::Debug for ChildModels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildModels")
            .field("default_model", &self.default_model)
            .field("fallback", &self.fallback)
            .finish_non_exhaustive()
    }
}

/// Builds default-tool agents from specs using the environment's
/// credentials, or the [`ChildModels`] it was given. Children delegate
/// further through depth-carrying `delegate` tools (bounded by the
/// runtime's `max_depth`).
#[derive(Debug, Default)]
pub struct DefaultAgentFactory {
    runtime: RuntimeCell,
    models: ChildModels,
}

impl DefaultAgentFactory {
    /// Factory without a runtime handle yet (nested delegation activates
    /// after the runtime owner calls `RuntimeCell::set`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Factory whose children use the given providers, default model and
    /// fallback chains.
    pub fn with_models(models: ChildModels) -> Self {
        Self {
            runtime: RuntimeCell::default(),
            models,
        }
    }

    /// Installs the owner runtime handle.
    pub fn set_runtime(&self, runtime: Arc<crate::runtime::MultiAgentRuntime>) {
        self.runtime.set(runtime);
    }
}

#[async_trait::async_trait]
impl AgentFactory for DefaultAgentFactory {
    async fn build(&self, ctx: &SpawnContext) -> Result<Agent, MultiAgentError> {
        let mut builder = Agent::builder()
            .name(&ctx.spec.name)
            .workspace(&ctx.workspace)
            .with_default_tools()
            .project_rules(true);

        if let Some(system) = &ctx.spec.system {
            builder = builder.system_prompt(system);
        }
        // Model resolution mirrors the facade: no implicit provider is
        // chosen, but a spec without a model still needs a concrete id —
        // a bare id routes to whatever single provider instance the
        // embedder registered.
        builder = builder.model(
            ctx.spec
                .model
                .clone()
                .or_else(|| self.models.default_model.clone())
                .unwrap_or_else(|| agentos::builder::DEFAULT_MODEL.to_owned()),
        );
        for (name, provider) in &self.models.providers {
            builder = builder.with_named_provider(name, provider.clone());
        }
        // Same fallback models and the same chains as the parent: a
        // cool-down the parent learned is honoured here.
        builder = builder.model_fallback(self.models.fallback.clone());
        if let Some(turns) = ctx.spec.max_turns {
            builder = builder.max_turns(turns);
        }

        // Nested delegation: a level deeper than this run's parent.
        if ctx.depth > 0 {
            if let Some(runtime) = self.runtime.0.get() {
                builder = builder
                    .with_tool(Arc::new(crate::DelegateTool::at_depth(
                        runtime.clone(),
                        ctx.depth,
                    )))
                    .permission("delegate", agentos::policies::Decision::Allow);
            }
        }

        builder
            .build()
            .map_err(|e| MultiAgentError::BuildFailed(ctx.spec.name.clone(), e.to_string()))
    }
}
