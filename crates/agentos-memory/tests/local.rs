use std::sync::Arc;

use agentos_core::tool::{ToolCaller, ToolContext};
use agentos_memory::{LocalMemory, Memory, MemoryScope, NewFact, Recalled, Turn, memory_tools};
use serde_json::json;

fn scope(principal: &str) -> MemoryScope {
    MemoryScope {
        installation_id: "app".into(),
        principal_id: principal.into(),
        guild_id: Some("guild".into()),
    }
}

fn turn(id: &str, content: &str) -> Turn {
    Turn {
        id: id.into(),
        session_id: "session".into(),
        channel_id: "channel".into(),
        thread_id: None,
        author_id: "author".into(),
        role: "user".into(),
        content: content.into(),
        reply_to_id: None,
        occurred_at_ms: 1,
    }
}

fn fact(subject: &str, kind: &str, value: &str) -> NewFact {
    NewFact {
        subject: subject.into(),
        kind: kind.into(),
        value: value.into(),
        importance: 0.5,
        expires_at_ms: None,
        supersedes: None,
    }
}

fn values(items: &[Recalled]) -> Vec<String> {
    items
        .iter()
        .map(|item| match item {
            Recalled::Fact { value, .. } => format!("fact:{value}"),
            Recalled::Message { content, .. } => format!("message:{content}"),
        })
        .collect()
}

#[tokio::test]
async fn scopes_never_leak_between_principals() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let (alice, bob) = (scope("alice"), scope("bob"));
    memory
        .record(&alice, &turn("m1", "my coffee is a double espresso"))
        .await
        .unwrap();
    memory
        .remember(&alice, &fact("alice", "prefers", "Alice drinks espresso"))
        .await
        .unwrap();

    assert!(
        memory
            .recall(&bob, "espresso coffee", 18)
            .await
            .unwrap()
            .is_empty()
    );
    let mut other_guild = alice.clone();
    other_guild.guild_id = None;
    assert!(
        memory
            .recall(&other_guild, "espresso", 18)
            .await
            .unwrap()
            .is_empty()
    );

    let found = values(&memory.recall(&alice, "espresso", 18).await.unwrap());
    assert_eq!(
        found,
        vec![
            "fact:Alice drinks espresso",
            "message:my coffee is a double espresso"
        ]
    );
}

#[tokio::test]
async fn query_matches_rank_before_core_facts_and_messages_are_capped() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let alice = scope("alice");
    let mut important = fact("alice", "works_on", "Alice works on AgentOS");
    important.importance = 0.9;
    memory.remember(&alice, &important).await.unwrap();
    memory
        .remember(&alice, &fact("alice", "lives_in", "Alice lives in Jakarta"))
        .await
        .unwrap();
    for index in 0..5 {
        memory
            .record(&alice, &turn(&format!("m{index}"), "flying to Jakarta"))
            .await
            .unwrap();
    }

    let found = memory.recall(&alice, "Jakarta?", 6).await.unwrap();
    let rendered = values(&found);
    assert_eq!(rendered[0], "fact:Alice lives in Jakarta");
    assert_eq!(rendered[1], "fact:Alice works on AgentOS");
    // limit 6: at most 6 / 3 = 2 messages, the rest facts.
    assert_eq!(
        rendered
            .iter()
            .filter(|v| v.starts_with("message:"))
            .count(),
        2
    );
    assert_eq!(found.len(), 4);
}

