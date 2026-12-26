//! Ordered model fallback.
//!
//! [`FallbackProvider`] holds the primary model and its fallbacks in
//! order. Each entry is a complete provider (normally wrapped in
//! [`crate::RetryingProvider`]), so a model is left only after its own
//! retry budget is spent, and only for an error another provider could
//! plausibly fix ([`ProviderError::is_fallback_eligible`]).
//!
//! Boundary: a switch happens before any event of the failed attempt has
//! been handed to the caller. That covers a failed establishment and a
//! stream whose first item is an error. Once one event of a response has
//! been forwarded, the stream is passed through untouched and its errors
//! belong to the caller's same-turn retry.
//!
//! A model that failed is skipped for a cool-down, then probed again by
//! one request at a time. The health state lives in memory, behind a
//! mutex that is never held across an await.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use tracing::{info, warn};

use agentos_core::ids::RunId;
use agentos_core::model::{ModelRequest, ProviderEvent, RequestOrigin};
use agentos_core::provider::{Capabilities, ModelStream, Provider, ProviderError};

/// Default time a failed model is skipped before it is probed again.
pub const DEFAULT_FALLBACK_COOLDOWN: Duration = Duration::from_secs(300);

/// Consecutive streams of one model that may fail before their first
/// event and still be left to the caller's same-turn retry. The next such
/// failure moves on to the following model.
const PRE_CONTENT_STRIKES: u32 = 1;

/// Time source of the cool-down, injectable so tests never sleep.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

/// The process monotonic clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// One model of the chain.
pub struct FallbackTarget {
    /// Label used in logs, events and alerts, as `provider/model`.
    pub spec: String,
    /// Model id sent to `provider`.
    pub model: String,
    pub provider: Box<dyn Provider>,
}

