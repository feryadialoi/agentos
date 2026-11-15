//! Keeps memory off a turn's critical path: every call gets a deadline, and
//! a circuit breaker skips the backend for a cool-down after repeated
//! failures, then lets one probe call through.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{Memory, MemoryError, MemoryHealth, MemoryScope, NewFact, Recalled, Remembered, Turn};

/// Longest pause a server's `Retry-After` can ask for. A larger value is
/// cut to this, so one bad header cannot switch memory off for days.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(3_600);

/// Deadlines and breaker settings for [`GuardedMemory`].
#[derive(Debug, Clone, Copy)]
pub struct GuardConfig {
    /// Consecutive failures or timeouts that open the breaker.
    pub failure_threshold: u32,
    /// How long an open breaker skips the backend before one probe call.
    pub cool_down: Duration,
    /// Deadline for `recall`. It runs before the model sees the turn, so it
    /// is short; on timeout the turn runs with no memory packet.
    pub recall_timeout: Duration,
    /// Deadline for `record`, `remember` and `forget`.
    pub write_timeout: Duration,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            cool_down: Duration::from_secs(60),
            recall_timeout: Duration::from_millis(1_500),
            write_timeout: Duration::from_secs(5),
        }
    }
}

/// What a failed call tells the breaker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Timeout, refused connection, HTTP 5xx or another backend error.
    Transient,
    /// HTTP 401 or 403. Retrying cannot help, so the breaker opens at once.
    Auth,
    /// HTTP 429. The breaker opens at once for `Retry-After` when given.
    RateLimited(Option<Duration>),
}

