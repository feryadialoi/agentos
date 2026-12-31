use agentos_core::ids::RunId;
use agentos_core::message::{ContentBlock, Message};
use agentos_core::state::AgentState;
use agentos_session::memory::MemoryStore;
use agentos_session::sqlite::SqliteSessionStore;
use agentos_session::{RunSummary, SessionError, SessionStore, USAGE_SLICE_MS, UsageSlice};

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
            cached_input_tokens: Some(80),
            state: AgentState::Completed,
            started_at_ms: started,
            finished_at_ms: started + 400,
        })
        .await
        .expect("record run");
    let runs = store.list_runs(session).await.expect("list runs");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, AgentState::Completed);
    assert_eq!(runs[0].cached_input_tokens, Some(80));

    // spec: usage.R-005, usage.R-006
    let before_the_cache_was_recorded = RunSummary {
        run_id: RunId::new(),
        cached_input_tokens: None,
        ..runs[0].clone()
    };
    let long_ago = RunSummary {
        run_id: RunId::new(),
        finished_at_ms: started - 1000,
        ..runs[0].clone()
    };
    for run in [&before_the_cache_was_recorded, &long_ago] {
        store.record_run(run).await.expect("record run");
    }
    let used = store.usage_since(started).await.expect("usage");
    let at_ms = (started + 400) / USAGE_SLICE_MS * USAGE_SLICE_MS;
    let expected = UsageSlice {
        at_ms,
        model: "mock/m".into(),
        runs: 2,
        input_tokens: 200,
        output_tokens: 100,
        cached_input_tokens: 80,
        cache_known_input_tokens: 100,
    };
    assert_eq!(used, [expected]);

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

// spec: usage.R-006
#[tokio::test]
async fn a_database_from_before_the_cache_was_recorded_still_opens() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sessions.sqlite3");
    let store = SqliteSessionStore::open(&path).await.expect("open");
    let session = store.create_session("old").await.expect("create");
    for change in [
        "ALTER TABLE runs DROP COLUMN cached_input_tokens".to_owned(),
        format!(
            "INSERT INTO runs (run_id, session_id, model, turns, tool_calls, input_tokens, \
                               output_tokens, state, started_at_ms, finished_at_ms) VALUES \
             ('{}', '{session}', 'mock/m', 1, 0, 70, 5, '\"completed\"', 1, 2)",
            RunId::new()
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(change))
            .execute(store.pool())
            .await
            .expect("an old database");
    }
    drop(store);

    let store = SqliteSessionStore::open(&path).await.expect("reopen");
    let runs = store.list_runs(session).await.expect("runs");
    assert_eq!(runs[0].cached_input_tokens, None);
    let used = store.usage_since(0).await.expect("usage");
    assert_eq!(
        (used[0].input_tokens, used[0].cache_known_input_tokens),
        (70, 0)
    );
}

/// The newest session by exact title, as the chat gateway re-binds a
/// surface after a restart.
async fn latest_by_title(store: &dyn SessionStore) {
    assert_eq!(
        store.latest_session_with_title("chan").await.expect("none"),
        None
    );
    let older = store.create_session("chan").await.expect("older");
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let newer = store.create_session("chan").await.expect("newer");
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    store.create_session("chan2").await.expect("other title");
    store.create_session("cha").await.expect("prefix title");
    assert_eq!(
        store
            .latest_session_with_title("chan")
            .await
            .expect("found"),
        Some(newer)
    );

    // A new message makes the older session the most recently updated.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    store
        .append_message(older, &Message::user_text("back again"))
        .await
        .expect("append");
    assert_eq!(
        store
            .latest_session_with_title("chan")
            .await
            .expect("found"),
        Some(older)
    );
}

#[tokio::test]
async fn memory_store_finds_the_latest_session_by_title() {
    latest_by_title(&MemoryStore::new()).await;
}

#[tokio::test]
async fn sqlite_store_finds_the_latest_session_by_title() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteSessionStore::open(&dir.path().join("sessions.sqlite3"))
        .await
        .expect("open store");
    latest_by_title(&store).await;
    // The lookup reads the title index instead of scanning sessions.
    let plan: Vec<String> = sqlx::query(
        "EXPLAIN QUERY PLAN SELECT id FROM sessions WHERE title = 'chan' \
         ORDER BY updated_at_ms DESC, created_at_ms DESC LIMIT 1",
    )
    .fetch_all(store.pool())
    .await
    .expect("plan")
    .iter()
    .map(|row| sqlx::Row::get::<String, _>(row, "detail"))
    .collect();
    assert!(
        plan.iter()
            .any(|step| step.contains("ix_sessions_title_updated")),
        "{plan:?}"
    );
}

#[tokio::test]
async fn sqlite_creates_file_on_open() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("fresh.sqlite3");
    SqliteSessionStore::open(&db_path).await.expect("open");
    assert!(db_path.exists());
}
