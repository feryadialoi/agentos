use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;

use agentos_core::message::ContentBlock;
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, StopReason};
use agentos_core::provider::{ModelStream, Provider, ProviderError};

use agentos_provider::retry::{RetryPolicy, RetryingProvider};

/// A provider stub that fails with a scripted error N times, then succeeds.
struct FlakyProvider {
    failures: AtomicUsize,
    error_fn: fn() -> ProviderError,
}

impl FlakyProvider {
    fn new(failures: usize, error_fn: fn() -> ProviderError) -> Self {
        Self {
            failures: AtomicUsize::new(failures),
            error_fn,
        }
    }
}

#[async_trait]
impl Provider for FlakyProvider {
    fn name(&self) -> &str {
        "flaky"
    }

    async fn complete_stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
        if self.failures.load(Ordering::SeqCst) > 0 {
            self.failures.fetch_sub(1, Ordering::SeqCst);
            return Err((self.error_fn)());
        }
        let response = ModelResponse {
            content: vec![ContentBlock::Text { text: "ok".into() }],
            stop_reason: StopReason::EndTurn,
            usage: Default::default(),
        };
        Ok(Box::pin(futures::stream::iter([Ok(
            ProviderEvent::Completed(Box::new(response)),
        )])))
    }
}

fn sample_request() -> ModelRequest {
    ModelRequest {
        model: "claude-sonnet-4-5".into(),
        system: None,
        messages: vec![agentos_core::message::Message::user_text("hello")],
        tools: vec![],
        max_output_tokens: 1024,
        temperature: None,
    }
}

#[tokio::test]
async fn retrying_provider_retries_rate_limits_then_succeeds() {
    let inner = FlakyProvider::new(2, || ProviderError::RateLimited {
        retry_after: Some(Duration::from_millis(1)),
    });
    let provider = RetryingProvider::new(Box::new(inner), RetryPolicy::default());
    let mut stream = provider
        .complete_stream(sample_request())
        .await
        .expect("should succeed after retries");
    let mut saw_completed = false;
    while let Some(item) = stream.next().await {
        if matches!(item, Ok(ProviderEvent::Completed(_))) {
            saw_completed = true;
        }
    }
    assert!(saw_completed);
}

#[tokio::test]
async fn retrying_provider_gives_up_after_max_attempts() {
    let inner = FlakyProvider::new(usize::MAX, || ProviderError::RateLimited {
        retry_after: None,
    });
    let policy = RetryPolicy {
        max_attempts: 3,
        initial_delay: Duration::from_millis(1),
        ..RetryPolicy::default()
    };
    let provider = RetryingProvider::new(Box::new(inner), policy);
    let err = match provider.complete_stream(sample_request()).await {
        Err(e) => e,
        Ok(_) => panic!("should exhaust attempts"),
    };
    assert!(matches!(err, ProviderError::RateLimited { .. }));
}

#[tokio::test]
async fn retrying_provider_does_not_retry_invalid_requests() {
    let inner = FlakyProvider::new(usize::MAX, || ProviderError::InvalidRequest("bad".into()));
    let provider = RetryingProvider::new(
        Box::new(inner),
        RetryPolicy {
            initial_delay: Duration::from_millis(1),
            ..RetryPolicy::default()
        },
    );
    let err = match provider.complete_stream(sample_request()).await {
        Err(e) => e,
        Ok(_) => panic!("invalid requests must fail immediately"),
    };
    assert!(matches!(err, ProviderError::InvalidRequest(_)));
}

#[tokio::test]
async fn mock_provider_streams_scripted_turns() {
    let provider = agentos_provider::MockProvider::new(vec![
        agentos_provider::MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        agentos_provider::MockTurn::Text("all done".into()),
    ]);

    let mut stream = provider
        .complete_stream(sample_request())
        .await
        .expect("first turn");
    let first = stream.next().await.expect("tool use event").expect("ok");
    assert!(matches!(first, ProviderEvent::ToolUseStarted { .. }));

    let mut stream = provider
        .complete_stream(sample_request())
        .await
        .expect("second turn");
    let mut completed = None;
    while let Some(item) = stream.next().await {
        if let Ok(ProviderEvent::Completed(response)) = item {
            completed = Some(response);
        }
    }
    let completed = completed.expect("terminal event");
    assert_eq!(completed.stop_reason, StopReason::EndTurn);
    assert_eq!(completed.text(), "all done");
    assert_eq!(provider.request_count(), 2);
}

/// Guard that providers remain object-safe behind `Arc<dyn Provider>`.
#[tokio::test]
async fn providers_are_object_safe() {
    let provider: Arc<dyn Provider> = Arc::new(agentos_provider::MockProvider::default());
    assert_eq!(provider.name(), "mock");
}
