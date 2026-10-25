//! Single-agent baseline for the v0.10 team-vs-solo comparison.
//!
//! Usage: `cargo run -p agentos-team --example team_baseline -- <workspace> [model]`
//!
//! Mirrors the team E2E task exactly (same description, acceptance
//! criteria, model provider budget posture) but runs one agent solo in
//! the shared workspace. The report prints usage/turns/tool-calls for
//! the arm comparison in docs/eval/autonomous-team-results.md.

use std::sync::Arc;

use agentos::prelude::*;
use agentos_provider::OpenAiProvider;
use agentos_provider::openai::OpenAiConfig;

const PROMPT: &str = "TASK t1: mailbox max_capacity introspection\n\
In crates/agentos-multi/src/mailbox.rs, add a public inherent method `max_capacity` \
on `SharedInbox` that returns the configured capacity of the underlying bounded \
channel (the constant MAIL_CAPACITY — tokio's Sender::capacity() reports the \
configured capacity). Include a short doc comment. Then add a unit test in the \
same file verifying that a fresh `SharedInbox` via `inbox_pair` reports \
max_capacity() == MAIL_CAPACITY. Do not change any existing behavior; place the \
test inside the existing tests module at the end of the file; commit your change \
with a clear message on the current branch.\n\
ACCEPTANCE CRITERIA:\n  \
1. SharedInbox has a public max_capacity method returning the configured channel capacity\n  \
2. a unit test verifying a fresh inbox reports max_capacity() == MAIL_CAPACITY, inside the file's existing tests module\n  \
3. cargo test -p agentos-multi passes with the new test\n  \
4. no unrelated behavior changed\n";

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let workspace = args
        .next()
        .expect("usage: team_baseline <workspace> [model]");
    let model = args
        .next()
        .unwrap_or_else(|| "opencode/glm-5.3-flash".into());

    let mut builder = Agent::builder()
        .name("solo-dev")
        .workspace(&workspace)
        .with_default_tools()
        .model(&model)
        .system_prompt(
            "You are an extremely careful Rust developer. Make the smallest \
             correct change; never refactor unrelated code. Verify with the \
             workspace's own tooling (cargo) before reporting completion. \
             Report honestly.",
        )
        .max_turns(30)
        .permission("write_file", Decision::Allow)
        .permission("edit_file", Decision::Allow)
        .permission("git_commit", Decision::Allow)
        .permission("git_status", Decision::Allow)
        .permission("git_diff", Decision::Allow)
        .permission("read_file", Decision::Allow)
        .permission("list_files", Decision::Allow)
        .permission("grep", Decision::Allow)
        .permission("glob", Decision::Allow)
        .permission("shell", Decision::Allow);

    if let Some((name, provider)) = live_gateway_provider() {
        let name = name.clone();
        builder = builder.with_named_provider(&name, provider);
    }

    let agent = builder.build().expect("solo agent");
    let started = std::time::Instant::now();
    let result = agent.run(PROMPT).await.expect("solo run");
    println!(
        "\n=== SOLO BASELINE REPORT ({} ms) ===\n{{\n  \"turns\": {},\n  \"toolCalls\": {},\n \
         \"inputTokens\": {},\n  \"outputTokens\": {},\n \
         \"text\": {:?}\n}}",
        started.elapsed().as_millis(),
        result.turns,
        result.tool_calls,
        result.usage.input_tokens,
        result.usage.output_tokens,
        result.text
    );
}

/// The OpenCode Go gateway when its credentials exist.
fn live_gateway_provider() -> Option<(String, Arc<dyn agentos_core::provider::Provider>)> {
    let api_key = std::env::var("AGENTOS_OPENCODE_GO_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())?;
    let base_url = std::env::var("AGENTOS_OPENCODE_GO_BASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| "https://opencode.ai/zen/go/v1".into());
    let extra_headers = if base_url.contains("opencode.ai") {
        let session = std::env::var("AGENTOS_OPENCODE_SESSION")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "agentos-team-baseline-live".to_owned());
        vec![("x-opencode-session".to_owned(), session)]
    } else {
        Vec::new()
    };
    let provider = OpenAiProvider::new(OpenAiConfig {
        name: "opencode".into(),
        api_key,
        base_url,
        connect_timeout: std::time::Duration::from_secs(15),
        stream_idle_timeout: std::time::Duration::from_secs(120),
        capabilities: None,
        extra_headers,
    })
    .expect("gateway provider");
    Some(("opencode".into(), Arc::new(provider)))
}
