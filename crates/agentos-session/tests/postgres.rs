use agentos_core::ids::RunId;
use agentos_core::message::Message;
use agentos_core::state::AgentState;
use agentos_session::postgres::PostgresSessionStore;
use agentos_session::{RunSummary, SessionStore, USAGE_SLICE_MS, UsageSlice};

#[tokio::test]
#[ignore = "requires AGENTOS_TEST_DATABASE_URL with pgvector installed"]
async fn postgres_round_trip_preserves_message_identity() {
    let url = std::env::var("AGENTOS_TEST_DATABASE_URL").expect("AGENTOS_TEST_DATABASE_URL");
    let store = PostgresSessionStore::connect(&url).await.expect("connect");
    let session = store
        .create_session("postgres-integration")
        .await
        .expect("session");
    let message = Message::user_text("remember this");

    assert_eq!(
        store
            .append_message(session, &message)
            .await
            .expect("append"),
        0
    );
    let loaded = store.load_messages(session).await.expect("load");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, message.id);
    assert_eq!(loaded[0].text(), "remember this");

    store.delete_session(session).await.expect("cleanup");
}

// spec: usage.R-005, usage.R-006
#[tokio::test]
#[ignore = "requires AGENTOS_TEST_DATABASE_URL with pgvector installed"]
async fn postgres_adds_up_what_runs_used() {
    let url = std::env::var("AGENTOS_TEST_DATABASE_URL").expect("AGENTOS_TEST_DATABASE_URL");
    let store = PostgresSessionStore::connect(&url).await.expect("connect");
    // Many programs that start at once wait for each other.
    let mut opened = tokio::task::JoinSet::new();
    for _ in 0..8 {
        opened.spawn(PostgresSessionStore::from_pool(store.pool().clone()));
    }
    for opened in opened.join_all().await {
        opened.expect("again");
    }
    let session = store.create_session("usage").await.expect("session");
    let model = format!("mock/{session}");
    // Far in the future, so that other runs of the database stay out.
    let at = 4_000_000_000_000 / USAGE_SLICE_MS * USAGE_SLICE_MS;
    for (cached, finished) in [(Some(80), at), (None, at + 5), (Some(1), at - 1)] {
        let run = RunSummary {
            run_id: RunId::new(),
            session_id: session,
            model: model.clone(),
            turns: 1,
            tool_calls: 0,
            input_tokens: 100,
            output_tokens: 50,
            cached_input_tokens: cached,
            state: AgentState::Completed,
            started_at_ms: at,
            finished_at_ms: finished,
        };
        store.record_run(&run).await.expect("record");
    }
    let runs = store.list_runs(session).await.expect("runs");
    assert!(runs.iter().any(|run| run.cached_input_tokens == Some(80)));
    let used = store.usage_since(at).await.expect("usage");
    store.delete_session(session).await.expect("cleanup");
    let expected = UsageSlice {
        at_ms: at,
        model,
        runs: 2,
        input_tokens: 200,
        output_tokens: 100,
        cached_input_tokens: 80,
        cache_known_input_tokens: 100,
    };
    assert_eq!(used, [expected]);
}

#[tokio::test]
#[ignore = "requires AGENTOS_TEST_DATABASE_URL with pgvector installed"]
async fn postgres_finds_the_latest_session_by_title() {
    let url = std::env::var("AGENTOS_TEST_DATABASE_URL").expect("AGENTOS_TEST_DATABASE_URL");
    let store = PostgresSessionStore::connect(&url).await.expect("connect");
    let title = format!("latest-by-title-{}", agentos_core::ids::SessionId::new());
    let older = store.create_session(&title).await.expect("older");
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let newer = store.create_session(&title).await.expect("newer");
    assert_eq!(
        store
            .latest_session_with_title(&title)
            .await
            .expect("found"),
        Some(newer)
    );
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    store
        .append_message(older, &Message::user_text("back again"))
        .await
        .expect("append");
    assert_eq!(
        store
            .latest_session_with_title(&title)
            .await
            .expect("found"),
        Some(older)
    );
    for session in [older, newer] {
        store.delete_session(session).await.expect("cleanup");
    }
}
