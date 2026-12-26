//! Subagents take the fallback models of the process: a child whose primary
//! fails is answered by the fallback, and a cool-down learned by the main
//! agent is honoured by the child because both share one chain.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agentos::{Agent, ModelFallback};
use agentos_core::model::{ModelRequest, ModelResponse, StopReason};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_core::{ContentBlock, ProviderEvent};
use agentos_multi::{
    AgentRegistry, AgentSpec, ChildModels, ChildStatus, MultiAgentRuntime, RuntimeLimits,
};

/// A provider that counts its requests and either fails every one with an
/// authentication error (eligible for fallback, never retried) or answers
/// with a fixed text.
struct Counted {
    name: &'static str,
    answer: Option<&'static str>,
    calls: AtomicUsize,
}

impl Counted {
    fn failing(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            answer: None,
            calls: AtomicUsize::new(0),
        })
    }

    fn answering(name: &'static str, answer: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            answer: Some(answer),
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Provider for Counted {
    fn name(&self) -> &str {
        self.name
    }

    async fn complete_stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let Some(answer) = self.answer else {
            return Err(ProviderError::Auth("the key was revoked".into()));
        };
        let items = vec![
            Ok(ProviderEvent::TextDelta {
                text: answer.into(),
            }),
            Ok(ProviderEvent::Completed(Box::new(ModelResponse {
                content: vec![ContentBlock::Text {
                    text: answer.into(),
                }],
                stop_reason: StopReason::EndTurn,
                usage: agentos_core::Usage::default(),
            }))),
        ];
        Ok(Box::pin(futures::stream::iter(items)))
    }
}

struct Setup {
    primary: Arc<Counted>,
    backup: Arc<Counted>,
    fallback: ModelFallback,
    runtime: Arc<MultiAgentRuntime>,
    workspace: tempfile::TempDir,
}

fn setup(primary: Arc<Counted>) -> Setup {
    let backup = Counted::answering("backup", "from the backup");
    let fallback = ModelFallback::new(
        vec!["backup/model-b".into()],
        std::time::Duration::from_secs(300),
    );
    let mut registry = AgentRegistry::new();
    // No model of its own: it takes the main agent's.
    registry
        .register(AgentSpec::new("researcher"))
        .expect("register");
    let providers: Vec<(String, Arc<dyn Provider>)> = vec![
        ("primary".into(), primary.clone()),
        ("backup".into(), backup.clone()),
    ];
    let (runtime, _) = MultiAgentRuntime::with_default_factory_and_models(
        registry,
        RuntimeLimits::default(),
        ChildModels {
            providers,
            default_model: Some("primary/model-a".into()),
            fallback: fallback.clone(),
        },
    );
    Setup {
        primary,
        backup,
        fallback,
        runtime,
        workspace: tempfile::tempdir().expect("workspace"),
    }
}

fn main_agent(setup: &Setup) -> Agent {
    Agent::builder()
        .workspace(setup.workspace.path())
        .with_named_provider("primary", setup.primary.clone())
        .with_named_provider("backup", setup.backup.clone())
        .model("primary/model-a")
        .model_fallback(setup.fallback.clone())
        .build()
        .expect("main agent")
}

// spec: claude-subscription.R-023
#[tokio::test]
async fn a_subagent_acts_for_the_person_who_delegated() {
    use agentos::{MockProvider, MockTurn};

    for owner in [true, false] {
        let model = Arc::new(MockProvider::new(vec![MockTurn::Text("found it".into())]));
        let mut registry = AgentRegistry::new();
        registry
            .register(AgentSpec::new("researcher"))
            .expect("register");
        let (runtime, _) = MultiAgentRuntime::with_default_factory_and_models(
            registry,
            RuntimeLimits::default(),
            ChildModels {
                providers: vec![("mock".into(), model.clone() as Arc<dyn Provider>)],
                default_model: Some("mock/model".into()),
                fallback: ModelFallback::default(),
            },
        );
        let workspace = tempfile::tempdir().expect("workspace");
        let context = agentos_core::tool::ToolContext {
            workspace: workspace.path().to_path_buf(),
            cancellation: tokio_util::sync::CancellationToken::new(),
            approval: None,
            caller: None,
            owner,
        };
        let input = serde_json::json!({ "agent": "researcher", "task": "look into it" });
        agentos_multi::delegate_tool(runtime, 0)
            .execute(&input, &context)
            .await
            .expect("delegation");
        let asked: Vec<bool> = model.origins().iter().map(|origin| origin.owner).collect();
        assert_eq!(asked, [owner]);
    }
}

async fn delegate(setup: &Setup) -> agentos_multi::ChildOutcome {
    setup
        .runtime
        .delegate(
            "researcher",
            "look into it",
            setup.workspace.path(),
            tokio_util::sync::CancellationToken::new(),
            0,
        )
        .await
        .expect("delegation")
}

#[tokio::test]
async fn a_child_whose_primary_fails_is_answered_by_the_fallback() {
    let setup = setup(Counted::failing("primary"));

    let outcome = delegate(&setup).await;

    assert_eq!(outcome.status, ChildStatus::Completed, "{outcome:?}");
    assert_eq!(outcome.text, "from the backup");
    assert_eq!((setup.primary.calls(), setup.backup.calls()), (1, 1));
}

#[tokio::test]
async fn a_cooldown_the_main_agent_learned_is_honoured_by_the_child() {
    let setup = setup(Counted::failing("primary"));

    // The main agent finds the primary failing and is answered by the
    // backup: the primary is now cooling down.
    let answer = main_agent(&setup).run("hello").await.expect("main run");
    assert_eq!(answer.text, "from the backup");
    assert_eq!((setup.primary.calls(), setup.backup.calls()), (1, 1));

    // The child never asks the primary: it goes to the backup at once.
    let outcome = delegate(&setup).await;
    assert_eq!(outcome.status, ChildStatus::Completed, "{outcome:?}");
    assert_eq!(outcome.text, "from the backup");
    assert_eq!(
        (setup.primary.calls(), setup.backup.calls()),
        (1, 2),
        "the child skipped the failing primary"
    );
    assert_eq!(setup.fallback.chain_count(), 1, "one chain for the primary");
}

/// Without fallback models a child behaves as before: its own failure.
#[tokio::test]
async fn without_fallback_models_a_child_fails_with_its_primary() {
    let primary = Counted::failing("primary");
    let backup = Counted::answering("backup", "unused");
    let mut registry = AgentRegistry::new();
    registry
        .register(AgentSpec::new("researcher"))
        .expect("register");
    let (runtime, _) = MultiAgentRuntime::with_default_factory_and_models(
        registry,
        RuntimeLimits::default(),
        ChildModels {
            providers: vec![
                ("primary".into(), primary.clone() as Arc<dyn Provider>),
                ("backup".into(), backup.clone() as Arc<dyn Provider>),
            ],
            default_model: Some("primary/model-a".into()),
            fallback: ModelFallback::default(),
        },
    );
    let workspace = tempfile::tempdir().expect("workspace");

    let outcome = runtime
        .delegate(
            "researcher",
            "look into it",
            workspace.path(),
            tokio_util::sync::CancellationToken::new(),
            0,
        )
        .await
        .expect("delegation");

    assert_ne!(outcome.status, ChildStatus::Completed, "{outcome:?}");
    assert_eq!(backup.calls(), 0);
}