#[tokio::test]
async fn repeats_corroborate_supersede_replaces_and_forget_hides() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let alice = scope("alice");
    let first = memory
        .remember(&alice, &fact("alice", "lives_in", "Alice lives in Jakarta"))
        .await
        .unwrap();
    assert_eq!(first.status, "active");

    let again = memory
        .remember(
            &alice,
            &fact("Alice", "LIVES_IN", "  alice lives in jakarta "),
        )
        .await
        .unwrap();
    assert_eq!(
        (again.id.as_str(), again.status.as_str()),
        (first.id.as_str(), "corroborated")
    );

    let mut moved = fact("alice", "lives_in", "Alice lives in Bandung");
    moved.supersedes = Some(first.id.clone());
    let second = memory.remember(&alice, &moved).await.unwrap();
    assert_eq!(
        values(&memory.recall(&alice, "lives", 10).await.unwrap()),
        vec!["fact:Alice lives in Bandung"]
    );

    // Superseding a fact from another scope, or an old one, is refused.
    moved.supersedes = Some(first.id.clone());
    assert!(memory.remember(&alice, &moved).await.is_err());
    moved.supersedes = Some(second.id.clone());
    assert!(memory.remember(&scope("bob"), &moved).await.is_err());

    assert!(!memory.forget(&scope("bob"), &second.id).await.unwrap());
    assert!(memory.forget(&alice, &second.id).await.unwrap());
    assert!(!memory.forget(&alice, &second.id).await.unwrap());
    assert!(memory.recall(&alice, "lives", 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn expired_facts_leave_recall_and_edits_overwrite_messages() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let alice = scope("alice");
    let mut leave = fact("alice", "is_on", "Alice is on leave");
    leave.expires_at_ms = Some(1);
    memory.remember(&alice, &leave).await.unwrap();
    assert!(memory.recall(&alice, "leave", 10).await.unwrap().is_empty());

    memory
        .record(&alice, &turn("m1", "typo here"))
        .await
        .unwrap();
    memory
        .record(&alice, &turn("m1", "fixed text"))
        .await
        .unwrap();
    assert!(memory.recall(&alice, "typo", 10).await.unwrap().is_empty());
    assert_eq!(
        values(&memory.recall(&alice, "fixed", 10).await.unwrap()),
        vec!["message:fixed text"]
    );
}

#[tokio::test]
async fn database_survives_reopen() {
    let dir = std::env::temp_dir().join(format!("agentos-memory-{}", uuid::Uuid::now_v7()));
    let path = dir.join("memory.sqlite3");
    {
        let memory = LocalMemory::open(&path).await.unwrap();
        memory
            .remember(
                &scope("alice"),
                &fact("alice", "prefers", "Alice prefers tea"),
            )
            .await
            .unwrap();
    }
    let memory = LocalMemory::open(&path).await.unwrap();
    assert_eq!(
        values(&memory.recall(&scope("alice"), "tea", 10).await.unwrap()),
        vec!["fact:Alice prefers tea"]
    );
    let _ = std::fs::remove_dir_all(dir);
}

fn ctx(caller: Option<ToolCaller>) -> ToolContext {
    ToolContext {
        workspace: std::env::temp_dir(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        approval: None,
        caller,
    }
}

#[tokio::test]
async fn tools_write_to_the_caller_scope_and_fail_closed_without_one() {
    let memory: Arc<dyn Memory> = Arc::new(LocalMemory::in_memory().await.unwrap());
    let tools = memory_tools(memory.clone());
    let remember = tools
        .iter()
        .find(|t| t.name() == "memory_remember")
        .unwrap();
    let recall = tools.iter().find(|t| t.name() == "memory_recall").unwrap();
    let alice = ToolCaller {
        installation_id: "app".into(),
        principal_id: "alice".into(),
        guild_id: Some("guild".into()),
        user_id: None,
        conversation: None,
    };
    let input = json!({ "subject": "alice", "kind": "prefers", "value": "Alice prefers tea" });

    let error = remember.execute(&input, &ctx(None)).await.unwrap_err();
    assert!(error.to_string().contains("no caller identity"), "{error}");

    let saved = remember
        .execute(&input, &ctx(Some(alice.clone())))
        .await
        .unwrap();
    assert!(saved.content.ends_with("active"), "{}", saved.content);

    let found = recall
        .execute(&json!({ "query": "tea" }), &ctx(Some(alice)))
        .await
        .unwrap();
    assert!(
        found.content.contains("[prefers] alice: Alice prefers tea"),
        "{}",
        found.content
    );
    assert!(
        memory
            .recall(&scope("bob"), "tea", 10)
            .await
            .unwrap()
            .is_empty()
    );
}
