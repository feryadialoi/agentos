//! Ordered model fallback: which errors move on to the next model, the
//! streaming boundary, and the cool-down (driven by an injected clock).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use proptest::prelude::*;

use agentos_core::message::{ContentBlock, Message};
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, StopReason};
use agentos_core::provider::{ModelStream, Provider, ProviderError};

use agentos_provider::fallback::{Clock, FallbackProvider, FallbackTarget};
use agentos_provider::retry::{RetryPolicy, RetryingProvider};

const COOLDOWN: Duration = Duration::from_secs(300);
const RETRY_LIMIT: u32 = 3;

/// One scripted answer to a `complete_stream` call.
#[derive(Clone)]
enum Step {
    /// Establishment fails.
    Fail(ProviderError),
    /// A complete text response.
    Text(&'static str),
    /// A raw stream, replayed as given.
    Stream(Vec<Result<ProviderEvent, ProviderError>>),
}

/// Replays `steps` in order, then `rest` forever. Counts calls and keeps
/// the model id of each request.
struct Scripted {
    steps: Mutex<VecDeque<Step>>,
    rest: Step,
    calls: AtomicUsize,
    models: Mutex<Vec<String>>,
    /// When set, a call waits here before it answers.
    gate: Option<Arc<tokio::sync::Notify>>,
}

impl Scripted {
    fn new(steps: Vec<Step>, rest: Step) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            rest,
            calls: AtomicUsize::new(0),
            models: Mutex::new(Vec::new()),
            gate: None,
        })
    }

    fn always(step: Step) -> Arc<Self> {
        Self::new(Vec::new(), step)
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

fn completed(text: &str) -> Result<ProviderEvent, ProviderError> {
    Ok(ProviderEvent::Completed(Box::new(ModelResponse {
        content: vec![ContentBlock::Text { text: text.into() }],
        stop_reason: StopReason::EndTurn,
        usage: Default::default(),
    })))
}

struct Shared(Arc<Scripted>);

#[async_trait]
impl Provider for Shared {
    fn name(&self) -> &str {
        "scripted"
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        self.0.models.lock().unwrap().push(request.model);
        if let Some(gate) = &self.0.gate {
            gate.notified().await;
        }
        let step = self.0.steps.lock().unwrap().pop_front();
        match step.unwrap_or_else(|| self.0.rest.clone()) {
            Step::Fail(error) => Err(error),
            Step::Text(text) => Ok(Box::pin(futures::stream::iter([
                Ok(ProviderEvent::TextDelta { text: text.into() }),
                completed(text),
            ]))),
            Step::Stream(items) => Ok(Box::pin(futures::stream::iter(items))),
        }
    }
}

/// A clock the test moves by hand.
struct ManualClock {
    base: Instant,
    offset: Mutex<Duration>,
}

impl ManualClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            base: Instant::now(),
            offset: Mutex::new(Duration::ZERO),
        })
    }

    fn advance(&self, by: Duration) {
        *self.offset.lock().unwrap() += by;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.base + *self.offset.lock().unwrap()
    }
}

fn retry_policy() -> RetryPolicy {
    RetryPolicy {
        max_attempts: RETRY_LIMIT,
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(2),
        jitter: 0.0,
    }
}

/// A chain of `provider-N/model-N` targets, each behind the retry policy.
fn chain(scripts: &[Arc<Scripted>], clock: Arc<ManualClock>) -> FallbackProvider {
    let targets = scripts
        .iter()
        .enumerate()
        .map(|(index, script)| FallbackTarget {
            spec: format!("provider-{index}/model-{index}"),
            model: format!("model-{index}"),
            provider: Box::new(RetryingProvider::new(
                Box::new(Shared(script.clone())),
                retry_policy(),
            )),
        })
        .collect();
    FallbackProvider::with_clock(targets, COOLDOWN, clock)
}

fn request() -> ModelRequest {
    ModelRequest {
        model: "model-0".into(),
        system: None,
        messages: vec![Message::user_text("hello")],
        tools: vec![],
        max_output_tokens: 64,
        temperature: None,
        effort: None,
    }
}

async fn collect(stream: ModelStream) -> Vec<Result<ProviderEvent, ProviderError>> {
    stream.collect().await
}

/// Text of the terminal event, when the stream completed.
fn answer(items: &[Result<ProviderEvent, ProviderError>]) -> Option<String> {
    items.iter().find_map(|item| match item {
        Ok(ProviderEvent::Completed(response)) => Some(response.text()),
        _ => None,
    })
}

