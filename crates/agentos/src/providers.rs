//! Central provider registry: registration, routing, lifecycle.
//!
//! Every agent (SDK or CLI) resolves models through one registry. A
//! registry entry is a *provider instance* with an explicit name; the
//! prefix in `name/model` model specs routes through registered names. No
//! protocol family is privileged: families (`openai`, `anthropic`,
//! `openai-compatible`) differ only in the implementation used to build
//! instances.

use std::collections::BTreeMap;
use std::sync::Arc;

use agentos_core::provider::Provider;

/// Errors raised by registry operations.
#[derive(Debug, Clone, thiserror::Error)]
pub enum RegistryError {
    #[error(
        "provider instance {0:?} is already registered; choose a distinct instance name or remove the duplicate"
    )]
    Duplicate(String),
    #[error("unknown provider prefix {0:?}; registered instances: {1}")]
    UnknownPrefix(String, String),
    #[error(
        "no model was configured and the selection is ambiguous (registered providers: {0}); \
         set an explicit model like `<provider>/<model-id>` — for example with the \
         `--model` CLI flag, the `model` config key, ` Agent::builder().model(..)`, \
         or the AGENTOS_MODEL environment variable"
    )]
    AmbiguousModel(String),
    #[error(
        "missing credential for provider instance {instance:?}: set the `{env}` environment \
         variable or declare another credential source in agentos.jsonc"
    )]
    MissingCredential { instance: String, env: String },
}

/// A named set of registered provider instances with routing:
/// `<instance>/<model-id>` and (when unambiguous) bare model ids.
#[derive(Default, Clone)]
pub struct ProviderRegistry {
    providers: BTreeMap<String, Arc<dyn Provider>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// Registers an instance under the name baked into `provider.name()`.
    pub fn register(&mut self, provider: Arc<dyn Provider>) -> Result<(), RegistryError> {
        let name = provider.name().to_owned();
        self.register_named(name, provider)
    }

    /// Registers an instance under an explicit runtime name; equal to
    /// `register` when the implementation does not support renaming.
    pub fn register_named(
        &mut self,
        name: impl Into<String>,
        provider: Arc<dyn Provider>,
    ) -> Result<(), RegistryError> {
        let name = name.into();
        if self.providers.contains_key(&name) {
            return Err(RegistryError::Duplicate(name));
        }
        self.providers.insert(name, provider);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Provider>> {
        self.providers.get(name)
    }

    pub fn names(&self) -> Vec<String> {
        self.providers.keys().cloned().collect()
    }

    pub fn entries(&self) -> impl Iterator<Item = (&String, &Arc<dyn Provider>)> {
        self.providers.iter()
    }

    /// Resolves a `provider/model` spec strictly against registered
    /// instances; family fallbacks are handled by the caller.
    pub fn route(&self, spec: &str) -> Result<(Arc<dyn Provider>, String), RegistryError> {
        let (prefix, model) = spec
            .split_once('/')
            .ok_or_else(|| RegistryError::AmbiguousModel(self.names().join(", ")))?;
        self.get(prefix)
            .map(|provider| (provider.clone(), model.to_owned()))
            .ok_or_else(|| RegistryError::UnknownPrefix(prefix.to_owned(), self.names().join(", ")))
    }
}
