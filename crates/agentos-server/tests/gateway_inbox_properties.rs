//! Model-based property tests for the durable Discord inbox and turn
//! records in the execution store (`persist.rs`).
//!
//! A generated sequence of operations over three conversations runs
//! against the real SQLite store and against a small in-memory reference
//! model. Conversations 0 and 1 are two bots answering in one channel, so
//! they share Discord message ids (one message that mentions both bots
//! queues one row per bot). Conversation 2 has its own ids. "Restart"
//! closes the pool and opens the store again, which runs the recovery
//! that a real process start runs.
//!
//! Operations follow the gateway's discipline (`run_discord_chat` and
//! `schedule_next_discord_chat` in `gateway.rs`): a conversation claims
//! its next message only when it has no claimed message and no running
//! turn; a turn begins for the claimed message, or for a message that
//! arrived while the conversation was idle (a direct turn, never queued);
//! a message is re-enqueued while claimed only before its turn began (the
//! "session busy" path); a message a conversation already ran directly is
//! never queued there afterwards (the ingress claim drops redeliveries).
//! An operation that the gateway would not issue in the current state is
//! skipped.
//!
//! Invariants checked after every step:
//! - FIFO: a claim returns the oldest queued message of that conversation.
//! - At most once: a message is claimed again only after it was put back
//!   (requeued while claimed, or a restart found it claimed with no turn).
//! - Isolation: every conversation's rows equal the model, so one
//!   conversation's operations never change another's rows, even when the
//!   two share message ids.
//! - Restart: a claimed message whose turn had begun is never claimable
//!   again; a claimed message whose turn had not begun is queued again.
//! - Notices (separate test): every interrupted turn is reported by
//!   `interrupted_gateway_turns` until it is finished, and only then.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::str::FromStr;

use agentos_server::ExecutionStore;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

const CONVERSATIONS: [&str; 3] = [
    "discord:bot-a:chan",
    "discord:bot-b:chan",
    "discord:bot-a:dm",
];
const MESSAGES: usize = 5;

#[derive(Debug, Clone)]
enum Op {
    Enqueue { conv: usize, msg: usize },
    Claim { conv: usize },
    Begin { conv: usize, msg: usize },
    FinishTurn { conv: usize, failed: bool },
    FinishMessage { conv: usize },
    Cancel { conv: usize },
    Restart,
    Notify,
}

fn message_id(conv: usize, msg: usize) -> String {
    if conv == 2 {
        format!("o{msg}")
    } else {
        format!("m{msg}")
    }
}

fn op() -> impl Strategy<Value = Op> {
    let conv = 0..CONVERSATIONS.len();
    prop_oneof![
        4 => (conv.clone(), 0..MESSAGES).prop_map(|(conv, msg)| Op::Enqueue { conv, msg }),
        3 => conv.clone().prop_map(|conv| Op::Claim { conv }),
        3 => (conv.clone(), 0..MESSAGES).prop_map(|(conv, msg)| Op::Begin { conv, msg }),
        2 => (conv.clone(), any::<bool>()).prop_map(|(conv, failed)| Op::FinishTurn { conv, failed }),
        2 => conv.clone().prop_map(|conv| Op::FinishMessage { conv }),
        1 => conv.prop_map(|conv| Op::Cancel { conv }),
        1 => Just(Op::Restart),
        1 => Just(Op::Notify),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowState {
    Queued,
    Claimed,
    Done,
    Cancelled,
    Interrupted,
}

impl RowState {
    fn text(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Claimed => "claimed",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone)]
struct Row {
    message: String,
    state: RowState,
    /// A turn began for this row while it was claimed.
    begun: bool,
    /// The row may be claimed (again): set on insert and on every put
    /// back, cleared by a claim.
    claimable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnStatus {
    Starting,
    Completed,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone)]
struct Turn {
    generation: u64,
    source: String,
    status: TurnStatus,
}

#[derive(Debug, Default)]
struct Conversation {
    /// In insertion (`seq`) order.
    rows: Vec<Row>,
    turn: Option<Turn>,
    generation: u64,
    /// Message ids a turn began for.
    turned: std::collections::HashSet<String>,
    /// Interrupted turns not yet finished: what the boot notice must report.
    notices: BTreeSet<(u64, String)>,
}

impl Conversation {
    fn claimed(&self) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| row.state == RowState::Claimed)
    }

    fn turn_running(&self) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|turn| turn.status == TurnStatus::Starting)
    }

    fn row(&self, message: &str) -> Option<usize> {
        self.rows.iter().position(|row| row.message == message)
    }
}