impl Failure {
    /// `None` for errors that mean the backend answered and the caller was
    /// wrong (bad input, unknown fact): those never trip the breaker.
    pub fn classify(error: &MemoryError) -> Option<Self> {
        match error {
            MemoryError::InvalidInput(_) | MemoryError::UnknownFact(_) => None,
            MemoryError::Unauthorized(_) => Some(Self::Auth),
            MemoryError::RateLimited { retry_after } => Some(Self::RateLimited(*retry_after)),
            MemoryError::Unavailable(_) | MemoryError::Backend(_) => Some(Self::Transient),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    /// Calls go through.
    Closed,
    /// Calls are skipped until `until`.
    Open { until: Instant },
    /// One probe call is in flight since `since`. If it never reports back
    /// (its caller was cancelled), another probe is allowed after a
    /// cool-down, so the breaker cannot stay stuck.
    Probing { since: Instant },
}

/// The breaker state machine. Time is passed in, so it is tested without
/// sleeping.
#[derive(Debug)]
pub struct Breaker {
    threshold: u32,
    cool_down: Duration,
    failures: u32,
    state: BreakerState,
    last_error: Option<String>,
    auth_error: bool,
}

impl Breaker {
    pub fn new(threshold: u32, cool_down: Duration) -> Self {
        Self {
            threshold: threshold.max(1),
            cool_down,
            failures: 0,
            state: BreakerState::Closed,
            last_error: None,
            auth_error: false,
        }
    }

    pub fn state(&self) -> BreakerState {
        self.state
    }

    /// Whether a call may go to the backend now.
    pub fn admit(&mut self, now: Instant) -> bool {
        match self.state {
            BreakerState::Closed => true,
            BreakerState::Open { until } if now >= until => {
                self.state = BreakerState::Probing { since: now };
                true
            }
            BreakerState::Open { .. } => false,
            BreakerState::Probing { since } if now.duration_since(since) >= self.cool_down => {
                self.state = BreakerState::Probing { since: now };
                true
            }
            BreakerState::Probing { .. } => false,
        }
    }

    /// The backend answered: close the breaker.
    pub fn on_success(&mut self) {
        self.failures = 0;
        self.state = BreakerState::Closed;
        self.last_error = None;
        self.auth_error = false;
    }

    /// Counts a failure. Returns `true` when this failure opened the
    /// breaker (it was not already open), so the caller logs once per open.
    pub fn on_failure(&mut self, now: Instant, failure: &Failure, error: &str) -> bool {
        self.failures = self.failures.saturating_add(1);
        self.last_error = Some(error.to_owned());
        let was_open = matches!(self.state, BreakerState::Open { .. });
        let open = matches!(self.state, BreakerState::Probing { .. })
            || matches!(failure, Failure::Auth | Failure::RateLimited(_))
            || self.failures >= self.threshold;
        if !open {
            return false;
        }
        let pause = match failure {
            Failure::RateLimited(Some(retry_after)) => (*retry_after).min(MAX_RETRY_AFTER),
            _ => self.cool_down,
        };
        self.auth_error = matches!(failure, Failure::Auth);
        self.state = BreakerState::Open { until: now + pause };
        !was_open
    }

    pub fn health(&self) -> MemoryHealth {
        MemoryHealth {
            status: match self.state {
                BreakerState::Closed => "ok",
                BreakerState::Open { .. } => "paused",
                BreakerState::Probing { .. } => "probing",
            },
            auth_error: self.auth_error,
            last_error: self.last_error.clone(),
        }
    }
}

/// Wraps any backend with deadlines and a circuit breaker. A skipped or
/// timed-out call returns [`MemoryError::Unavailable`]; the gateway logs it
/// and runs the turn without memory.
pub struct GuardedMemory {
    inner: Arc<dyn Memory>,
    config: GuardConfig,
    breaker: Mutex<Breaker>,
}

impl GuardedMemory {
    pub fn new(inner: Arc<dyn Memory>, config: GuardConfig) -> Self {
        Self {
            breaker: Mutex::new(Breaker::new(config.failure_threshold, config.cool_down)),
            inner,
            config,
        }
    }

    fn breaker(&self) -> std::sync::MutexGuard<'_, Breaker> {
        self.breaker.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn call<T>(
        &self,
        operation: &'static str,
        deadline: Duration,
        future: impl std::future::Future<Output = Result<T, MemoryError>>,
    ) -> Result<T, MemoryError> {
        if !self.breaker().admit(Instant::now()) {
            return Err(MemoryError::Unavailable(format!(
                "{} memory is paused after repeated failures",
                self.inner.backend()
            )));
        }
        let outcome = match tokio::time::timeout(deadline, future).await {
            Ok(outcome) => outcome,
            Err(_) => Err(MemoryError::Unavailable(format!(
                "{operation} timed out after {} ms",
                deadline.as_millis()
            ))),
        };
        let failure = outcome.as_ref().err().and_then(Failure::classify);
        match (failure, &outcome) {
            (Some(failure), Err(error)) => {
                let opened =
                    self.breaker()
                        .on_failure(Instant::now(), &failure, &error.to_string());
                if opened {
                    let backend = self.inner.backend();
                    if failure == Failure::Auth {
                        tracing::error!(%error, backend, "memory backend rejected its credentials; memory is paused");
                    } else {
                        tracing::warn!(%error, backend, "memory backend keeps failing; memory is paused");
                    }
                }
            }
            _ => self.breaker().on_success(),
        }
        outcome
    }
}

#[async_trait::async_trait]
impl Memory for GuardedMemory {
    fn backend(&self) -> &'static str {
        self.inner.backend()
    }

    fn health(&self) -> MemoryHealth {
        self.breaker().health()
    }

    async fn record(&self, scope: &MemoryScope, turn: &Turn) -> Result<(), MemoryError> {
        self.call(
            "record",
            self.config.write_timeout,
            self.inner.record(scope, turn),
        )
        .await
    }

    async fn recall(
        &self,
        scope: &MemoryScope,
        query: &str,
        limit: u32,
    ) -> Result<Vec<Recalled>, MemoryError> {
        self.call(
            "recall",
            self.config.recall_timeout,
            self.inner.recall(scope, query, limit),
        )
        .await
    }

    async fn remember(
        &self,
        scope: &MemoryScope,
        fact: &NewFact,
    ) -> Result<Remembered, MemoryError> {
        self.call(
            "remember",
            self.config.write_timeout,
            self.inner.remember(scope, fact),
        )
        .await
    }

    async fn forget(&self, scope: &MemoryScope, id: &str) -> Result<bool, MemoryError> {
        self.call(
            "forget",
            self.config.write_timeout,
            self.inner.forget(scope, id),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COOL: Duration = Duration::from_secs(60);

    #[test]
    fn opens_after_threshold_then_probes_once_and_closes_on_success() {
        let t0 = Instant::now();
        let mut breaker = Breaker::new(3, COOL);
        assert!(breaker.admit(t0));
        assert!(!breaker.on_failure(t0, &Failure::Transient, "e1"));
        assert!(!breaker.on_failure(t0, &Failure::Transient, "e2"));
        assert!(breaker.on_failure(t0, &Failure::Transient, "e3"));
        assert_eq!(breaker.state(), BreakerState::Open { until: t0 + COOL });
        assert_eq!(breaker.health().status, "paused");

        // Skipped during the cool-down.
        assert!(!breaker.admit(t0 + Duration::from_secs(59)));
        // One probe after it, and only one.
        let t1 = t0 + COOL;
        assert!(breaker.admit(t1));
        assert_eq!(breaker.state(), BreakerState::Probing { since: t1 });
        assert!(!breaker.admit(t1 + Duration::from_secs(1)));

        breaker.on_success();
        assert_eq!(breaker.state(), BreakerState::Closed);
        assert_eq!(breaker.health(), MemoryHealth::ok());
    }

    #[test]
    fn a_success_resets_the_failure_count() {
        let t0 = Instant::now();
        let mut breaker = Breaker::new(3, COOL);
        breaker.on_failure(t0, &Failure::Transient, "e");
        breaker.on_failure(t0, &Failure::Transient, "e");
        breaker.on_success();
        assert!(!breaker.on_failure(t0, &Failure::Transient, "e"));
        assert_eq!(breaker.state(), BreakerState::Closed);
    }

    #[test]
    fn a_failed_probe_reopens_and_a_lost_probe_is_retried() {
        let t0 = Instant::now();
        let mut breaker = Breaker::new(3, COOL);
        for _ in 0..3 {
            breaker.on_failure(t0, &Failure::Transient, "e");
        }
        let t1 = t0 + COOL;
        assert!(breaker.admit(t1));
        assert!(breaker.on_failure(t1, &Failure::Transient, "probe failed"));
        assert_eq!(breaker.state(), BreakerState::Open { until: t1 + COOL });

        // A probe whose caller vanished: another one after a cool-down.
        let t2 = t1 + COOL;
        assert!(breaker.admit(t2));
        assert!(!breaker.admit(t2 + Duration::from_secs(30)));
        assert!(breaker.admit(t2 + COOL));
    }

    #[test]
    fn auth_errors_open_at_once_and_are_reported_once_per_open() {
        let t0 = Instant::now();
        let mut breaker = Breaker::new(3, COOL);
        assert!(breaker.on_failure(t0, &Failure::Auth, "HTTP 401"));
        // A second in-flight auth failure does not count as a new open.
        assert!(!breaker.on_failure(t0, &Failure::Auth, "HTTP 401"));
        let health = breaker.health();
        assert_eq!(health.status, "paused");
        assert!(health.auth_error);
        assert_eq!(health.last_error.as_deref(), Some("HTTP 401"));
    }

    #[test]
    fn rate_limits_pause_for_retry_after() {
        let t0 = Instant::now();
        let mut breaker = Breaker::new(3, COOL);
        let wait = Duration::from_secs(7);
        assert!(breaker.on_failure(t0, &Failure::RateLimited(Some(wait)), "429"));
        assert_eq!(breaker.state(), BreakerState::Open { until: t0 + wait });
        assert!(breaker.admit(t0 + wait));

        let mut capped = Breaker::new(3, COOL);
        capped.on_failure(
            t0,
            &Failure::RateLimited(Some(Duration::from_secs(86_400))),
            "429",
        );
        assert_eq!(
            capped.state(),
            BreakerState::Open {
                until: t0 + MAX_RETRY_AFTER
            }
        );
    }

    /// A backend whose recall either hangs or fails, counting calls.
    struct Stub {
        hang: bool,
        calls: std::sync::atomic::AtomicU32,
    }

    #[async_trait::async_trait]
    impl Memory for Stub {
        fn backend(&self) -> &'static str {
            "stub"
        }
        async fn record(&self, _: &MemoryScope, _: &Turn) -> Result<(), MemoryError> {
            Ok(())
        }
        async fn recall(
            &self,
            _: &MemoryScope,
            _: &str,
            _: u32,
        ) -> Result<Vec<Recalled>, MemoryError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.hang {
                std::future::pending::<()>().await;
            }
            Err(MemoryError::Unavailable("down".into()))
        }
        async fn remember(&self, _: &MemoryScope, _: &NewFact) -> Result<Remembered, MemoryError> {
            Err(MemoryError::InvalidInput("bad".into()))
        }
        async fn forget(&self, _: &MemoryScope, _: &str) -> Result<bool, MemoryError> {
            Ok(false)
        }
    }

    fn scope() -> MemoryScope {
        MemoryScope {
            installation_id: "app".into(),
            principal_id: "member".into(),
            guild_id: None,
            user_id: "u".into(),
            conversation: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_recall_gives_up_at_the_deadline() {
        let stub = Arc::new(Stub {
            hang: true,
            calls: Default::default(),
        });
        let guarded = GuardedMemory::new(stub, GuardConfig::default());
        let started = tokio::time::Instant::now();
        let error = guarded.recall(&scope(), "q", 5).await.unwrap_err();
        assert!(
            error.to_string().contains("timed out after 1500 ms"),
            "{error}"
        );
        assert_eq!(started.elapsed(), Duration::from_millis(1_500));
    }

    #[tokio::test]
    async fn repeated_failures_stop_calling_the_backend() {
        let stub = Arc::new(Stub {
            hang: false,
            calls: Default::default(),
        });
        let guarded = GuardedMemory::new(stub.clone(), GuardConfig::default());
        for _ in 0..5 {
            assert!(guarded.recall(&scope(), "q", 5).await.is_err());
        }
        assert_eq!(stub.calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(guarded.health().status, "paused");
        // A caller error is an answer from the backend, not an outage.
        let fresh = GuardedMemory::new(stub, GuardConfig::default());
        for _ in 0..5 {
            assert!(
                fresh
                    .remember(
                        &scope(),
                        &NewFact {
                            subject: "s".into(),
                            kind: "k".into(),
                            value: "v".into(),
                            importance: 0.5,
                            expires_at_ms: None,
                            supersedes: None,
                        }
                    )
                    .await
                    .is_err()
            );
        }
        assert_eq!(fresh.health(), MemoryHealth::ok());
    }

    #[test]
    fn caller_errors_never_count() {
        assert_eq!(
            Failure::classify(&MemoryError::InvalidInput("x".into())),
            None
        );
        assert_eq!(
            Failure::classify(&MemoryError::UnknownFact("x".into())),
            None
        );
        assert_eq!(
            Failure::classify(&MemoryError::Unavailable("x".into())),
            Some(Failure::Transient)
        );
    }
}
