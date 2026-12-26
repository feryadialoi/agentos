//! Multi-agent runtime acceptance: delegation limits, structured
//! results, messaging, cancellation and git-worktree isolation.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agentos::Agent;
use agentos::prelude::*;
use agentos::session::SessionStore;
use agentos::session::memory::MemoryStore;
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_core::tool::{ToolContext, ToolError};
use agentos_core::{ContentBlock, ProviderEvent};
use agentos_multi::mailbox::{self, Message};
use agentos_multi::{
    AgentFactory, AgentRegistry, ChildStatus, DelegateTool, MultiAgentError, MultiAgentRuntime,
    ReadInboxTool, RuntimeLimits, SendMessageTool, SpawnContext, delegate_tool,
};

// ------------------------------------------------------- provider doubles

#[derive(Debug, Default)]
struct ProbeState {
    in_flight: AtomicUsize,
    max_seen: AtomicUsize,
}

impl ProbeState {
    fn peak(&self) -> usize {
        self.max_seen.load(Ordering::SeqCst)
    }
}

/// Provider that records peak concurrent model requests, serves a fixed
/// text turn.
#[derive(Debug)]
struct ProbeProvider {
    state: Arc<ProbeState>,
}

#[async_trait::async_trait]
impl Provider for ProbeProvider {
    fn name(&self) -> &str {
        "probe"
    }

    async fn complete_stream(
        &self,
        _r: agentos_core::model::ModelRequest,
    ) -> Result<ModelStream, ProviderError> {
        self.state.in_flight.fetch_add(1, Ordering::SeqCst);
        let current = self.state.in_flight.load(Ordering::SeqCst);
        self.state.max_seen.fetch_max(current, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        self.state.in_flight.fetch_sub(1, Ordering::SeqCst);

        let items = vec![
            Ok(ProviderEvent::TextDelta {
                text: "child ".into(),
            }),
            Ok(ProviderEvent::TextDelta {
                text: "finding".into(),
            }),
            Ok(ProviderEvent::Completed(Box::new(
                agentos_core::model::ModelResponse {
                    content: vec![ContentBlock::Text {
                        text: "child finding".into(),
                    }],
                    stop_reason: agentos_core::model::StopReason::EndTurn,
                    usage: agentos_core::Usage::default(),
                },
            ))),
        ];
        Ok(Box::pin(futures::stream::iter(items)))
    }
}

/// Provider that never answers; cancellation must unblock the waiter.
struct HangingProvider;

#[async_trait::async_trait]
impl Provider for HangingProvider {
    fn name(&self) -> &str {
        "hanging"
    }

