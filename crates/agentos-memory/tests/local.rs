use std::sync::Arc;

use agentos_core::tool::{ToolCaller, ToolContext};
use agentos_memory::{LocalMemory, Memory, MemoryScope, NewFact, Recalled, Turn, memory_tools};
use serde_json::json;

/// One person per principal: the user id follows the principal name.
fn scope(principal: &str) -> MemoryScope {
    user_scope(principal, principal)
}

fn user_scope(principal: &str, user: &str) -> MemoryScope {
    MemoryScope {
        installation_id: "app".into(),
        principal_id: principal.into(),
        guild_id: Some("guild".into()),
        user_id: user.into(),
        conversation: Some("channel".into()),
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
            .record(
                &alice,
                &turn(
                    &format!("m{index}"),
                    &format!("flying to Jakarta, leg {index}"),
                ),
            )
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
        owner: false,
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
        user_id: Some("alice".into()),
        conversation: Some("channel".into()),
    };
    let input = json!({ "subject": "alice", "kind": "prefers", "value": "Alice prefers tea" });

    let error = remember.execute(&input, &ctx(None)).await.unwrap_err();
    assert!(error.to_string().contains("no caller identity"), "{error}");
    // A caller with no user id fails closed the same way.
    let mut anonymous = alice.clone();
    anonymous.user_id = None;
    let error = remember
        .execute(&input, &ctx(Some(anonymous)))
        .await
        .unwrap_err();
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
    // Same role, another user: the tool scope follows the caller's user id.
    let mut bob = alice_caller_as("bob");
    bob.principal_id = "alice".into();
    let found = recall
        .execute(&json!({ "query": "tea" }), &ctx(Some(bob)))
        .await
        .unwrap();
    assert_eq!(found.content, "Nothing remembered matches.");
}

fn alice_caller_as(user: &str) -> ToolCaller {
    ToolCaller {
        installation_id: "app".into(),
        principal_id: "alice".into(),
        guild_id: Some("guild".into()),
        user_id: Some(user.into()),
        conversation: Some("channel".into()),
    }
}

#[tokio::test]
async fn users_with_the_same_role_never_see_or_change_each_others_memory() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let (xena, yuri) = (user_scope("member", "xena"), user_scope("member", "yuri"));
    memory
        .record(&xena, &turn("m1", "my coffee is a double espresso"))
        .await
        .unwrap();
    let saved = memory
        .remember(&xena, &fact("xena", "prefers", "Xena drinks espresso"))
        .await
        .unwrap();

    assert!(
        memory
            .recall(&yuri, "espresso coffee", 18)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!memory.forget(&yuri, &saved.id).await.unwrap());
    let mut replace = fact("xena", "prefers", "Xena drinks tea");
    replace.supersedes = Some(saved.id.clone());
    assert!(matches!(
        memory.remember(&yuri, &replace).await,
        Err(agentos_memory::MemoryError::UnknownFact(_))
    ));
    // Yuri saving the same words gets a fact of his own, not Xena's id.
    let own = memory
        .remember(&yuri, &fact("xena", "prefers", "Xena drinks espresso"))
        .await
        .unwrap();
    assert_eq!(own.status, "active");
    assert_ne!(own.id, saved.id);

    assert_eq!(
        values(&memory.recall(&xena, "espresso", 18).await.unwrap()),
        vec![
            "fact:Xena drinks espresso",
            "message:my coffee is a double espresso"
        ]
    );
    assert!(memory.remember(&xena, &replace).await.is_ok());
}

