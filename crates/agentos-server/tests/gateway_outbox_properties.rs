//! Property tests for the gateway outbound queue (`outbox.rs`, ADR 0038)
//! over the real execution store.
//!
//! A generated sequence of enqueues, worker passes (each with a script of
//! send outcomes: success, transient failure, rate limit with a
//! `retry_after`, permanent rejection), crashes in the middle of a send and
//! restarts runs against [`Outbox`] and a fake adapter. A reference model
//! follows every row.
//!
//! Invariants, checked after every step:
//! - A row is in exactly one state, and once `delivered` or `dead` it is
//!   never sent again and never changes.
//! - Stored attempts equal the claims the model counted, and the attempts
//!   whose result the worker saw never exceed the cap (`max_attempts`).
//!   The stricter form, stored attempts within the cap, does not hold
//!   across restarts: see the ignored tests at the end.
//! - A permanent rejection makes the row `dead` after that one attempt.
//! - A restart never loses a row: a `pending` row stays `pending`, and a
//!   row that was `sending` when the process stopped is `pending` again
//!   (at least once).
//! - Due order (what the ADR promises, no more): the worker sends the due
//!   row with the smallest `(next_attempt_ms, id)` first, and a row in
//!   backoff does not block rows behind it, so after a worker pass no
//!   row that was due when the pass began is still `pending`.

use std::collections::VecDeque;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos_gateway::adapter::MessageAdapter;
use agentos_gateway::domain::{
    ConversationAddress, DeliveryReceipt, InteractionId, MessageKind, MessageProvider,
    OutboundMessage, Severity,
};
use agentos_gateway::error::GatewayError;
use agentos_server::ExecutionStore;
use agentos_server::outbox::{Outbox, OutboxPolicy};
use agentos_server::persist::now_ms;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

const MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Sent,
    Transient,
    /// Rate limited; `true` asks for a wait far past the test's end.
    RateLimited(bool),
    Rejected,
}

#[derive(Debug, Clone)]
enum Op {
    Enqueue,
    Drain(Vec<Outcome>),
    /// Claim the next due row (it is now `sending`) and stop the process
    /// before the send result is written.
    CrashMidSend,
    Restart,
}

fn outcome() -> impl Strategy<Value = Outcome> {
    prop_oneof![
        3 => Just(Outcome::Sent),
        3 => Just(Outcome::Transient),
        2 => any::<bool>().prop_map(Outcome::RateLimited),
        1 => Just(Outcome::Rejected),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => Just(Op::Enqueue),
        4 => proptest::collection::vec(outcome(), 0..8).prop_map(Op::Drain),
        2 => Just(Op::CrashMidSend),
        1 => Just(Op::Restart),
    ]
}

/// Sends answer with the scripted outcomes (success once the script is
/// empty). Before answering, each send checks the due order against the
/// store and records which row it was.
#[derive(Default)]
struct Adapter {
    script: Mutex<VecDeque<Outcome>>,
    store: Mutex<Option<Arc<ExecutionStore>>>,
    /// (row id, outcome) per send, in order.
    log: Mutex<Vec<(i64, Outcome)>>,
    violations: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl MessageAdapter for Adapter {
    async fn acknowledge(&self, _interaction: &InteractionId) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn send(&self, message: OutboundMessage) -> Result<DeliveryReceipt, GatewayError> {
        let id: i64 = message.body.parse().expect("row id in body");
        let store = self
            .store
            .lock()
            .expect("store")
            .clone()
            .expect("store set");
        let me = store.get_outbox(id).await.expect("get").expect("row");
        let pending = store
            .list_outbox(Some("pending"), 1000, None)
            .await
            .expect("list");
        if let Some(earlier) = pending
            .iter()
            .find(|row| (row.next_attempt_ms, row.id) < (me.next_attempt_ms, me.id))
        {
            self.violations.lock().expect("violations").push(format!(
                "row {id} (due {}) sent while row {} (due {}) waited",
                me.next_attempt_ms, earlier.id, earlier.next_attempt_ms
            ));
        }
        let outcome = self
            .script
            .lock()
            .expect("script")
            .pop_front()
            .unwrap_or(Outcome::Sent);
        self.log.lock().expect("log").push((id, outcome));
        match outcome {
            Outcome::Sent => Ok(DeliveryReceipt {
                provider: MessageProvider::Discord,
                message_id: format!("d-{id}"),
                updated: false,
            }),
            Outcome::Transient => Err(GatewayError::Delivery("status 502".into())),
            Outcome::RateLimited(long) => Err(GatewayError::RateLimited {
                retry_after: if long {
                    Duration::from_secs(3600)
                } else {
                    Duration::ZERO
                },
            }),
            Outcome::Rejected => Err(GatewayError::Rejected {
                status: 400,
                detail: "Invalid Form Body".into(),
            }),
        }
    }

    async fn update(&self, message: OutboundMessage) -> Result<DeliveryReceipt, GatewayError> {
        self.send(message).await
    }
}

fn message(body: String) -> OutboundMessage {
    OutboundMessage {
        conversation: ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: "app".into(),
            scope_id: None,
            channel_id: "c-1".into(),
            thread_id: None,
        },
        kind: MessageKind::Notice,
        severity: Severity::Failure,
        title: Some("Workflow failed".into()),
        body,
        fields: Vec::new(),
        actions: Vec::new(),
        link: None,
        replaces: None,
        reply_to: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Pending,
    Sending,
    Delivered,
    Dead,
}

impl State {
    fn text(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sending => "sending",
            Self::Delivered => "delivered",
            Self::Dead => "dead",
        }
    }
}