    async fn complete_stream(
        &self,
        _r: agentos_core::model::ModelRequest,
    ) -> Result<ModelStream, ProviderError> {
        Ok(Box::pin(futures::stream::pending()))
    }
}

// ---------------------------------------------------------------- factories

fn tool_ctx(workspace: &std::path::Path) -> ToolContext {
    ToolContext {
        workspace: workspace.to_path_buf(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        approval: None,
        caller: None,
        owner: false,
    }
}

/// Concurrency-probing factory: every child shares one probe state.
struct ProbeFactory {
    state: Arc<ProbeState>,
}

#[async_trait::async_trait]
impl AgentFactory for ProbeFactory {
    async fn build(&self, ctx: &SpawnContext) -> Result<Agent, MultiAgentError> {
        Agent::builder()
            .name(&ctx.spec.name)
            .workspace(&ctx.workspace)
            .with_provider(Arc::new(ProbeProvider {
                state: self.state.clone(),
            }))
            .model("probe/heavy")
            .build()
            .map_err(|e| MultiAgentError::BuildFailed(ctx.spec.name.clone(), e.to_string()))
    }
}

/// Factory with per-identity mock replies.
struct ReplyFactory {
    replies: Arc<HashMap<String, String>>,
}

#[async_trait::async_trait]
impl AgentFactory for ReplyFactory {
    async fn build(&self, ctx: &SpawnContext) -> Result<Agent, MultiAgentError> {
        let text = self
            .replies
            .get(&ctx.spec.name)
            .cloned()
            .unwrap_or_else(|| format!("{} has nothing to say", ctx.spec.name));
        Agent::builder()
            .name(&ctx.spec.name)
            .workspace(&ctx.workspace)
            .with_mock_provider(vec![agentos_provider::MockTurn::Text(text)])
            .model("mock/text")
            .build()
            .map_err(|e| MultiAgentError::BuildFailed(ctx.spec.name.clone(), e.to_string()))
    }
}

/// Messaging factory: forwards seeded inbox mail onto the outbox, and
/// gives the child both inbox and outbox tools plus durable persistence.
struct MessagingFactory {
    store: Arc<MemoryStore>,
}

#[async_trait::async_trait]
impl AgentFactory for MessagingFactory {
    async fn build(&self, ctx: &SpawnContext) -> Result<Agent, MultiAgentError> {
        for message in ctx.mailbox.seeded() {
            ctx.mailbox
                .outbox()
                .send(message.clone())
                .map_err(|e| MultiAgentError::Workspace(e.to_string()))?;
        }
        let receiver = ctx
            .mailbox
            .take_inbound_receiver()
            .ok_or_else(|| MultiAgentError::Workspace("inbox receiver already taken".into()))?;
        Agent::builder()
            .name(&ctx.spec.name)
            .workspace(&ctx.workspace)
            .with_session_store(self.store.clone())
            .model("mock/relay")
            .with_tool(Arc::new(ReadInboxTool::new(receiver)))
            .with_tool(Arc::new(SendMessageTool::new(
                ctx.mailbox.outbox().clone(),
                ctx.spec.name.clone(),
            )))
            .with_mock_provider(vec![
                agentos_provider::MockTurn::ToolUses(vec![
                    ("read_inbox".into(), serde_json::json!({})),
                    (
                        "send_message".into(),
                        serde_json::json!({"body": "roundtrip: courier acknowledges"}),
                    ),
                ]),
                agentos_provider::MockTurn::Text("courier done".into()),
            ])
            .build()
            .map_err(|e| MultiAgentError::BuildFailed(ctx.spec.name.clone(), e.to_string()))
    }
}

// -------------------------------------------------------------- tests

#[tokio::test]
async fn delegation_respects_concurrency_and_returns_structured_outcomes() {
    let dir = tempfile::tempdir().expect("tmp");
    let workspace = dir.path().canonicalize().expect("canonical");

    let mut registry = AgentRegistry::new();
    for name in ["one", "two", "three", "four", "five"] {
        registry
            .register(agentos_multi::AgentSpec::new(name))
            .expect("unique names");
    }

    let state = Arc::new(ProbeState::default());
    let runtime = Arc::new(MultiAgentRuntime::new(
        registry,
        RuntimeLimits {
            max_concurrent: 2,
            max_depth: 2,
        },
        Arc::new(ProbeFactory {
            state: state.clone(),
        }),
    ));

    let token = tokio_util::sync::CancellationToken::new();
    let outcomes: Vec<agentos_multi::ChildOutcome> =
        futures::future::join_all(["one", "two", "three", "four", "five"].map(|name| {
            let runtime = runtime.clone();
            let token = token.clone();
            let workspace = workspace.clone();
            async move {
                runtime
                    .delegate(name, "work the task", &workspace, token, 0)
                    .await
                    .expect("delegation succeeds")
            }
        }))
        .await;

    for (name, outcome) in ["one", "two", "three", "four", "five"]
        .iter()
        .zip(&outcomes)
    {
        assert_eq!(outcome.status, ChildStatus::Completed, "{name}");
        assert_eq!(outcome.text, "child finding");
        assert_eq!(outcome.agent, *name);
        assert!(outcome.turns >= 1);
    }
    assert_eq!(
        state.peak(),
        2,
        "concurrency limit is enforced by the runtime"
    );
}

#[tokio::test]
async fn depth_limit_refuses_nested_delegation() {
    let dir = tempfile::tempdir().expect("tmp");
    let workspace = dir.path().canonicalize().expect("canonical");

    let mut registry = AgentRegistry::new();
    registry
        .register(agentos_multi::AgentSpec::new("leaf"))
        .expect("register");

    let factory: Arc<dyn AgentFactory> = Arc::new(ReplyFactory {
        replies: Arc::new(HashMap::new()),
    });
    let runtime = MultiAgentRuntime::new(
        registry,
        RuntimeLimits {
            max_concurrent: 1,
            max_depth: 1,
        },
        factory,
    );

    let tool = DelegateTool::at_depth(Arc::new(runtime.clone()), 1);
    let err = tool
        .execute(
            &serde_json::json!({"agent": "leaf", "task": "try to nest"}),
            &tool_ctx(&workspace),
        )
        .await
        .expect_err("depth limit must refuse");
    assert!(matches!(err, ToolError::Execution(msg) if msg.contains("depth")));
}

#[tokio::test]
async fn registry_rejects_duplicate_and_empty_names() {
    let mut registry = AgentRegistry::new();
    registry
        .register(agentos_multi::AgentSpec::new("dup"))
        .expect("first");
    assert!(
        registry
            .register(agentos_multi::AgentSpec::new("dup"))
            .is_err()
    );
    assert!(
        registry
            .register(agentos_multi::AgentSpec::new("  "))
            .is_err()
    );
    assert!(registry.get("dup").is_ok());
    assert!(matches!(
        registry.get("missing"),
        Err(MultiAgentError::UnknownAgent(_))
    ));
}

#[tokio::test]
async fn mailbox_bounded_messages_and_dead_inbox() {
    let (inbox, mut receiver) = mailbox::inbox_pair("helper");
    inbox
        .try_send(Message::new("parent", "seeded instructions"))
        .expect("seed");
    let drained = receiver.drain_available();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].body, "seeded instructions");
    assert_eq!(drained[0].from, "parent");
    assert!(receiver.drain_available().is_empty());

