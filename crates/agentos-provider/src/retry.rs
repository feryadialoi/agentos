//! Retry policy applied at stream establishment.
//!
//! Mechanism/mechanism separation: [`RetryingProvider`] wraps any
//! [`Provider`] and retries only failures that occur before any stream
//! content is received (connection errors, rate limits, overload).
//! Mid-stream failures are surfaced to the agent loop, which can re-invoke
//! the model in a new turn.

use std::time::Duration;

use async_trait::async_trait;
use tracing::warn;

use agentos_core::ids::RunId;
use agentos_core::model::{ModelRequest, RequestOrigin};
use agentos_core::provider::{ModelStream, Provider, ProviderError};

/// Bounded retry configuration with exponential backoff and jitter.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Total attempts (including the first). `1` disables retries.
    pub max_attempts: u32,
    /// Delay before the second attempt.
    pub initial_delay: Duration,
    /// Upper bound on any single delay.
    pub max_delay: Duration,
    /// Relative jitter applied to computed delays (0..1).
    pub jitter: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            initial_delay: Duration::from_millis(500),
            // Computed backoff stays under 8 s at 5 attempts; this cap is
            // what a provider's `Retry-After` is clamped to.
            max_delay: Duration::from_secs(60),
            jitter: 0.2,
        }
    }
}

/// A [`Provider`] wrapper that retries transient establishment failures.
pub struct RetryingProvider {
    inner: Box<dyn Provider>,
    policy: RetryPolicy,
}

impl RetryingProvider {
    pub fn new(inner: Box<dyn Provider>, policy: RetryPolicy) -> Self {
        Self { inner, policy }
    }
}

#[async_trait]
impl Provider for RetryingProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn capabilities(&self) -> agentos_core::provider::Capabilities {
        self.inner.capabilities()
    }

    fn validate_model(&self, model: &str) -> Result<(), agentos_core::provider::ProviderError> {
        self.inner.validate_model(model)
    }

    async fn list_models(&self) -> Result<Vec<String>, agentos_core::provider::ProviderError> {
        self.inner.list_models().await
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.complete_stream_for(request, RequestOrigin::default())
            .await
    }

    fn serves(&self, origin: &RequestOrigin) -> bool {
        self.inner.serves(origin)
    }

    fn run_finished(&self, run: RunId) {
        self.inner.run_finished(run);
    }

    async fn complete_stream_for(
        &self,
        request: ModelRequest,
        origin: RequestOrigin,
    ) -> Result<ModelStream, ProviderError> {
        let mut attempt: u32 = 1;
        let mut delay = self.policy.initial_delay;

        loop {
            match self
                .inner
                .complete_stream_for(request.clone(), origin)
                .await
            {
                Ok(stream) => return Ok(stream),
                Err(err) if err.is_retryable() => {
                    if attempt >= self.policy.max_attempts {
                        return Err(err);
                    }
                    let wait = match &err {
                        ProviderError::RateLimited {
                            retry_after: Some(after),
                        } => *after,
                        _ => {
                            let jitter_span = (delay.as_secs_f64() * self.policy.jitter).max(0.0);
                            let jittered = delay.as_secs_f64() + rand_jitter(jitter_span);
                            Duration::from_secs_f64(jittered)
                        }
                    };
                    warn!(
                        provider = self.inner.name(),
                        attempt,
                        wait_ms = wait.as_millis() as u64,
                        error = %err,
                        "retrying model request"
                    );
                    tokio::time::sleep(wait.min(self.policy.max_delay)).await;
                    attempt += 1;
                    delay = delay
                        .checked_mul(2)
                        .unwrap_or(self.policy.max_delay)
                        .min(self.policy.max_delay);
                }
                Err(err) => return Err(err),
            }
        }
    }
}

/// Cheap pseudo-random jitter, avoiding a rand dependency for this single
/// purpose. Not cryptographic; jitter only needs to decorrelate clients.
fn rand_jitter(span_secs: f64) -> f64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let frac = (now.subsec_nanos() as f64) / 1_000_000_000.0;
    frac * span_secs
}
