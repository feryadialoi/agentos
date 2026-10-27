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