/// What the owner alert needs to know about the chain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FallbackStatus {
    /// The configured primary, as `provider/model`.
    pub primary: String,
    /// The fallback that answered last while the primary is failing.
    /// `None` while the primary answers.
    pub answering: Option<String>,
    /// Class of the primary's last failure.
    pub error_class: Option<String>,
    /// Text of the primary's last failure.
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct TargetHealth {
    /// Set while the model is considered failing: it is not tried first
    /// before this instant.
    retry_at: Option<Instant>,
    /// Consecutive streams that failed before their first event.
    strikes: u32,
    /// Class and text of the last failure. Cleared by a success.
    last_failure: Option<(&'static str, String)>,
}

#[derive(Debug, Default)]
struct Health {
    targets: Vec<TargetHealth>,
    /// Index of the fallback that answered last while the primary fails.
    answering: Option<usize>,
}

/// A [`Provider`] that serves each request from the first model of an
/// ordered chain that can answer it.
pub struct FallbackProvider {
    targets: Vec<FallbackTarget>,
    cooldown: Duration,
    clock: Arc<dyn Clock>,
    health: Mutex<Health>,
}

/// Result of one attempt on one model.
enum Attempt {
    /// The model answers: its stream, with the first event put back.
    Answered(ModelStream),
    /// Not a decision of this layer: hand the stream to the caller as is.
    PassThrough(ModelStream),
    /// The model failed before any of its output was forwarded.
    Failed(ProviderError),
}

impl FallbackProvider {
    /// Builds the chain. `targets[0]` is the primary; the rest are tried
    /// in order. Panics when `targets` is empty.
    pub fn new(targets: Vec<FallbackTarget>, cooldown: Duration) -> Self {
        Self::with_clock(targets, cooldown, Arc::new(SystemClock))
    }

    /// Like [`FallbackProvider::new`], with an explicit clock.
    pub fn with_clock(
        targets: Vec<FallbackTarget>,
        cooldown: Duration,
        clock: Arc<dyn Clock>,
    ) -> Self {
        assert!(!targets.is_empty(), "a fallback chain needs a primary");
        let health = Health {
            targets: vec![TargetHealth::default(); targets.len()],
            answering: None,
        };
        Self {
            targets,
            cooldown,
            clock,
            health: Mutex::new(health),
        }
    }

    /// The chain as seen by the owner alert.
    pub fn status(&self) -> FallbackStatus {
        let health = self.lock();
        let failure = health.targets[0].last_failure.clone();
        let answering = match (&failure, health.answering) {
            (Some(_), Some(index)) => Some(self.targets[index].spec.clone()),
            _ => None,
        };
        FallbackStatus {
            primary: self.targets[0].spec.clone(),
            answering,
            error_class: failure.as_ref().map(|(class, _)| (*class).to_owned()),
            last_error: failure.map(|(_, text)| text),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Health> {
        self.health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The order in which this request tries the models: the ones not
    /// cooling down first, then the cooling ones as a last resort, each
    /// group in configured order. A model whose cool-down just ended is
    /// claimed for one probe: its cool-down is pushed forward so
    /// concurrent requests keep skipping it until the probe reports back.
    /// A model whose provider does not serve this requester is left out and
    /// its health is not touched: it did not fail.
    fn plan(&self, origin: &RequestOrigin) -> Vec<usize> {
        let now = self.clock.now();
        let mut health = self.lock();
        let mut ready = Vec::new();
        let mut cooling = Vec::new();
        for (index, target) in health.targets.iter_mut().enumerate() {
            if !self.targets[index].provider.serves(origin) {
                continue;
            }
            match target.retry_at {
                Some(at) if at > now => cooling.push(index),
                Some(_) => {
                    target.retry_at = Some(now + self.cooldown);
                    ready.push(index);
                }
                None => ready.push(index),
            }
        }
        ready.extend(cooling);
        ready
    }

    fn record_success(&self, index: usize) {
        let mut health = self.lock();
        let recovered = health.targets[index].last_failure.is_some();
        health.targets[index] = TargetHealth::default();
        if index == 0 {
            health.answering = None;
        } else if health.targets[0].last_failure.is_some() {
            health.answering = Some(index);
        }
        drop(health);
        if recovered {
            info!(model = %self.targets[index].spec, "model is answering again");
        }
    }

    fn record_failure(&self, index: usize, error: &ProviderError) {
        let retry_at = self.clock.now() + self.cooldown;
        let mut health = self.lock();
        let target = &mut health.targets[index];
        target.retry_at = Some(retry_at);
        target.last_failure = Some((error.class(), error.to_string()));
    }

    /// Counts a stream that failed before its first event and reports
    /// whether the model has used up its strikes.
    fn strike(&self, index: usize) -> bool {
        let mut health = self.lock();
        let target = &mut health.targets[index];
        target.strikes += 1;
        target.strikes > PRE_CONTENT_STRIKES
    }

    /// Class of the primary's last failure, for the fallback notice.
    fn primary_error_class(&self) -> String {
        self.lock().targets[0]
            .last_failure
            .as_ref()
            .map(|(class, _)| (*class).to_owned())
            .unwrap_or_else(|| "unknown".to_owned())
    }

    /// Runs the request on one model and looks at the first stream item,
    /// so a failure is seen before anything is forwarded. `has_next` says
    /// whether another model is left to try.
    async fn attempt(
        &self,
        index: usize,
        request: ModelRequest,
        origin: RequestOrigin,
        has_next: bool,
    ) -> Attempt {
        let provider = &self.targets[index].provider;
        let mut stream = match provider.complete_stream_for(request, origin).await {
            Ok(stream) => stream,
            Err(error) => return Attempt::Failed(error),
        };
        match stream.next().await {
            // An empty stream is the caller's truncation case.
            None => Attempt::PassThrough(Box::pin(futures::stream::empty())),
            Some(Ok(event)) => {
                Attempt::Answered(Box::pin(futures::stream::iter([Ok(event)]).chain(stream)))
            }
            Some(Err(error)) => {
                let put_back = |error: ProviderError| -> ModelStream {
                    Box::pin(futures::stream::iter([Err(error)]).chain(stream))
                };
                if !error.is_fallback_eligible() {
                    return Attempt::PassThrough(put_back(error));
                }
                // A retryable first-item error gets the caller's same-turn
                // retry on this model once. An authentication error is
                // not retried there, so it counts at once.
                let spent = !error.is_retryable() || self.strike(index);
                if !spent {
                    return Attempt::PassThrough(put_back(error));
                }
                if has_next {
                    return Attempt::Failed(error);
                }
                // The last model: nothing to switch to, so the error
                // keeps the shape the caller already handles.
                self.record_failure(index, &error);
                Attempt::PassThrough(put_back(error))
            }
        }
    }
}

#[async_trait]
impl Provider for FallbackProvider {
    fn name(&self) -> &str {
        self.targets[0].provider.name()
    }

    fn capabilities(&self) -> Capabilities {
        self.targets[0].provider.capabilities()
    }

    fn validate_model(&self, model: &str) -> Result<(), ProviderError> {
        self.targets[0].provider.validate_model(model)
    }

    async fn list_models(&self) -> Result<Vec<String>, ProviderError> {
        self.targets[0].provider.list_models().await
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.complete_stream_for(request, RequestOrigin::default())
            .await
    }

    fn serves(&self, origin: &RequestOrigin) -> bool {
        self.targets
            .iter()
            .any(|target| target.provider.serves(origin))
    }

    fn run_finished(&self, run: RunId) {
        for target in &self.targets {
            target.provider.run_finished(run);
        }
    }

    async fn complete_stream_for(
        &self,
        request: ModelRequest,
        origin: RequestOrigin,
    ) -> Result<ModelStream, ProviderError> {
        let order = self.plan(&origin);
        if order.is_empty() {
            // Nobody in the chain serves this requester: the primary says
            // why, and stays healthy.
            let mut request = request;
            request.model.clone_from(&self.targets[0].model);
            return self.targets[0]
                .provider
                .complete_stream_for(request, origin)
                .await;
        }
        let mut last_error = None;
        for (position, &index) in order.iter().enumerate() {
            let target = &self.targets[index];
            let mut attempt_request = request.clone();
            attempt_request.model.clone_from(&target.model);
            let next = order.get(position + 1).copied();
            match self
                .attempt(index, attempt_request, origin, next.is_some())
                .await
            {
                Attempt::Answered(stream) => {
                    self.record_success(index);
                    if index == 0 {
                        return Ok(stream);
                    }
                    let notice = ProviderEvent::FallbackModel {
                        primary: self.targets[0].spec.clone(),
                        model: target.spec.clone(),
                        error_class: if self.targets[0].provider.serves(&origin) {
                            self.primary_error_class()
                        } else {
                            "not_served".to_owned()
                        },
                    };
                    return Ok(Box::pin(futures::stream::iter([Ok(notice)]).chain(stream)));
                }
                Attempt::PassThrough(stream) => return Ok(stream),
                Attempt::Failed(error) if !error.is_fallback_eligible() => return Err(error),
                Attempt::Failed(error) => {
                    self.record_failure(index, &error);
                    match next {
                        Some(next) => warn!(
                            from = %target.spec,
                            to = %self.targets[next].spec,
                            error_class = error.class(),
                            error = %error,
                            "model failed; falling back to the next model"
                        ),
                        None => warn!(
                            model = %target.spec,
                            error_class = error.class(),
                            error = %error,
                            "model failed and no fallback is left"
                        ),
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.expect("the chain is never empty"))
    }
}
