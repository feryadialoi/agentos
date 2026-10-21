//! Loop-overhead benchmark: the cost of one executor turn against a
//! scripted mock provider (no tool calls) — the per-turn runtime price
//! a real provider latency sits on top of.

use std::sync::Arc;

use agentos_core::permission::{ApprovalHandler, Decision, PermissionPolicy, PermissionRequest};
use agentos_provider::{MockProvider, MockTurn};
use agentos_runtime::Executor;
use agentos_tools::ToolRegistry;
use tokio_util::sync::CancellationToken;

struct FixedPolicy(Decision);

#[async_trait::async_trait]
impl PermissionPolicy for FixedPolicy {
    async fn evaluate(&self, _req: &PermissionRequest) -> Decision {
        self.0
    }
}

struct FixedApproval(bool);

#[async_trait::async_trait]
impl ApprovalHandler for FixedApproval {
    async fn request_approval(&self, _req: &PermissionRequest) -> bool {
        self.0
    }
}

fn executor_with_turns(turns: Vec<MockTurn>) -> Executor {
    let provider: Arc<dyn agentos_core::provider::Provider> = Arc::new(MockProvider::new(turns));
    Executor::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        std::env::temp_dir(),
        None,
        "mock/bench".into(),
        agentos_runtime::ExecutionConfig::default(),
        None,
        None,
    )
}

/// Many quick turns: measures the fixed runtime overhead per exchange.
fn bench_turn_overhead(c: &mut criterion::Criterion) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let executor = executor_with_turns((0..64).map(|_| MockTurn::Text("ok".into())).collect());
    c.bench_function("executor/64_text_turns", |b| {
        b.iter(|| {
            rt.block_on(async {
                executor
                    .run("bench", CancellationToken::new(), None)
                    .await
                    .expect("run")
            })
        })
    });
}

fn bench_pairing_and_repair(c: &mut criterion::Criterion) {
    use agentos_core::message::{ContentBlock, Message};
    let mut messages = Vec::new();
    for round in 0..100 {
        messages.push(Message::assistant(vec![ContentBlock::ToolUse {
            id: format!("call_{round}"),
            name: "read_file".into(),
            input: serde_json::json!({"path": "f.rs"}),
        }]));
        messages.push(Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: format!("call_{round}"),
            content: "content".into(),
            is_error: false,
        }]));
    }
    c.bench_function("pairing/100_pairs_intact", |b| {
        b.iter(|| criterion::black_box(agentos_runtime::pairing_is_intact(&messages)))
    });
    c.bench_function("pairing/repair_dangling_tail", |b| {
        b.iter_batched(
            || {
                let mut history = messages.clone();
                history.push(Message::assistant(vec![ContentBlock::ToolUse {
                    id: "call_dangling".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({"path": "f.rs"}),
                }]));
                history
            },
            |mut history| criterion::black_box(agentos_runtime::resume_safe_tail(&mut history)),
            criterion::BatchSize::SmallInput,
        )
    });
}

criterion::criterion_group!(benches, bench_turn_overhead, bench_pairing_and_repair);
criterion::criterion_main!(benches);
