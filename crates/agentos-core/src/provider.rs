//! The [`Provider`] abstraction and its error taxonomy.

use std::pin::Pin;

use futures::Stream;

use crate::model::{ModelRequest, ProviderEvent};

/// A stream of provider events. Dropping the stream cancels the underlying
/// model request.
pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ProviderEvent, ProviderError>> + Send>>;

/// Errors raised while invoking or streaming from a model provider.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ProviderError {
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("rate limited by provider")]
    RateLimited {
        /// Server-provided retry hint, when present.
        retry_after: Option<std::time::Duration>,
    },
    #[error("provider overloaded")]
    Overloaded,
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("protocol error: {0}")]
    Protocol(String),
}

impl ProviderError {
    /// Whether re-attempting the request may succeed.
    ///
    /// Transient infrastructure conditions (rate limits, overload, network
    /// failures) are retryable when they occur before any stream content has
    /// been received. Protocol and request errors are not.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            ProviderError::RateLimited { .. }
                | ProviderError::Overloaded
                | ProviderError::Network(_)
        )
    }
}

/// A model provider implementation.
///
/// Implementations must be cancellation-safe: dropping the returned stream
/// must abort the underlying request. Failures that occur before the first
/// stream item (connection, HTTP status) are reported via the returned
/// [`Result`]; mid-stream failures are reported as [`Err`] stream items.
#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    /// Provider identifier, e.g. `anthropic` or `mock`.
    fn name(&self) -> &str;

    /// Starts a streaming completion. The stream always terminates with
    /// [`ProviderEvent::Completed`] on success.
    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError>;
}