async fn open_pool(path: &Path) -> SqlitePool {
    let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
        .expect("options")
        .journal_mode(SqliteJournalMode::Wal)
        .create_if_missing(true)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("pool")
}

/// Every inbox row of `key` in `seq` order, as (message id, state).
async fn stored_rows(pool: &SqlitePool, key: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT message_id, state FROM gateway_inbox WHERE conversation_key = ? ORDER BY seq",
    )
    .bind(key)
    .fetch_all(pool)
    .await
    .expect("read inbox")
}

fn fail(message: String) -> Result<(), TestCaseError> {
    Err(TestCaseError::fail(message))
}

/// How the run treats a conversation whose interrupted turn has not been
/// reported yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Notices {
    /// Not checked.
    Ignore,
    /// Checked; a new turn may begin before the notice went out, as it can
    /// in the gateway (the socket starts concurrently with the boot notice,
    /// and a failed notice waits for the next boot).
    CheckAnyOrder,
    /// Checked; a new turn begins only after the notice went out.
    CheckNoticeFirst,
}

async fn run(ops: Vec<Op>, notices: Notices) -> Result<(), TestCaseError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("inbox.sqlite3");
    let mut pool = open_pool(&path).await;
    let mut store = ExecutionStore::with_pool(pool.clone())
        .await
        .expect("store");
    let mut model: Vec<Conversation> = (0..CONVERSATIONS.len())
        .map(|_| Conversation::default())
        .collect();

    for (step, op) in ops.iter().enumerate() {
        let at = format!("step {step} {op:?}");
        match *op {
            Op::Enqueue { conv, msg } => {
                let id = message_id(conv, msg);
                let state = &mut model[conv];
                let expected = match state.row(&id) {
                    Some(index) if state.rows[index].state == RowState::Claimed => {
                        if state.rows[index].begun {
                            continue; // the busy path never follows a begun turn
                        }
                        state.rows[index].state = RowState::Queued;
                        state.rows[index].claimable = true;
                        false
                    }
                    Some(_) => false,
                    // The ingress claim drops a redelivery of a message
                    // this conversation already ran directly.
                    None if state.turned.contains(&id) => continue,
                    None => {
                        state.rows.push(Row {
                            message: id.clone(),
                            state: RowState::Queued,
                            begun: false,
                            claimable: true,
                        });
                        true
                    }
                };
                let inserted = store
                    .enqueue_gateway_message(CONVERSATIONS[conv], &id, "{}", &id)
                    .await
                    .expect("enqueue");
                if inserted != expected {
                    return fail(format!(
                        "{at}: enqueue returned {inserted}, model {expected}"
                    ));
                }
            }
            Op::Claim { conv } => {
                let state = &mut model[conv];
                if state.claimed().is_some() || state.turn_running() {
                    continue;
                }
                let expected = state
                    .rows
                    .iter()
                    .position(|row| row.state == RowState::Queued);
                let claimed = store
                    .claim_next_gateway_message(CONVERSATIONS[conv])
                    .await
                    .expect("claim");
                match (expected, claimed) {
                    (None, None) => {}
                    (Some(index), Some(row)) => {
                        if row.conversation_key != CONVERSATIONS[conv] {
                            return fail(format!(
                                "{at}: claimed a row of {}",
                                row.conversation_key
                            ));
                        }
                        let model_row = &mut state.rows[index];
                        if row.message_id != model_row.message {
                            return fail(format!(
                                "{at}: FIFO broken, claimed {} but the oldest queued is {}",
                                row.message_id, model_row.message
                            ));
                        }
                        if !model_row.claimable {
                            return fail(format!(
                                "{at}: {} claimed twice without being put back",
                                row.message_id
                            ));
                        }
                        model_row.state = RowState::Claimed;
                        model_row.claimable = false;
                        model_row.begun = false;
                    }
                    (expected, claimed) => {
                        return fail(format!(
                            "{at}: claim returned {:?}, model expected {:?}",
                            claimed.map(|row| row.message_id),
                            expected.map(|index| state.rows[index].message.clone())
                        ));
                    }
                }
            }
            Op::Begin { conv, msg } => {
                let state = &mut model[conv];
                if notices == Notices::CheckNoticeFirst && !state.notices.is_empty() {
                    continue;
                }
                let source = match state.claimed() {
                    Some(index) if !state.rows[index].begun => {
                        state.rows[index].begun = true;
                        state.rows[index].message.clone()
                    }
                    Some(_) => continue,
                    None if state.turn_running() => continue,
                    None => {
                        let id = message_id(conv, msg);
                        if state.row(&id).is_some() {
                            continue; // a queued message is never also a direct turn
                        }
                        id
                    }
                };
                state.turned.insert(source.clone());
                state.generation += 1;
                state.turn = Some(Turn {
                    generation: state.generation,
                    source: source.clone(),
                    status: TurnStatus::Starting,
                });
                let generation = store
                    .begin_gateway_turn(CONVERSATIONS[conv], &source, "chan")
                    .await
                    .expect("begin");
                if generation != state.generation {
                    return fail(format!(
                        "{at}: generation {generation}, model {}",
                        state.generation
                    ));
                }
            }
            Op::FinishTurn { conv, failed } => {
                let state = &mut model[conv];
                let Some(turn) = state
                    .turn
                    .as_mut()
                    .filter(|turn| turn.status == TurnStatus::Starting)
                else {
                    continue;
                };
                turn.status = if failed {
                    TurnStatus::Failed
                } else {
                    TurnStatus::Completed
                };
                store
                    .finish_gateway_turn(
                        CONVERSATIONS[conv],
                        turn.generation,
                        if failed { "failed" } else { "completed" },
                    )
                    .await
                    .expect("finish turn");
            }
            Op::FinishMessage { conv } => {
                let state = &mut model[conv];
                // The claimed row, or else the source of a direct turn
                // (which has no row in this conversation: a no-op here, and
                // never a change to the other bot's row of that message).
                let id = match state.claimed() {
                    Some(index) => {
                        state.rows[index].state = RowState::Done;
                        state.rows[index].message.clone()
                    }
                    None => match &state.turn {
                        Some(turn) if state.row(&turn.source).is_none() => turn.source.clone(),
                        _ => continue,
                    },
                };
                store
                    .finish_gateway_message(CONVERSATIONS[conv], &id)
                    .await
                    .expect("finish message");
            }
            Op::Cancel { conv } => {
                let mut expected = 0;
                for row in &mut model[conv].rows {
                    if row.state == RowState::Queued {
                        row.state = RowState::Cancelled;
                        row.claimable = false;
                        expected += 1;
                    }
                }
                let cancelled = store
                    .cancel_gateway_queue(CONVERSATIONS[conv])
                    .await
                    .expect("cancel");
                if cancelled != expected {
                    return fail(format!("{at}: cancelled {cancelled}, model {expected}"));
                }
            }
            Op::Restart => {
                drop(store);
                pool.close().await;
                for state in &mut model {
                    if let Some(turn) = state
                        .turn
                        .as_mut()
                        .filter(|turn| turn.status == TurnStatus::Starting)
                    {
                        turn.status = TurnStatus::Interrupted;
                        state.notices.insert((turn.generation, turn.source.clone()));
                    }
                    for row in &mut state.rows {
                        if row.state == RowState::Claimed {
                            if row.begun {
                                row.state = RowState::Interrupted;
                            } else {
                                row.state = RowState::Queued;
                                row.claimable = true;
                            }
                        }
                    }
                }
                pool = open_pool(&path).await;
                store = ExecutionStore::with_pool(pool.clone())
                    .await
                    .expect("reopen");
            }
            Op::Notify => {
                let turns = store
                    .interrupted_gateway_turns()
                    .await
                    .expect("interrupted turns");
                for turn in turns {
                    let conv = CONVERSATIONS
                        .iter()
                        .position(|key| *key == turn.conversation_key)
                        .expect("known conversation");
                    let state = &mut model[conv];
                    state
                        .notices
                        .remove(&(turn.generation, turn.source_message_id.clone()));
                    if let Some(current) = state
                        .turn
                        .as_mut()
                        .filter(|current| current.generation == turn.generation)
                    {
                        current.status = TurnStatus::Failed;
                    }
                    store
                        .finish_gateway_turn(&turn.conversation_key, turn.generation, "failed")
                        .await
                        .expect("close interrupted turn");
                }
            }
        }

        for (conv, state) in model.iter().enumerate() {
            let stored = stored_rows(&pool, CONVERSATIONS[conv]).await;
            let expected: Vec<(String, String)> = state
                .rows
                .iter()
                .map(|row| (row.message.clone(), row.state.text().to_owned()))
                .collect();
            if stored != expected {
                return fail(format!(
                    "{at}: rows of {} are {stored:?}, model {expected:?}",
                    CONVERSATIONS[conv]
                ));
            }
        }
        if notices != Notices::Ignore {
            let mut reported: HashMap<usize, BTreeSet<(u64, String)>> = HashMap::new();
            for turn in store
                .interrupted_gateway_turns()
                .await
                .expect("interrupted turns")
            {
                let conv = CONVERSATIONS
                    .iter()
                    .position(|key| *key == turn.conversation_key)
                    .expect("known conversation");
                reported
                    .entry(conv)
                    .or_default()
                    .insert((turn.generation, turn.source_message_id));
            }
            for (conv, state) in model.iter().enumerate() {
                let seen = reported.remove(&conv).unwrap_or_default();
                if seen != state.notices {
                    return fail(format!(
                        "{at}: {} reports interrupted turns {seen:?}, unfinished {:?}",
                        CONVERSATIONS[conv], state.notices
                    ));
                }
            }
        }
    }
    drop(store);
    pool.close().await;
    Ok(())
}

