use agentos_core::ids::RunId;
use agentos_core::message::{ContentBlock, Message};
use agentos_core::state::AgentState;
use agentos_session::memory::MemoryStore;
use agentos_session::sqlite::SqliteSessionStore;
use agentos_session::{RunSummary, SessionError, SessionStore};

fn sample_messages() -> Vec<Message> {
    vec![
        Message::user_text("fix the bug"),
        Message::assistant(vec![ContentBlock::Text {
            text: "I'll look at the failing test.".into(),
        }]),
        Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: "call_0".into(),
            content: "test output".into(),
            is_error: false,
        }]),
        Message::assistant(vec![ContentBlock::Text {
            text: "Fixed it.".into(),
        }]),
    ]
}

async fn store_roundtrip(store: &dyn SessionStore) {
    let session = store.create_session("fix the bug").await.expect("create");

    let mut last_seq = None;
    for message in sample_messages() {
        last_seq = Some(
            store
                .append_message(session, &message)
                .await
                .expect("append"),
        );
    }
    assert_eq!(last_seq, Some(3));

    let loaded = store.load_messages(session).await.expect("load");
    assert_eq!(loaded.len(), 4);
    assert_eq!(loaded[0].text(), "fix the bug");
    assert_eq!(loaded[3].text(), "Fixed it.");
    assert_eq!(loaded[2].role, agentos_core::message::Role::User);

    let summary = store.get_session(session).await.expect("get");
    assert_eq!(summary.message_count, 4);
    assert_eq!(summary.title, "fix the bug");

    // Runs
    let started = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis()) as u64;
    store
        .record_run(&RunSummary {
            run_id: RunId::new(),
            session_id: session,
            model: "mock/m".into(),
            turns: 2,
            tool_calls: 1,
            input_tokens: 100,
            output_tokens: 50,
            state: AgentState::Completed,
            started_at_ms: started,
            finished_at_ms: started + 400,
        })
        .await
        .expect("record run");
    let runs = store.list_runs(session).await.expect("list runs");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, AgentState::Completed);

    // Listing (most recent first)
    store.create_session("older").await.expect("create 2");
    let list = store.list_sessions().await.expect("list");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].title, "older");

    // Missing session
    let missing = store
        .get_session(agentos_core::ids::SessionId::new())
        .await
        .expect_err("missing must fail");
    assert!(matches!(missing, SessionError::NotFound(_)));
}

#[tokio::test]
async fn memory_store_roundtrip() {
    store_roundtrip(&MemoryStore::new()).await;
}

#[tokio::test]
async fn sqlite_store_roundtrip_and_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("sessions.sqlite3");

    {
        let store = SqliteSessionStore::open(&db_path)
            .await
            .expect("open store");
        store_roundtrip(&store).await;
    } // pool closed: the process "restarts"

    // Reopen: sessions survive the process boundary.
    let reopened = SqliteSessionStore::open(&db_path).await.expect("reopen");
    let sessions = reopened.list_sessions().await.expect("list");
    assert_eq!(sessions.len(), 2, "sessions must survive restarts");

    let resumed = sessions
        .iter()
        .find(|s| s.title == "fix the bug")
        .expect("session must survive");
    assert_eq!(resumed.message_count, 4);

    let loaded = reopened
        .load_messages(resumed.id)
        .await
        .expect("load after reopen");
    assert_eq!(loaded[3].text(), "Fixed it.");
}

#[tokio::test]
async fn sqlite_creates_file_on_open() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("fresh.sqlite3");
    SqliteSessionStore::open(&db_path).await.expect("open");
    assert!(db_path.exists());
}
