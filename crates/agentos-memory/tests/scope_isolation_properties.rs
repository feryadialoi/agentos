//! Property test for memory scope isolation in [`LocalMemory`], through
//! the public [`Memory`] API (ADR 0040, "Per-user memory").
//!
//! Scopes are every combination of bot (`installation_id`), role
//! (`principal_id`), guild, user and conversation. A generated sequence of
//! remember, record and forget operations runs against a real database
//! seeded with legacy rows (rows with no user, written before memory was
//! per user: inserted straight into the migrated tables), and a reference
//! model predicts what every scope may recall.
//!
//! Invariant, checked after every step for the acting scope and one other
//! scope: recall returns exactly the model's visible set, where
//! - a fact is visible to a scope when it is active and has the same bot,
//!   role and guild, and either the same user or no user (legacy rows are
//!   shared by every user of that bot, role and guild: ADR 0040, "Legacy
//!   rows are kept, read-only");
//! - a message is visible under the same rule and, in addition, only in
//!   the conversation (channel or thread) it was said in.
//!
//! So a recall never returns a fact or message written under another bot
//! or another user. Forget succeeds only on the caller's own active fact,
//! or on a legacy fact when the role is `owner`, and changes no other
//! scope's recall except, for a legacy fact, the other users who shared
//! it. A repeat of a fact corroborates only the caller's own fact, never
//! a legacy one or another user's, and an edit of a recorded message only
//! replaces a row of the same user.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use agentos_memory::{LocalMemory, Memory, MemoryScope, NewFact, Recalled, Turn};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

const BOTS: [&str; 2] = ["bot-a", "bot-b"];
const ROLES: [&str; 2] = ["owner", "member"];
const GUILDS: [Option<&str>; 2] = [None, Some("g1")];
const USERS: [&str; 2] = ["u1", "u2"];
const CONVERSATIONS: [&str; 2] = ["c1", "c2"];
const SCOPES: usize = 32;

/// Scope `index` decoded as (bot, role, guild, user, conversation) indices.
fn parts(index: usize) -> [usize; 5] {
    [
        index & 1,
        (index >> 1) & 1,
        (index >> 2) & 1,
        (index >> 3) & 1,
        (index >> 4) & 1,
    ]
}

fn scope(index: usize) -> MemoryScope {
    let [bot, role, guild, user, conversation] = parts(index);
    MemoryScope {
        installation_id: BOTS[bot].into(),
        principal_id: ROLES[role].into(),
        guild_id: GUILDS[guild].map(str::to_owned),
        user_id: USERS[user].into(),
        conversation: Some(CONVERSATIONS[conversation].into()),
    }
}

/// (bot, role, guild): the part of a scope that rows must share.
fn base(index: usize) -> (usize, usize, usize) {
    let [bot, role, guild, _, _] = parts(index);
    (bot, role, guild)
}

#[derive(Debug, Clone)]
enum Op {
    Remember {
        scope: usize,
        subject: usize,
        value: usize,
    },
    Record {
        scope: usize,
        message: usize,
    },
    /// Forget the `pick`-th known fact (modulo their number).
    Forget {
        scope: usize,
        pick: usize,
    },
}

#[derive(Debug, Clone)]
struct Seed {
    /// Scope whose bot, role, guild and conversation the legacy row uses.
    scope: usize,
    message: bool,
}

#[derive(Debug, Clone)]
struct Case {
    seeds: Vec<Seed>,
    /// Each op with the other scope whose recall is checked after it.
    ops: Vec<(Op, usize)>,
}

fn case() -> impl Strategy<Value = Case> {
    let scope = 0..SCOPES;
    let op = prop_oneof![
        3 => (scope.clone(), 0usize..2, 0usize..2)
            .prop_map(|(scope, subject, value)| Op::Remember { scope, subject, value }),
        3 => (scope.clone(), 0usize..3).prop_map(|(scope, message)| Op::Record { scope, message }),
        2 => (scope.clone(), any::<usize>()).prop_map(|(scope, pick)| Op::Forget { scope, pick }),
    ];
    (
        prop::collection::vec(
            (scope.clone(), any::<bool>()).prop_map(|(scope, message)| Seed { scope, message }),
            0..5,
        ),
        prop::collection::vec((op, scope), 1..40),
    )
        .prop_map(|(seeds, ops)| Case { seeds, ops })
}