#[derive(Debug, Clone)]
struct Row {
    id: i64,
    state: State,
    /// Claims so far, the store's `attempts`.
    claims: u32,
    /// Sends whose result the worker saw (a crash cuts a claim short).
    sends: u32,
}

/// Which attempt count the cap bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cap {
    /// Stored attempts, which also count claims a crash cut short.
    Stored,
    /// Sends whose result the worker saw.
    Observed,
}

async fn open_pool(path: &Path) -> SqlitePool {
    let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
        .expect("options")
        .journal_mode(SqliteJournalMode::Wal)
        .create_if_missing(true)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5));
    SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("pool")
}

fn policy() -> OutboxPolicy {
    // A zero base makes a transient failure due again at once, so one
    // worker pass retries it up to the cap.
    OutboxPolicy {
        base: Duration::ZERO,
        max_attempts: MAX_ATTEMPTS,
        poll: Duration::from_millis(10),
        ..OutboxPolicy::default()
    }
}

fn fail(message: String) -> Result<(), TestCaseError> {
    Err(TestCaseError::fail(message))
}

async fn run(ops: Vec<Op>, cap: Cap) -> Result<(), TestCaseError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("outbox.sqlite3");
    let mut pool = open_pool(&path).await;
    let mut store = Arc::new(
        ExecutionStore::with_pool(pool.clone())
            .await
            .expect("store"),
    );
    let mut outbox = Outbox::new(store.clone(), policy());
    let adapter = Adapter::default();
    *adapter.store.lock().expect("store") = Some(store.clone());
    let mut rows: Vec<Row> = Vec::new();

    for (step, op) in ops.iter().enumerate() {
        let at = format!("step {step} {op:?}");
        match op {
            Op::Enqueue => {
                // The body names the row; ids are assigned in order.
                let id = rows.last().map_or(1, |row| row.id + 1);
                let stored = outbox
                    .enqueue("attention", &message(id.to_string()))
                    .await
                    .expect("enqueue");
                if stored != id {
                    return fail(format!("{at}: row id {stored}, expected {id}"));
                }
                rows.push(Row {
                    id,
                    state: State::Pending,
                    claims: 0,
                    sends: 0,
                });
            }
            Op::Drain(script) => {
                *adapter.script.lock().expect("script") = script.iter().copied().collect();
                adapter.log.lock().expect("log").clear();
                let started = now_ms();
                outbox.drain(&adapter).await;
                let log = std::mem::take(&mut *adapter.log.lock().expect("log"));
                for (id, outcome) in log {
                    let row = rows.iter_mut().find(|row| row.id == id).expect("model row");
                    if row.state != State::Pending {
                        return fail(format!("{at}: row {id} sent while {:?}", row.state));
                    }
                    row.claims += 1;
                    row.sends += 1;
                    row.state = match outcome {
                        Outcome::Sent => State::Delivered,
                        Outcome::Rejected => State::Dead,
                        Outcome::Transient | Outcome::RateLimited(_)
                            if row.claims >= MAX_ATTEMPTS =>
                        {
                            State::Dead
                        }
                        Outcome::Transient | Outcome::RateLimited(_) => State::Pending,
                    };
                }
                // A row can only wait at the cap when every one of its
                // claims was cut short by a crash. The worker claims it,
                // gives it up without sending and does not count that
                // claim, so it never shows in the send log.
                for row in &mut rows {
                    if row.state == State::Pending && row.claims >= MAX_ATTEMPTS {
                        row.state = State::Dead;
                    }
                }
                let stuck: Vec<i64> = store
                    .list_outbox(Some("pending"), 1000, None)
                    .await
                    .expect("list")
                    .into_iter()
                    .filter(|row| row.next_attempt_ms <= started)
                    .map(|row| row.id)
                    .collect();
                if !stuck.is_empty() {
                    return fail(format!(
                        "{at}: rows {stuck:?} were due and are still pending"
                    ));
                }
            }
            Op::CrashMidSend => {
                // The worker's own claim: a row already at the cap is given
                // up instead of being claimed once more.
                use agentos_server::persist::OutboxClaim;
                let claimed = store
                    .claim_outbox_within(now_ms(), MAX_ATTEMPTS)
                    .await
                    .expect("claim");
                let (id, given_up) = match claimed {
                    Some(OutboxClaim::Send(claimed)) => (claimed.id, false),
                    Some(OutboxClaim::GivenUp(id)) => (id, true),
                    None => (0, false),
                };
                if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
                    if row.state != State::Pending {
                        return fail(format!(
                            "{at}: claimed row {} while {:?}",
                            row.id, row.state
                        ));
                    }
                    if given_up != (row.claims >= MAX_ATTEMPTS) {
                        return fail(format!(
                            "{at}: row {} given up = {given_up} after {} claims",
                            row.id, row.claims
                        ));
                    }
                    if given_up {
                        row.state = State::Dead;
                    } else {
                        row.claims += 1;
                        row.state = State::Sending;
                    }
                }
            }
            Op::Restart => {}
        }
        if matches!(op, Op::CrashMidSend | Op::Restart) {
            drop(outbox);
            *adapter.store.lock().expect("store") = None;
            drop(store);
            pool.close().await;
            for row in &mut rows {
                if row.state == State::Sending {
                    row.state = State::Pending;
                }
            }
            pool = open_pool(&path).await;
            store = Arc::new(
                ExecutionStore::with_pool(pool.clone())
                    .await
                    .expect("reopen"),
            );
            outbox = Outbox::new(store.clone(), policy());
            *adapter.store.lock().expect("store") = Some(store.clone());
        }

        if let Some(violation) = adapter.violations.lock().expect("violations").first() {
            return fail(format!("{at}: due order broken: {violation}"));
        }
        let stored = store.list_outbox(None, 1000, None).await.expect("list");
        if stored.len() != rows.len() {
            return fail(format!(
                "{at}: {} rows stored, model has {}",
                stored.len(),
                rows.len()
            ));
        }
        for row in &rows {
            let Some(found) = stored.iter().find(|stored| stored.id == row.id) else {
                return fail(format!("{at}: row {} lost", row.id));
            };
            if found.state != row.state.text() || found.attempts != row.claims {
                return fail(format!(
                    "{at}: row {} is {} after {} attempts, model {} after {}",
                    row.id,
                    found.state,
                    found.attempts,
                    row.state.text(),
                    row.claims
                ));
            }
            let attempts = match cap {
                Cap::Stored => found.attempts,
                Cap::Observed => row.sends,
            };
            if attempts > MAX_ATTEMPTS {
                return fail(format!(
                    "{at}: row {} has {attempts} attempts ({cap:?}), over the cap of {MAX_ATTEMPTS}",
                    row.id
                ));
            }
            if (found.state == "delivered") != found.delivered_ms.is_some() {
                return fail(format!(
                    "{at}: row {} is {} with delivered_ms {:?}",
                    row.id, found.state, found.delivered_ms
                ));
            }
        }
    }
    drop(outbox);
    drop(store);
    pool.close().await;
    Ok(())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