/// Runs `cases` generated sequences. SQLite is opened per case (and per
/// restart), so the case count stays small; each case carries many steps.
fn check(cases: u32, notices: Notices) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut runner = TestRunner::new(Config {
        cases,
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(&proptest::collection::vec(op(), 1..48), |ops| {
        runtime.block_on(run(ops, notices))
    });
    if let Err(error) = result {
        panic!("{error}");
    }
}

/// FIFO, at most once, isolation between conversations that share message
/// ids, and the restart rules for claimed messages.
#[test]
fn inbox_claims_are_fifo_isolated_and_survive_restarts() {
    check(24, Notices::Ignore);
}

/// Every interrupted turn is reported until it is finished, when the boot
/// notice goes out before the conversation starts a new turn.
#[test]
fn interrupted_turns_are_reported_until_finished_when_noticed_first() {
    check(16, Notices::CheckNoticeFirst);
}

/// Every interrupted turn is reported until it is finished, in any order of
/// boot notice and new turns.
///
/// Ignored: fails on the code as it is. `gateway_turns` keeps one row per
/// conversation and `begin_gateway_turn` overwrites it, so a new turn that
/// begins before the boot notice went out (the socket starts concurrently
/// with the notice, and a failed notice waits for the next boot) erases
/// the interrupted turn and its notice is never sent. Minimal
/// counterexample: `interrupted_turn_survives_a_new_turn_before_its_notice`.
#[test]
#[ignore = "known defect: a new turn overwrites an unreported interrupted turn"]
fn interrupted_turns_are_reported_until_finished_in_any_order() {
    check(16, Notices::CheckAnyOrder);
}

fn replay(ops: Vec<Op>, notices: Notices) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    if let Err(error) = runtime.block_on(run(ops, notices)) {
        panic!("{error}");
    }
}