#[derive(Debug, Clone)]
struct Fact {
    base: (usize, usize, usize),
    /// `None` for a legacy row.
    user: Option<usize>,
    subject: usize,
    value: usize,
    active: bool,
}

#[derive(Debug, Clone)]
struct Message {
    user: Option<usize>,
    conversation: usize,
    content: String,
}

#[derive(Debug, Default)]
struct Model {
    facts: BTreeMap<String, Fact>,
    /// Keyed by (bot, role, guild) and message id, the table's unique key.
    messages: BTreeMap<((usize, usize, usize), String), Message>,
}

impl Model {
    fn visible(&self, index: usize) -> (BTreeSet<String>, BTreeSet<(String, String)>) {
        let [_, _, _, user, conversation] = parts(index);
        let shares = |row_user: Option<usize>| row_user.is_none_or(|row_user| row_user == user);
        let facts = self
            .facts
            .iter()
            .filter(|(_, fact)| fact.active && fact.base == base(index) && shares(fact.user))
            .map(|(id, _)| id.clone())
            .collect();
        let messages = self
            .messages
            .iter()
            .filter(|((row_base, _), message)| {
                *row_base == base(index)
                    && shares(message.user)
                    && message.conversation == conversation
            })
            .map(|((_, id), message)| (id.clone(), message.content.clone()))
            .collect();
        (facts, messages)
    }
}

fn fact(subject: usize, value: usize) -> NewFact {
    NewFact {
        subject: format!("topic {subject}"),
        kind: "note".into(),
        value: format!("value {value}"),
        importance: 0.5,
        expires_at_ms: None,
        supersedes: None,
    }
}

fn fail<T>(message: String) -> Result<T, TestCaseError> {
    Err(TestCaseError::fail(message))
}

async fn recalled(
    memory: &LocalMemory,
    index: usize,
) -> Result<(BTreeSet<String>, BTreeSet<(String, String)>), TestCaseError> {
    // Every message content holds "note", so the query matches them all;
    // facts are returned without a match. 100 is the recall ceiling, far
    // above what one case writes into one scope.
    let items = memory
        .recall(&scope(index), "note", 100)
        .await
        .map_err(|error| TestCaseError::fail(error.to_string()))?;
    let mut facts = BTreeSet::new();
    let mut messages = BTreeSet::new();
    for item in items {
        match item {
            Recalled::Fact { id, .. } => {
                facts.insert(id);
            }
            Recalled::Message { id, content, .. } => {
                messages.insert((id, content));
            }
        }
    }
    Ok((facts, messages))
}