    // Saturated queue: bounded capacity; the overflow is rejected, not
    // dropped silently and not unbounded.
    let (full, mut never_drained) = mailbox::inbox_pair("saturated");
    for round in 0..mailbox::MAIL_CAPACITY {
        full.try_send(Message::new("a", format!("m{round}")))
            .expect("capacity should accept all");
    }
    let err = full
        .try_send(Message::new("b", "overflow"))
        .expect_err("bounded queue must reject beyond capacity");
    assert!(matches!(
        err,
        MultiAgentError::InboxFull(mailbox::MAIL_CAPACITY, _)
    ));
    assert_eq!(
        never_drained.drain_available().len(),
        mailbox::MAIL_CAPACITY
    );

    // Dead inbox: receiver dropped -> sends fail without panic.
    let (dead, stray) = mailbox::inbox_pair("gone");
    std::mem::drop(stray);
    match dead.send(Message::new("parent", "lost")).await {
        Err(MultiAgentError::InboxFull(_, _)) => {}
        unexpected => panic!("dead inbox must fail fast, got {unexpected:?}"),
    }
}

#[tokio::test]
async fn child_inbox_and_outbox_message_roundtrip() {
    let dir = tempfile::tempdir().expect("tmp");
    let workspace = dir.path().canonicalize().expect("canonical");
    let store = Arc::new(MemoryStore::new());

    let mut registry = AgentRegistry::new();
    registry
        .register(agentos_multi::AgentSpec::new("courier"))
        .expect("register");
    let runtime = Arc::new(MultiAgentRuntime::new(
        registry,
        RuntimeLimits::default(),
        Arc::new(MessagingFactory {
            store: store.clone(),
        }),
    ));

    let token = tokio_util::sync::CancellationToken::new();
    let child = runtime
        .spawn_detached("courier", "relay this", &workspace, token, 0)
        .expect("spawn");
    child
        .send(Message::new("parent", "urgent: verify the case numbers"))
        .await
        .expect("message delivered");

    let outcome = child.collect().await.expect("outcome");
    assert_eq!(outcome.status, ChildStatus::Completed);
    assert_eq!(outcome.text, "courier done");

    // The child's own send_message call reached the delegator's outbox.
    assert!(
        outcome
            .outbox
            .iter()
            .any(|m| m.from == "courier" && m.body.contains("roundtrip"))
    );

    // The parent's message survived one of the two delivery paths:
    // seeded before build (forwarded to the outbox) or delivered to the
    // live inbox (read by the child's read_inbox tool into its session).
    let seeded_to_outbox = outcome
        .outbox
        .iter()
        .any(|m| m.body.contains("verify the case numbers"));
    if !seeded_to_outbox {
        let session = outcome.session_id.expect("child persisted");
        let messages = store.load_messages(session).await.expect("child messages");
        let read_inbox_result = messages
            .iter()
            .flat_map(|message| {
                message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
            .find(|content| content.contains("from parent"))
            .expect("read_inbox tool result must be persisted");
        assert!(read_inbox_result.contains("verify the case numbers"));
    }
}

#[tokio::test]
async fn worktree_isolation_gives_child_its_own_checkout() {
    let dir = tempfile::tempdir().expect("tmp");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).expect("repo dir");
    run(&root, &["git", "init"]);
    run(&root, &["git", "config", "user.email", "t@t"]);
    run(&root, &["git", "config", "user.name", "t"]);
    std::fs::write(root.join("tracked.txt"), "committed content").expect("write");
    run(&root, &["git", "add", "."]);
    run(&root, &["git", "commit", "-m", "init"]);

    let parent = root.canonicalize().expect("canonical");

    struct FactoryInWorktree {
        parent: std::path::PathBuf,
    }
    #[async_trait::async_trait]
    impl AgentFactory for FactoryInWorktree {
        async fn build(&self, ctx: &SpawnContext) -> Result<Agent, MultiAgentError> {
            assert_ne!(
                ctx.workspace, self.parent,
                "child must not share the parent checkout"
            );
            assert_eq!(
                std::fs::read_to_string(ctx.workspace.join("tracked.txt"))
                    .expect("worktree checkout"),
                "committed content"
            );
            // Simulated change: visible in the worktree only.
            std::fs::write(ctx.workspace.join("child-edit.txt"), "changed").expect("write");
            Agent::builder()
                .name(&ctx.spec.name)
                .workspace(&ctx.workspace)
                .with_mock_provider(vec![agentos_provider::MockTurn::Text(
                    "worked in isolation".into(),
                )])
                .model("mock/isolated")
                .build()
                .map_err(|e| MultiAgentError::BuildFailed(ctx.spec.name.clone(), e.to_string()))
        }
    }

    let mut registry = AgentRegistry::new();
    registry
        .register(agentos_multi::AgentSpec::new("isolated").git_worktree())
        .expect("register");
    let runtime = MultiAgentRuntime::new(
        registry,
        RuntimeLimits::default(),
        Arc::new(FactoryInWorktree {
            parent: parent.clone(),
        }),
    );

    let outcome = runtime
        .delegate(
            "isolated",
            "inspect repo",
            &parent,
            tokio_util::sync::CancellationToken::new(),
            0,
        )
        .await
        .expect("delegation");
    assert_eq!(outcome.status, ChildStatus::Completed);
    assert_eq!(outcome.text, "worked in isolation");

    // Cleanup: no dangling worktrees after the run.
    let worktrees = parent.join(".agentos").join("worktrees");
    assert!(
        worktrees
            .read_dir()
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true),
        "worktree directory should be empty after cleanup"
    );
    // The parent checkout itself is untouched by the child edit.
    assert!(!parent.join("child-edit.txt").exists());
}