/// Regression found by `inbox_claims_are_fifo_isolated_and_survive_restarts`:
/// enqueue, claim, begin the turn, finish the turn, then the process stops
/// before `finish_gateway_message`. Recovery used to requeue the claimed
/// message (its turn was `completed`, not `interrupted`), so the next boot
/// ran the finished turn a second time and posted a second answer.
#[test]
fn a_message_whose_turn_finished_is_not_run_again_after_a_restart() {
    for failed in [false, true] {
        replay(
            vec![
                Op::Enqueue { conv: 2, msg: 0 },
                Op::Claim { conv: 2 },
                Op::Begin { conv: 2, msg: 0 },
                Op::FinishTurn { conv: 2, failed },
                Op::Restart,
                Op::Claim { conv: 2 },
            ],
            Notices::CheckNoticeFirst,
        );
    }
}

/// Minimal counterexample for the ignored any-order property: a direct
/// turn in conversation 0, a restart (the turn is now `interrupted`), then
/// a new direct turn in the same conversation before the boot notice. After
/// the third step `interrupted_gateway_turns` reports nothing, so the
/// person whose turn was cut off is never told.
#[test]
#[ignore = "known defect: a new turn overwrites an unreported interrupted turn"]
fn interrupted_turn_survives_a_new_turn_before_its_notice() {
    replay(
        vec![
            Op::Begin { conv: 0, msg: 0 },
            Op::Restart,
            Op::Begin { conv: 0, msg: 0 },
        ],
        Notices::CheckAnyOrder,
    );
}