#[tokio::test]
async fn bots_never_see_each_others_memory() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let bot_a = user_scope("member", "xena");
    let mut bot_b = bot_a.clone();
    bot_b.installation_id = "other-app".into();
    memory
        .remember(&bot_a, &fact("xena", "prefers", "Xena drinks espresso"))
        .await
        .unwrap();
    memory
        .record(&bot_a, &turn("m1", "espresso again"))
        .await
        .unwrap();
    assert!(
        memory
            .recall(&bot_b, "espresso", 18)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn messages_stay_in_their_channel_or_thread_and_facts_do_not() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let in_channel = user_scope("member", "xena");
    memory
        .record(&in_channel, &turn("m1", "the espresso machine is broken"))
        .await
        .unwrap();
    let mut threaded = turn("m2", "espresso order placed in the thread");
    threaded.thread_id = Some("thread".into());
    memory.record(&in_channel, &threaded).await.unwrap();
    memory
        .remember(
            &in_channel,
            &fact("xena", "prefers", "Xena drinks espresso"),
        )
        .await
        .unwrap();

    let mut elsewhere = in_channel.clone();
    elsewhere.conversation = Some("other-channel".into());
    assert_eq!(
        values(&memory.recall(&elsewhere, "espresso", 18).await.unwrap()),
        vec!["fact:Xena drinks espresso"]
    );
    let mut in_thread = in_channel.clone();
    in_thread.conversation = Some("thread".into());
    assert_eq!(
        values(&memory.recall(&in_thread, "espresso", 18).await.unwrap()),
        vec![
            "fact:Xena drinks espresso",
            "message:espresso order placed in the thread"
        ]
    );
    assert_eq!(
        values(&memory.recall(&in_channel, "espresso", 18).await.unwrap()),
        vec![
            "fact:Xena drinks espresso",
            "message:the espresso machine is broken"
        ]
    );

    // A DM is its own guild-less scope: nothing from the guild reaches it.
    let mut dm = in_channel.clone();
    dm.guild_id = None;
    dm.conversation = Some("dm".into());
    let mut said = turn("m3", "espresso in a DM");
    said.channel_id = "dm".into();
    memory.record(&dm, &said).await.unwrap();
    assert_eq!(
        values(&memory.recall(&dm, "espresso", 18).await.unwrap()),
        vec!["message:espresso in a DM"]
    );
}

