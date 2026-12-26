//! The [`Provider`] abstraction and its error taxonomy.

use std::pin::Pin;

use futures::Stream;

use crate::ids::RunId;
use crate::model::{ModelRequest, ProviderEvent, RequestOrigin};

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
    /// The usage limit of the account's plan is reached. Waiting a few
    /// seconds does not help, so it is not retried; the text says when the
    /// limit resets, when the provider reports it.
    #[error("plan limit reached: {0}")]
    PlanLimit(String),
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

    /// Whether another provider or model could plausibly serve the same
    /// request after this error: every retryable condition (rate limit,
    /// overload, transport, timeout, 5xx) plus authentication and quota
    /// failures, which belong to one account. Request-shape and protocol
    /// errors would fail the same way elsewhere, so they are not eligible.
    pub fn is_fallback_eligible(&self) -> bool {
        self.is_retryable() || matches!(self, ProviderError::Auth(_) | ProviderError::PlanLimit(_))
    }

    /// Stable short name of the error class, for logs and alerts.
    pub fn class(&self) -> &'static str {
        match self {
            ProviderError::Auth(_) => "auth",
            ProviderError::RateLimited { .. } => "rate_limited",
            ProviderError::Overloaded => "overloaded",
            ProviderError::InvalidRequest(_) => "invalid_request",
            ProviderError::Network(_) => "network",
            ProviderError::Protocol(_) => "protocol",
            ProviderError::PlanLimit(_) => "plan_limit",
        }
    }
}

/// Declared capabilities of a provider instance.
///
/// Fields are *declarations* driven by configuration or implementation
/// reality — they route requests and fail fast before unsupported
/// features reach the wire; they are not runtime guarantees. Capabilities
/// marked as assumed (rather than verified) are inferred from the
/// protocol family alone and may still be unsupported by a specific
/// endpoint; the endpoint's own error will surface with context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Capabilities {
    /// Token-by-token streaming of the completion.
    pub streaming: bool,
    /// Single-round tool/function invocation round-trips.
    pub tool_calling: bool,
    /// Models may emit several tool calls in one assistant turn.
    pub parallel_tool_calls: bool,
    /// Constrained/JSON-schema output enforcement.
    pub structured_output: bool,
    /// Extended thinking / reasoning deltas.
    pub reasoning: bool,
    /// Image inputs alongside text.
    pub vision: bool,
    /// Token usage is reported on completion.
    pub usage_reporting: bool,
    /// Endpoint exposes a model inventory endpoint usable for
    /// `validate_model` / CLI discovery.
    pub model_discovery: bool,
    /// Maximum context tokens accepted by the models exposed here.
    pub context_window: Option<u64>,
    /// Whether these capabilities are verified against the default
    /// endpoint of this implementation, or merely assumed from the
    /// protocol family (`false` for third-party compatible gateways).
    pub verified: bool,
}

impl Capabilities {
    /// The capability set implementations deliver over the default
    /// endpoint of their protocol (verified), used for first-party
    /// families.
    pub fn verified_protocol_defaults() -> Self {
        Self {
            streaming: true,
            tool_calling: true,
            parallel_tool_calls: true,
            structured_output: false,
            reasoning: false,
            vision: false,
            usage_reporting: true,
            model_discovery: true,
            context_window: None,
            verified: true,
        }
    }

    /// Conservative assumptions for openai-compatible gateways: the
    /// protocol shape supports tool calling and streaming, but nothing
    /// is verified against a concrete deployment, and model inventories
    /// are not assumed to be enumerable.
    pub fn compatible_gateway_assumptions() -> Self {
        Self {
            streaming: true,
            tool_calling: true,
            parallel_tool_calls: false,
            structured_output: false,
            reasoning: false,
            vision: false,
            usage_reporting: true,
            model_discovery: false,
            context_window: None,
            verified: false,
        }
    }
}

/// A model provider implementation.
///
/// Implementations must be cancellation-safe: dropping the returned stream
/// must abort the underlying request. Failures that occur before the first
/// stream item (connection, HTTP status) are reported via the returned
/// [`Result`]; mid-stream failures are reported as [`Err`] stream items.
///
/// A provider's `name()` is the identity of a *registered instance*
/// (e.g. `openai`, `ollama`, `opencode-go`), not of the protocol family;
/// the protocol is exposed via [`Provider::capabilities`].
#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    /// Registered-instance identifier used in `name/model` model specs.
    fn name(&self) -> &str;

    /// Declared capabilities of this provider instance.
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    /// Confirms a model id is served by this instance where that can be
    /// checked cheaply and locally; used for fail-fast configuration
    /// validation. Returns `Ok(())` when unverifiable without network.
    fn validate_model(&self, model: &str) -> Result<(), ProviderError> {
        let _ = model;
        Ok(())
    }

    /// Model ids served by this instance, when the endpoint supports
    /// discovery; an error otherwise (check `capabilities().model_discovery`).
    async fn list_models(&self) -> Result<Vec<String>, ProviderError> {
        Err(ProviderError::Protocol(
            "model discovery not supported by this provider".into(),
        ))
    }

    /// Starts a streaming completion. The stream always terminates with
    /// [`ProviderEvent::Completed`] on success.
    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError>;

    /// Like [`Provider::complete_stream`], for a request whose run and
    /// requester are known. Providers that keep state per run or serve only
    /// some requesters override it, and wrappers must pass it on; for every
    /// other provider the origin makes no difference.
    async fn complete_stream_for(
        &self,
        request: ModelRequest,
        _origin: RequestOrigin,
    ) -> Result<ModelStream, ProviderError> {
        self.complete_stream(request).await
    }

    /// Whether this provider answers requests of this origin. A fallback
    /// chain leaves out a provider that does not; that is not a failure of
    /// the provider.
    fn serves(&self, _origin: &RequestOrigin) -> bool {
        true
    }

    /// Tells the provider that a run is over, however it ended, so it can
    /// release what it holds for that run. Must return at once.
    fn run_finished(&self, _run: RunId) {}
}