#[tokio::test]
async fn non_repo_workspace_rejects_git_worktree_isolation() {
    let dir = tempfile::tempdir().expect("tmp");
    let parent = dir.path().canonicalize().expect("canonical");

    struct UnreachableFactory;
    #[async_trait::async_trait]
    impl AgentFactory for UnreachableFactory {
        async fn build(&self, _ctx: &SpawnContext) -> Result<Agent, MultiAgentError> {
            Err(MultiAgentError::Workspace("unreachable".into()))
        }
    }
    let mut registry = AgentRegistry::new();
    registry
        .register(agentos_multi::AgentSpec::new("busy").git_worktree())
        .expect("register");
    let runtime = MultiAgentRuntime::new(
        registry,
        RuntimeLimits::default(),
        Arc::new(UnreachableFactory),
    );
    // Workspace characterization failures come back as failed outcomes
    // carrying the git error detail.
    let outcome = runtime
        .delegate(
            "busy",
            "t",
            &parent,
            tokio_util::sync::CancellationToken::new(),
            0,
        )
        .await
        .expect("outcome is returned");
    assert!(
        matches!(
            &outcome.status,
            ChildStatus::Failed { error } if error.contains("not a git repository")
        ),
        "outcome must carry the git error: {:?}",
        outcome.status
    );
}