async fn run(case: Case) -> Result<(), TestCaseError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("memory.sqlite3");
    let memory = LocalMemory::open(&path).await.expect("memory");
    let mut model = Model::default();

    // Legacy rows: no user_id, as the migration leaves rows written
    // before memory was per user.
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display())).expect("url"),
        )
        .await
        .expect("pool");
    for (n, seed) in case.seeds.iter().enumerate() {
        let [bot, role, guild, _, conversation] = parts(seed.scope);
        let guild_id = GUILDS[guild].unwrap_or_default();
        if seed.message {
            // Ids shared with per-user messages, so an edit that wrongly
            // replaced a legacy row would show.
            let id = format!("msg-{}", n % 3);
            let content = format!("note legacy {n}");
            sqlx::query(
                "INSERT OR IGNORE INTO memory_messages
                 (id, installation_id, principal_id, guild_id, session_id, channel_id,
                  author_id, role, content, occurred_at_ms)
                 VALUES (?, ?, ?, ?, 's', ?, 'someone', 'user', ?, 1)",
            )
            .bind(&id)
            .bind(BOTS[bot])
            .bind(ROLES[role])
            .bind(guild_id)
            .bind(CONVERSATIONS[conversation])
            .bind(&content)
            .execute(&pool)
            .await
            .expect("legacy message");
            model
                .messages
                .entry((base(seed.scope), id))
                .or_insert(Message {
                    user: None,
                    conversation,
                    content,
                });
        } else {
            let id = format!("legacy-fact-{n}");
            // Same subject and value as a later per-user fact may have, so
            // a repeat that wrongly corroborated a legacy row would show.
            sqlx::query(
                "INSERT INTO memory_facts
                 (id, installation_id, principal_id, guild_id, subject, kind, value,
                  importance, created_at_ms, updated_at_ms)
                 VALUES (?, ?, ?, ?, 'topic 0', 'note', 'value 0', 0.5, 1, 1)",
            )
            .bind(&id)
            .bind(BOTS[bot])
            .bind(ROLES[role])
            .bind(guild_id)
            .execute(&pool)
            .await
            .expect("legacy fact");
            model.facts.insert(
                id,
                Fact {
                    base: base(seed.scope),
                    user: None,
                    subject: 0,
                    value: 0,
                    active: true,
                },
            );
        }
    }
    pool.close().await;

    for (step, (op, other)) in case.ops.iter().enumerate() {
        let at = format!("step {step} {op:?}");
        let acting = match *op {
            Op::Remember {
                scope: index,
                subject,
                value,
            } => {
                let user = parts(index)[3];
                let existing = model
                    .facts
                    .iter()
                    .find(|(_, fact)| {
                        fact.active
                            && fact.base == base(index)
                            && fact.user == Some(user)
                            && fact.subject == subject
                            && fact.value == value
                    })
                    .map(|(id, _)| id.clone());
                let remembered = memory
                    .remember(&scope(index), &fact(subject, value))
                    .await
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                match existing {
                    Some(id) => {
                        if remembered.status != "corroborated" || remembered.id != id {
                            return fail(format!(
                                "{at}: expected corroboration of {id}, got {} {}",
                                remembered.status, remembered.id
                            ));
                        }
                    }
                    None => {
                        if remembered.status != "active" {
                            return fail(format!(
                                "{at}: expected a new fact, got {} of {} ({:?})",
                                remembered.status,
                                remembered.id,
                                model.facts.get(&remembered.id)
                            ));
                        }
                        model.facts.insert(
                            remembered.id,
                            Fact {
                                base: base(index),
                                user: Some(user),
                                subject,
                                value,
                                active: true,
                            },
                        );
                    }
                }
                index
            }
            Op::Record {
                scope: index,
                message,
            } => {
                let [_, _, _, user, conversation] = parts(index);
                let id = format!("msg-{message}");
                let content = format!("note from scope {index} step {step}");
                memory
                    .record(
                        &scope(index),
                        &Turn {
                            id: id.clone(),
                            session_id: "s".into(),
                            channel_id: CONVERSATIONS[conversation].into(),
                            thread_id: None,
                            author_id: USERS[user].into(),
                            role: "user".into(),
                            content: content.clone(),
                            reply_to_id: None,
                            occurred_at_ms: step as u64,
                        },
                    )
                    .await
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                match model.messages.get_mut(&(base(index), id.clone())) {
                    // An edit replaces the content of the same user's row only.
                    Some(existing) if existing.user == Some(user) => existing.content = content,
                    Some(_) => {}
                    None => {
                        model.messages.insert(
                            (base(index), id),
                            Message {
                                user: Some(user),
                                conversation,
                                content,
                            },
                        );
                    }
                }
                index
            }
            Op::Forget { scope: index, pick } => {
                if model.facts.is_empty() {
                    continue;
                }
                let id = model
                    .facts
                    .keys()
                    .nth(pick % model.facts.len())
                    .expect("fact")
                    .clone();
                let [_, role, _, user, _] = parts(index);
                let target = model.facts.get_mut(&id).expect("fact");
                let allowed = target.active
                    && target.base == base(index)
                    && match target.user {
                        Some(owner) => owner == user,
                        None => ROLES[role] == "owner",
                    };
                let forgotten = memory
                    .forget(&scope(index), &id)
                    .await
                    .map_err(|error| TestCaseError::fail(error.to_string()))?;
                if forgotten != allowed {
                    return fail(format!(
                        "{at}: forget of {id} ({target:?}) returned {forgotten}, expected {allowed}"
                    ));
                }
                if allowed {
                    target.active = false;
                }
                index
            }
        };
        for index in [acting, *other] {
            let got = recalled(&memory, index).await?;
            let expected = model.visible(index);
            if got != expected {
                return fail(format!(
                    "{at}: scope {index} {:?} recalled {got:?}, model {expected:?}",
                    parts(index)
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn recall_and_forget_stay_inside_the_scope() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut runner = TestRunner::new(Config {
        cases: 24,
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(&case(), |case| runtime.block_on(run(case)));
    if let Err(error) = result {
        panic!("{error}");
    }
}
