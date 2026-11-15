use agentos_core::message::Message;
use agentos_session::SessionStore;
use agentos_session::postgres::PostgresSessionStore;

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