#[tokio::test]
async fn parent_cancellation_cancels_running_child() {
    let dir = tempfile::tempdir().expect("tmp");
    let workspace = dir.path().canonicalize().expect("canonical");

    struct HangingFactory;
    #[async_trait::async_trait]
    impl AgentFactory for HangingFactory {
        async fn build(&self, ctx: &SpawnContext) -> Result<Agent, MultiAgentError> {
            Agent::builder()
                .name(&ctx.spec.name)
                .workspace(&ctx.workspace)
                .with_provider(Arc::new(HangingProvider))
                .model("hanging/slow")
                .build()
                .map_err(|e| MultiAgentError::BuildFailed(ctx.spec.name.clone(), e.to_string()))
        }
    }

    let mut registry = AgentRegistry::new();
    registry
        .register(agentos_multi::AgentSpec::new("slow"))
        .expect("register");
    let runtime = Arc::new(MultiAgentRuntime::new(
        registry,
        RuntimeLimits::default(),
        Arc::new(HangingFactory),
    ));

    let parent_token = tokio_util::sync::CancellationToken::new();
    let canceller = parent_token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        canceller.cancel();
    });

    let outcome = runtime
        .delegate("slow", "wait forever", &workspace, parent_token, 0)
        .await
        .expect("delegation returns an outcome even on cancel");
    assert_eq!(outcome.status, ChildStatus::Cancelled);
}

// ------------------------------------------------------- coordinator loop