fn check(cap: Cap) {
    let runtime = runtime();
    let mut runner = TestRunner::new(Config {
        cases: 24,
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(&proptest::collection::vec(op(), 1..32), |ops| {
        runtime.block_on(run(ops, cap))
    });
    if let Err(error) = result {
        panic!("{error}");
    }
}

/// At least once, terminal states final, permanent rejections dead at
/// once, restarts lose nothing, due order kept, and no more sends with a
/// seen result than the cap.
#[test]
fn outbox_rows_are_delivered_at_least_once_within_the_attempt_cap() {
    check(Cap::Observed);
}

/// The same, with the cap on stored attempts.
///
/// This once failed: a claim counts an attempt, and recovery turns a
/// `sending` row back into `pending` without looking at the cap, so every
/// restart that cut a send short bought the row one more claim. A row
/// whose send stops the process was claimed forever. The worker now gives
/// up a row it claims past the cap, without sending it.
/// Minimal counterexample: `restarts_during_sends_stay_within_the_attempt_cap`.
#[test]
fn outbox_stored_attempts_never_exceed_the_cap() {
    check(Cap::Stored);
}

/// Minimal counterexample for the ignored property above: one row, three
/// restarts while it is `sending` (cap 3), then a worker pass. The row is
/// claimed a fourth time and stored with 4 attempts.
#[test]
fn restarts_during_sends_stay_within_the_attempt_cap() {
    let ops = vec![
        Op::Enqueue,
        Op::CrashMidSend,
        Op::CrashMidSend,
        Op::CrashMidSend,
        Op::Drain(Vec::new()),
    ];
    if let Err(error) = runtime().block_on(run(ops, Cap::Stored)) {
        panic!("{error}");
    }
}