fn text_deltas(items: &[Result<ProviderEvent, ProviderError>]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            Ok(ProviderEvent::TextDelta { text }) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn network(text: &str) -> ProviderError {
    ProviderError::Network(text.into())
}

#[tokio::test(start_paused = true)]
async fn each_eligible_error_class_moves_on_to_the_fallback() {
    // (error, class, calls the retry policy spends on the primary)
    let cases: Vec<(ProviderError, &str, usize)> = vec![
        (
            network("error sending request: connection refused"),
            "network",
            RETRY_LIMIT as usize,
        ),
        (
            network("no response headers within 120s"),
            "network",
            RETRY_LIMIT as usize,
        ),
        (
            network("server error 503: unavailable"),
            "network",
            RETRY_LIMIT as usize,
        ),
        (
            ProviderError::Overloaded,
            "overloaded",
            RETRY_LIMIT as usize,
        ),
        (
            ProviderError::RateLimited { retry_after: None },
            "rate_limited",
            RETRY_LIMIT as usize,
        ),
        (
            ProviderError::Auth("402 Payment Required".into()),
            "auth",
            1,
        ),
    ];
    for (error, class, primary_calls) in cases {
        let primary = Scripted::always(Step::Fail(error.clone()));
        let fallback = Scripted::always(Step::Text("from the fallback"));
        let provider = chain(&[primary.clone(), fallback.clone()], ManualClock::new());

        let stream = provider.complete_stream(request()).await.expect("answered");
        let items = collect(stream).await;

        match &items[0] {
            Ok(ProviderEvent::FallbackModel {
                primary,
                model,
                error_class,
            }) => {
                assert_eq!(primary, "provider-0/model-0");
                assert_eq!(model, "provider-1/model-1");
                assert_eq!(error_class, class);
            }
            other => panic!("{error:?}: the fallback notice comes first, got {other:?}"),
        }
        assert_eq!(answer(&items).as_deref(), Some("from the fallback"));
        assert_eq!(primary.calls(), primary_calls, "{error:?}");
        assert_eq!(fallback.calls(), 1);
        assert_eq!(
            *fallback.models.lock().unwrap(),
            vec!["model-1".to_owned()],
            "the fallback gets its own model id"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_error_another_model_would_not_fix_does_not_fall_back() {
    for error in [
        ProviderError::InvalidRequest("prompt is too long".into()),
        ProviderError::Protocol("unexpected status 418".into()),
    ] {
        let primary = Scripted::always(Step::Fail(error.clone()));
        let fallback = Scripted::always(Step::Text("unused"));
        let provider = chain(&[primary.clone(), fallback.clone()], ManualClock::new());

        let failed = provider
            .complete_stream(request())
            .await
            .err()
            .expect("fails");
        assert_eq!(failed.class(), error.class());
        assert_eq!(primary.calls(), 1);
        assert_eq!(fallback.calls(), 0, "{error:?} must not reach the fallback");
        assert_eq!(provider.status().answering, None);
    }
}

#[tokio::test(start_paused = true)]
async fn when_every_model_fails_the_last_error_is_reported() {
    let primary = Scripted::always(Step::Fail(network("server error 500: down")));
    let second = Scripted::always(Step::Fail(ProviderError::Overloaded));
    let third = Scripted::always(Step::Fail(ProviderError::Auth("key expired".into())));
    let provider = chain(
        &[primary.clone(), second.clone(), third.clone()],
        ManualClock::new(),
    );

    let failed = provider
        .complete_stream(request())
        .await
        .err()
        .expect("fails");
    assert!(
        matches!(&failed, ProviderError::Auth(text) if text == "key expired"),
        "{failed:?}"
    );
    assert_eq!(primary.calls(), RETRY_LIMIT as usize);
    assert_eq!(second.calls(), RETRY_LIMIT as usize);
    assert_eq!(third.calls(), 1);
    assert_eq!(
        provider.status().answering,
        None,
        "no fallback answered, so there is nothing to report as answering"
    );
}

#[tokio::test(start_paused = true)]
async fn the_cool_down_skips_the_primary_and_then_probes_it_again() {
    let clock = ManualClock::new();
    // Down for the first turn and for the first probe, then back.
    let down = Step::Fail(ProviderError::Auth("subscription expired".into()));
    let primary = Scripted::new(vec![down.clone(), down], Step::Text("from the primary"));
    let fallback = Scripted::always(Step::Text("from the fallback"));
    let provider = chain(&[primary.clone(), fallback.clone()], clock.clone());

    async fn turn(provider: &FallbackProvider) -> Vec<Result<ProviderEvent, ProviderError>> {
        collect(provider.complete_stream(request()).await.expect("answered")).await
    }

    assert_eq!(
        answer(&turn(&provider).await).as_deref(),
        Some("from the fallback")
    );
    assert_eq!(primary.calls(), 1);
    let status = provider.status();
    assert_eq!(status.answering.as_deref(), Some("provider-1/model-1"));
    assert_eq!(status.error_class.as_deref(), Some("auth"));

    // Inside the window the primary is not called at all.
    clock.advance(COOLDOWN - Duration::from_secs(1));
    let items = turn(&provider).await;
    assert!(matches!(items[0], Ok(ProviderEvent::FallbackModel { .. })));
    assert_eq!(answer(&items).as_deref(), Some("from the fallback"));
    assert_eq!(primary.calls(), 1, "skipped during the cool-down");

    // The window ends: one probe, which fails and starts a new window.
    clock.advance(Duration::from_secs(1));
    assert_eq!(
        answer(&turn(&provider).await).as_deref(),
        Some("from the fallback")
    );
    assert_eq!(primary.calls(), 2, "probed once");
    clock.advance(COOLDOWN - Duration::from_secs(1));
    turn(&provider).await;
    assert_eq!(primary.calls(), 2, "the failed probe started a new window");

    // The next probe succeeds: the primary answers and stays first.
    clock.advance(Duration::from_secs(1));
    let items = turn(&provider).await;
    assert_eq!(answer(&items).as_deref(), Some("from the primary"));
    assert!(
        !items
            .iter()
            .any(|item| matches!(item, Ok(ProviderEvent::FallbackModel { .. }))),
        "no fallback notice when the primary answers"
    );
    assert_eq!(provider.status().answering, None);
    assert_eq!(provider.status().error_class, None);
    let fallback_calls = fallback.calls();
    assert_eq!(
        answer(&turn(&provider).await).as_deref(),
        Some("from the primary")
    );
    assert_eq!(fallback.calls(), fallback_calls);
}

#[tokio::test(start_paused = true)]
async fn only_one_request_probes_a_primary_whose_cool_down_ended() {
    let clock = ManualClock::new();
    let gate = Arc::new(tokio::sync::Notify::new());
    let primary = Arc::new(Scripted {
        steps: Mutex::new(VecDeque::from([Step::Fail(ProviderError::Auth(
            "down".into(),
        ))])),
        rest: Step::Text("from the primary"),
        calls: AtomicUsize::new(0),
        models: Mutex::new(Vec::new()),
        gate: Some(gate.clone()),
    });
    let fallback = Scripted::always(Step::Text("from the fallback"));
    let provider = Arc::new(chain(&[primary.clone(), fallback.clone()], clock.clone()));

    // First turn: the primary fails, the fallback answers.
    gate.notify_one();
    collect(provider.complete_stream(request()).await.expect("answered")).await;
    assert_eq!(primary.calls(), 1);

    clock.advance(COOLDOWN);
    // The probe is held at the gate while a second request arrives.
    let probing = {
        let provider = provider.clone();
        tokio::spawn(async move {
            collect(provider.complete_stream(request()).await.expect("answered")).await
        })
    };
    while primary.calls() < 2 {
        tokio::task::yield_now().await;
    }
    let concurrent = collect(provider.complete_stream(request()).await.expect("answered")).await;
    assert_eq!(answer(&concurrent).as_deref(), Some("from the fallback"));
    assert_eq!(primary.calls(), 2, "the second request did not probe too");

    gate.notify_one();
    let probed = probing.await.expect("probe task");
    assert_eq!(answer(&probed).as_deref(), Some("from the primary"));
}

#[tokio::test(start_paused = true)]
async fn a_failure_after_output_was_forwarded_is_never_a_fallback() {
    let partial = Step::Stream(vec![
        Ok(ProviderEvent::TextDelta {
            text: "The answer is".into(),
        }),
        Err(network("connection reset mid-stream")),
    ]);
    let primary = Scripted::always(partial);
    let fallback = Scripted::always(Step::Text("a second, different answer"));
    let provider = chain(&[primary.clone(), fallback.clone()], ManualClock::new());

    for _ in 0..3 {
        let items = collect(provider.complete_stream(request()).await.expect("stream")).await;
        assert_eq!(text_deltas(&items), vec!["The answer is".to_owned()]);
        assert!(matches!(items.last(), Some(Err(ProviderError::Network(_)))));
        assert_eq!(answer(&items), None);
    }
    assert_eq!(fallback.calls(), 0, "the fallback never produced output");
    assert_eq!(primary.calls(), 3, "the primary stays first");
    assert_eq!(provider.status().answering, None);
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_fails_before_any_output_falls_back_on_the_second_strike() {
    let primary = Scripted::always(Step::Stream(vec![Err(ProviderError::Overloaded)]));
    let fallback = Scripted::always(Step::Text("from the fallback"));
    let provider = chain(&[primary.clone(), fallback.clone()], ManualClock::new());

    // First strike: the error is handed to the caller, whose same-turn
    // retry asks again.
    let items = collect(provider.complete_stream(request()).await.expect("stream")).await;
    assert!(matches!(items[..], [Err(ProviderError::Overloaded)]));
    assert_eq!(fallback.calls(), 0);

    // Second strike: nothing was forwarded, so the fallback takes over.
    let items = collect(provider.complete_stream(request()).await.expect("stream")).await;
    assert!(matches!(
        &items[0],
        Ok(ProviderEvent::FallbackModel { error_class, .. }) if error_class == "overloaded"
    ));
    assert_eq!(text_deltas(&items), vec!["from the fallback".to_owned()]);
    assert_eq!(answer(&items).as_deref(), Some("from the fallback"));
    assert_eq!(primary.calls(), 2);

    // An authentication error has no same-turn retry: it counts at once.
    let primary = Scripted::always(Step::Stream(vec![Err(ProviderError::Auth("no".into()))]));
    let fallback = Scripted::always(Step::Text("from the fallback"));
    let provider = chain(&[primary.clone(), fallback.clone()], ManualClock::new());
    let items = collect(provider.complete_stream(request()).await.expect("stream")).await;
    assert_eq!(answer(&items).as_deref(), Some("from the fallback"));
    assert_eq!(primary.calls(), 1);
}

/// What one establishment attempt of a model does in the property test.
#[derive(Debug, Clone, Copy)]
enum Outcome {
    Answer,
    Retryable,
    Auth,
}

fn outcome() -> impl Strategy<Value = Outcome> {
    prop_oneof![
        Just(Outcome::Answer),
        Just(Outcome::Retryable),
        Just(Outcome::Auth),
    ]
}

/// Whether a model answers within the retry policy, and how many calls
/// that takes.
fn expect_model(script: &[Outcome]) -> (bool, usize) {
    for (attempt, outcome) in script.iter().enumerate() {
        match outcome {
            Outcome::Answer => return (true, attempt + 1),
            Outcome::Auth => return (false, attempt + 1),
            Outcome::Retryable => {}
        }
    }
    (false, script.len())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// A turn succeeds exactly when some model in order answers within
    /// its retry budget; it is answered by the first such model; no model
    /// is called more often than the retry limit; models after the one
    /// that answered are not called.
    #[test]
    fn a_turn_succeeds_iff_some_model_in_order_succeeds(
        scripts in prop::collection::vec(
            prop::collection::vec(outcome(), RETRY_LIMIT as usize),
            1..5,
        ),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("runtime");
        let models: Vec<Arc<Scripted>> = scripts
            .iter()
            .enumerate()
            .map(|(index, script)| {
                let steps = script
                    .iter()
                    .map(|outcome| match outcome {
                        Outcome::Answer => Step::Text(["m0", "m1", "m2", "m3"][index]),
                        Outcome::Retryable => Step::Fail(ProviderError::Overloaded),
                        Outcome::Auth => Step::Fail(ProviderError::Auth("no".into())),
                    })
                    .collect();
                Scripted::new(steps, Step::Fail(ProviderError::Protocol("script ended".into())))
            })
            .collect();
        let provider = chain(&models, ManualClock::new());

        let result = runtime.block_on(async {
            match provider.complete_stream(request()).await {
                Ok(stream) => Ok(collect(stream).await),
                Err(error) => Err(error),
            }
        });

        let expected: Vec<(bool, usize)> = scripts.iter().map(|s| expect_model(s)).collect();
        let winner = expected.iter().position(|(answers, _)| *answers);
        match (&result, winner) {
            (Ok(items), Some(index)) => {
                let text = ["m0", "m1", "m2", "m3"][index];
                prop_assert_eq!(answer(items), Some(text.to_owned()));
                prop_assert_eq!(text_deltas(items), vec![text.to_owned()]);
            }
            (Err(error), None) => prop_assert!(error.is_fallback_eligible()),
            (result, winner) => prop_assert!(
                false,
                "answered={} does not match expected winner {:?}",
                result.is_ok(),
                winner
            ),
        }
        for (index, model) in models.iter().enumerate() {
            prop_assert!(model.calls() <= RETRY_LIMIT as usize);
            let called = match winner {
                Some(winner) if index > winner => 0,
                _ => expected[index].1,
            };
            prop_assert_eq!(model.calls(), called, "calls of model {}", index);
        }
    }
}