#[tokio::test]
async fn a_scope_without_a_user_fails_closed() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let anonymous = user_scope("member", " ");
    assert!(memory.recall(&anonymous, "anything", 5).await.is_err());
    assert!(memory.record(&anonymous, &turn("m1", "x")).await.is_err());
    assert!(
        memory
            .remember(&anonymous, &fact("a", "b", "c"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn recorded_messages_are_capped_on_a_char_boundary() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let xena = user_scope("member", "xena");
    let long = format!(
        "kopi {}",
        "é".repeat(agentos_memory::MAX_RECORDED_CHARS * 2)
    );
    memory.record(&xena, &turn("m1", &long)).await.unwrap();
    let found = memory.recall(&xena, "kopi", 5).await.unwrap();
    let [Recalled::Message { content, .. }] = &found[..] else {
        panic!("{found:?}");
    };
    assert_eq!(content.chars().count(), agentos_memory::MAX_RECORDED_CHARS);
    assert!(content.ends_with('…'));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_saves_of_one_fact_store_one_row() {
    let dir = std::env::temp_dir().join(format!("agentos-memory-{}", uuid::Uuid::now_v7()));
    let memory = Arc::new(
        LocalMemory::open(&dir.join("memory.sqlite3"))
            .await
            .unwrap(),
    );
    let xena = user_scope("member", "xena");
    let saves = (0..8).map(|_| {
        let memory = memory.clone();
        let xena = xena.clone();
        tokio::spawn(async move {
            memory
                .remember(&xena, &fact("xena", "prefers", "Xena drinks espresso"))
                .await
        })
    });
    let mut statuses = Vec::new();
    for save in saves.collect::<Vec<_>>() {
        statuses.push(save.await.unwrap().unwrap().status);
    }
    assert_eq!(
        statuses.iter().filter(|s| *s == "active").count(),
        1,
        "{statuses:?}"
    );
    assert_eq!(
        values(&memory.recall(&xena, "espresso", 18).await.unwrap()),
        vec!["fact:Xena drinks espresso"]
    );
    drop(memory);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_reworded_repeat_corroborates_and_a_reworded_correction_replaces() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let tomas = user_scope("member", "tomas");
    let first = memory
        .remember(
            &tomas,
            &fact("Tomas", "needs", "Tomas needs to buy solder and flux."),
        )
        .await
        .unwrap();
    // Other case, spacing and punctuation: the same fact.
    let again = memory
        .remember(
            &tomas,
            &fact("tomas", "Needs", "tomas needs to  buy solder and flux"),
        )
        .await
        .unwrap();
    assert_eq!(
        (again.status.as_str(), &again.id),
        ("corroborated", &first.id)
    );

    // Mostly the same words with one changed, no `supersedes` passed.
    memory
        .remember(
            &tomas,
            &fact("Tomas", "team", "Tomas works on the Survey crew."),
        )
        .await
        .unwrap();
    let moved = memory
        .remember(
            &tomas,
            &fact("Tomas", "team", "Tomas works on the Dredging crew."),
        )
        .await
        .unwrap();
    assert_eq!(moved.status, "active");
    // Unrelated facts with the same subject and kind both stay.
    memory
        .remember(
            &tomas,
            &fact(
                "Tomas",
                "team",
                "The standup is at 10:30 in the chart room.",
            ),
        )
        .await
        .unwrap();

    // The Survey crew fact is gone; the shopping fact only pads the list.
    assert_eq!(
        values(&memory.recall(&tomas, "crew standup", 18).await.unwrap()),
        vec![
            "fact:The standup is at 10:30 in the chart room.",
            "fact:Tomas works on the Dredging crew.",
            "fact:Tomas needs to buy solder and flux.",
        ]
    );
}

#[tokio::test]
async fn repeats_collapse_and_a_newer_message_outranks_an_older_equal_one() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let lena = user_scope("member", "lena");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let day = 86_400_000;
    let mut older = turn("m1", "the standup is at 9:00 sharp");
    older.occurred_at_ms = now - 3 * day;
    let mut newer = turn("m2", "the standup is at 10:30 sharp");
    newer.occurred_at_ms = now;
    // Older first in the table, so insertion order cannot explain the rank.
    memory.record(&lena, &older).await.unwrap();
    memory.record(&lena, &newer).await.unwrap();
    for (index, text) in ["note: buy flux", "Note: buy flux.", "note:  buy flux"]
        .into_iter()
        .enumerate()
    {
        memory
            .record(&lena, &turn(&format!("r{index}"), text))
            .await
            .unwrap();
    }

    assert_eq!(
        values(&memory.recall(&lena, "standup", 18).await.unwrap()),
        vec![
            "message:the standup is at 10:30 sharp",
            "message:the standup is at 9:00 sharp"
        ]
    );
    assert_eq!(
        values(&memory.recall(&lena, "flux", 18).await.unwrap()).len(),
        1,
        "three spellings of one message are one item"
    );
}

#[tokio::test]
async fn forgetting_by_an_id_that_was_replaced_forgets_the_current_fact() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let sari = user_scope("member", "sari");
    let old = memory
        .remember(&sari, &fact("Sari", "lives_in", "Sari lives in Bandung."))
        .await
        .unwrap();
    let mut moved = fact("Sari", "lives_in", "Sari lives in Surabaya.");
    moved.supersedes = Some(old.id.clone());
    memory.remember(&sari, &moved).await.unwrap();
    assert!(memory.forget(&sari, &old.id).await.unwrap());
    assert!(memory.recall(&sari, "lives", 18).await.unwrap().is_empty());
    // Nothing is left to forget under that id.
    assert!(!memory.forget(&sari, &old.id).await.unwrap());
}

#[tokio::test]
async fn forgetting_a_fact_also_removes_what_repeats_it() {
    let memory = LocalMemory::in_memory().await.unwrap();
    let alice = user_scope("member", "alice");
    let bob = user_scope("member", "bob");
    memory
        .record(&alice, &turn("m1", "my passport number is X4471902"))
        .await
        .unwrap();
    memory
        .record(&alice, &turn("m2", "I need a new passport photo"))
        .await
        .unwrap();
    memory
        .record(&bob, &turn("m3", "my passport number is X4471902"))
        .await
        .unwrap();
    let forgotten = memory
        .remember(
            &alice,
            &fact("Alice", "document", "Alice's passport number is X4471902."),
        )
        .await
        .unwrap();
    // The same fact in other words, and an unrelated one.
    memory
        .remember(
            &alice,
            &fact(
                "alice",
                "id_number",
                "The number on Alice's passport is X4471902",
            ),
        )
        .await
        .unwrap();
    memory
        .remember(&alice, &fact("Alice", "likes", "Alice likes jasmine tea."))
        .await
        .unwrap();
    memory
        .remember(
            &bob,
            &fact("Alice", "document", "Alice's passport number is X4471902."),
        )
        .await
        .unwrap();

    assert!(memory.forget(&alice, &forgotten.id).await.unwrap());

    // Nothing of the number is left for Alice; a message that only
    // mentions her passport and her tea fact stay.
    assert_eq!(
        values(
            &memory
                .recall(&alice, "passport X4471902", 18)
                .await
                .unwrap()
        ),
        vec![
            "fact:Alice likes jasmine tea.",
            "message:I need a new passport photo"
        ]
    );
    // Bob's own copy is another person's memory and is untouched.
    assert_eq!(
        values(&memory.recall(&bob, "passport X4471902", 18).await.unwrap()),
        vec![
            "fact:Alice's passport number is X4471902.",
            "message:my passport number is X4471902"
        ]
    );
}