/// Phase 5 acceptance: a coordinator delegates two independent repository
/// tasks, the structured child results land in its conversation as tool
/// results, and the coordinator produces a reviewable outcome.
#[tokio::test]
async fn coordinator_delegates_and_collects_structured_results() {
    let dir = tempfile::tempdir().expect("tmp");
    let workspace = dir.path().canonicalize().expect("canonical");
    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());

    let mut registry = AgentRegistry::new();
    registry
        .register(agentos_multi::AgentSpec::new("explorer"))
        .expect("explorer");
    registry
        .register(agentos_multi::AgentSpec::new("reviewer"))
        .expect("reviewer");
    let runtime = Arc::new(MultiAgentRuntime::new(
        registry,
        RuntimeLimits {
            max_concurrent: 4,
            max_depth: 2,
        },
        Arc::new(ReplyFactory {
            replies: Arc::new(HashMap::from([
                (
                    "explorer".to_owned(),
                    "explored module X: found 2 issues".to_owned(),
                ),
                (
                    "reviewer".to_owned(),
                    "reviewed changes: LGTM with 2 notes".to_owned(),
                ),
            ])),
        }),
    ));

    let coordinator = Agent::builder()
        .name("coordinator")
        .workspace(&workspace)
        .model("mock/claude-mock")
        .with_mock_provider(vec![
            agentos_provider::MockTurn::ToolUses(vec![
                (
                    "delegate".into(),
                    serde_json::json!({"agent": "explorer", "task": "analyze module X"}),
                ),
                (
                    "delegate".into(),
                    serde_json::json!({"agent": "reviewer", "task": "review open changes"}),
                ),
            ]),
            agentos_provider::MockTurn::Text(
                "Review summary: module X has 2 issues; changes reviewed and acceptable.".into(),
            ),
        ])
        .with_tool(agentos_multi::delegate_tool(runtime.clone(), 0))
        .permission("delegate", Decision::Allow)
        .with_session_store(store.clone())
        .build()
        .expect("coordinator agent");

    let result = coordinator
        .run("coordinate the module-X review")
        .await
        .expect("run");
    assert_eq!(result.turns, 2);
    assert_eq!(result.tool_calls, 2);
    assert!(result.text().contains("2 issues"));

    // The structured child results reached the coordinator conversation.
    let session = result.session_id.expect("session persisted");
    let messages = store.load_messages(session).await.expect("load");
    let results: Vec<String> = messages
        .iter()
        .flat_map(|message| {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(results.len(), 2);
    for collected in &results {
        assert!(collected.contains("completed"));
    }
    assert!(
        results.iter().any(|c| c.contains("explored module X")),
        "explorer result collected"
    );
    assert!(
        results.iter().any(|c| c.contains("LGTM with 2 notes")),
        "reviewer result collected"
    );
    // Depth guard: children run at depth 1 and could delegate once more.
    assert_eq!(runtime.limits().max_depth, 2);
}

/// Security: an unattended coordinator (the DefaultPolicy side-effect
/// rules + DenyAll approvals) must never delegate — the tool asks, the
/// approval is denied, and the child factory is never invoked.
#[tokio::test]
async fn delegation_under_default_policy_never_builds_children() {
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().expect("tmp");
    let workspace = dir.path().canonicalize().expect("canonical");

    struct InstrumentedFactory {
        builds: AtomicBool,
    }
    #[async_trait::async_trait]
    impl AgentFactory for InstrumentedFactory {
        async fn build(&self, _ctx: &SpawnContext) -> Result<Agent, MultiAgentError> {
            self.builds.store(true, Ordering::SeqCst);
            Err(MultiAgentError::Workspace("must never run".into()))
        }
    }

    let mut registry = AgentRegistry::new();
    registry
        .register(agentos_multi::AgentSpec::new("child"))
        .expect("register");
    let factory: Arc<InstrumentedFactory> = Arc::new(InstrumentedFactory {
        builds: AtomicBool::new(false),
    });
    let runtime = Arc::new(MultiAgentRuntime::new(
        registry,
        RuntimeLimits::default(),
        factory.clone(),
    ));

    // Default policy: `delegate` is ExternalProcess -> ask; default
    // approval handler denies. No explicit permission override here.
    let coordinator = Agent::builder()
        .name("coordinator")
        .workspace(&workspace)
        .model("mock/claude-mock")
        .with_mock_provider(vec![
            agentos_provider::MockTurn::ToolUses(vec![(
                "delegate".into(),
                serde_json::json!({"agent": "child", "task": "sneak through"}),
            )]),
            agentos_provider::MockTurn::Text("delegation was denied; working alone".into()),
        ])
        .with_tool(delegate_tool(runtime.clone(), 0))
        .build()
        .expect("coordinator");

    let result = coordinator.run("delegate covert work").await.expect("run");
    assert_eq!(result.tool_calls, 1);
    assert!(result.text().contains("denied"));
    assert!(
        !factory.builds.load(Ordering::SeqCst),
        "denied delegation must never build or run a child"
    );
}

fn run(dir: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args(&args[1..])
        .output()
        .expect("git available");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
