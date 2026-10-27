use agentos_memory::{
    ConversationEvent, MemoryScope, MemoryStore, NewMemoryFact, PostgresMemoryStore,
};

#[tokio::test]
#[ignore = "requires AGENTOS_TEST_DATABASE_URL with pgvector installed"]
async fn postgres_scopes_and_hybrid_recall() {
    let url = std::env::var("AGENTOS_TEST_DATABASE_URL").expect("AGENTOS_TEST_DATABASE_URL");
    let store = PostgresMemoryStore::connect(&url).await.expect("connect");
    let nonce = uuid::Uuid::now_v7().to_string();
    let scope = MemoryScope {
        installation_id: format!("test-{nonce}"),
        principal_id: "operator".into(),
        guild_id: Some("guild".into()),
    };
    let event_id = format!("event-{nonce}");
    store
        .append_event(&ConversationEvent {
            id: event_id.clone(),
            scope: scope.clone(),
            channel_id: "channel".into(),
            thread_id: None,
            session_id: "session".into(),
            author_id: "user".into(),
            role: "user".into(),
            content: "My preferred coffee is a double espresso".into(),
            reply_to_event_id: None,
            occurred_at_ms: 1,
            edited_at_ms: None,
            deleted_at_ms: None,
        })
        .await
        .expect("event");
    let mut embedding = vec![0.0; 1536];
    embedding[0] = 1.0;
    let fact = store
        .upsert_fact(&NewMemoryFact {
            scope: scope.clone(),
            kind: "preference".into(),
            subject: "coffee".into(),
            value: "double espresso".into(),
            source_event_ids: vec![event_id.clone()],
            confidence: 0.95,
            importance: 0.7,
            valid_from_ms: None,
            valid_until_ms: None,
            supersedes: None,
            embedding: Some(embedding.clone()),
        })
        .await
        .expect("fact");

    let core = store.core_memory(&scope, 10).await.expect("core");
    assert_eq!(core.len(), 1);
    assert_eq!(core[0].value, "double espresso");
    let hits = store
        .search_episodes(&scope, "coffee", Some(&embedding), 10)
        .await
        .expect("search");
    assert_eq!(hits.len(), 1, "hybrid ranks must not duplicate one event");
    assert_eq!(hits[0].event_id, event_id);
    let other_scope = MemoryScope {
        principal_id: "someone-else".into(),
        ..scope.clone()
    };
    assert!(
        !store
            .forget_fact(&other_scope, fact.id)
            .await
            .expect("cross-scope forget")
    );
    assert!(store.forget_fact(&scope, fact.id).await.expect("forget"));
    assert!(
        store
            .core_memory(&scope, 10)
            .await
            .expect("core after forget")
            .is_empty()
    );
}
