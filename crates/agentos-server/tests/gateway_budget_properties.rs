//! Model-based property test for the token usage ledger and the budget
//! decision made before a chat turn (`budgets.rs`, ledger tables in
//! `persist.rs`).
//!
//! A generated sequence of turns across three bots, five callers and
//! several UTC days runs against the real SQLite store with an injected
//! clock, and against a `HashMap` reference model. The limits are
//! generated per case; any of them may be off. "Restart" opens the store
//! again on the same file.
//!
//! Invariants checked at every turn:
//! - Admission: a turn is admitted iff every limit that applies to it is
//!   above the tokens the model holds for that day. The owner is not held
//!   to the per-user limit when `owner_exempt` is set; the per-bot and
//!   global limits apply to everyone.
//! - The refusing limit is the widest one reached (global, bot, user).
//! - Notice: a refused person is told on the first refusal of a day with
//!   one bot and never again that day; a peer bot is never told.
//! - Totals: every day's ledger rows equal the model, so a refused turn
//!   adds nothing, days do not leak into each other and a restart loses
//!   nothing.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agentos_server::ExecutionStore;
use agentos_server::budgets::{
    Admission, Bucket, BudgetSettings, Budgets, UsageAccount, next_reset_ms, utc_day,
};
use agentos_server::quiet_hours::Clock;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

const BOTS: [&str; 3] = ["orbi", "zorp", "mira"];
/// `(Discord user id, principal)`. The last two are peer bots, which
/// share one ledger row per bot.
const CALLERS: [(&str, &str); 5] = [
    ("101", "member"),
    ("102", "member"),
    ("201", "operator"),
    ("901", "peer"),
    ("902", "peer"),
];
/// 2026-03-01T00:00:00Z.
const START_MS: u64 = 1_772_323_200_000;
const HOUR_MS: u64 = 3_600_000;

#[derive(Debug, Clone)]
enum Op {
    Turn {
        bot: usize,
        caller: usize,
        input: u64,
        output: u64,
    },
    /// Moves the clock forward; a few of these cross UTC midnight.
    Advance {
        ms: u64,
    },
    Restart,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        12 => (0..BOTS.len(), 0..CALLERS.len(), 0u64..60, 0u64..60).prop_map(
            |(bot, caller, input, output)| Op::Turn { bot, caller, input, output }
        ),
        2 => (1u64..=9 * HOUR_MS).prop_map(|ms| Op::Advance { ms }),
        1 => Just(Op::Restart),
    ]
}

fn limits() -> impl Strategy<Value = BudgetSettings> {
    (
        proptest::option::weighted(0.7, 1u64..300),
        proptest::option::weighted(0.7, 1u64..150),
        proptest::option::weighted(0.7, 1u64..600),
        any::<bool>(),
    )
        .prop_map(|(per_bot, per_user, global, owner_exempt)| BudgetSettings {
            daily_tokens_per_bot: per_bot,
            daily_tokens_per_user: per_user,
            daily_tokens_global: global,
            max_tokens_per_turn: None,
            owner_exempt,
        })
}

struct TestClock(AtomicU64);

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// `(input tokens, output tokens, turns)` per `(day, bot, subject)`.
type Ledger = HashMap<(String, String, String), (u64, u64, u64)>;

#[derive(Default)]
struct Model {
    ledger: Ledger,
    /// `(day, bot, subject)` already told about a refusal.
    told: HashSet<(String, String, String)>,
}

impl Model {
    fn used(&self, day: &str, keep: impl Fn(&str, &str) -> bool) -> u64 {
        self.ledger
            .iter()
            .filter(|((row_day, bot, subject), _)| row_day == day && keep(bot, subject))
            .map(|(_, (input, output, _))| input + output)
            .sum()
    }

    /// The limit that refuses this turn, widest first; `None` admits it.
    fn refusal(
        &self,
        limits: &BudgetSettings,
        day: &str,
        bot: &str,
        subject: &str,
        principal: &str,
    ) -> Option<Bucket> {
        let global = self.used(day, |_, _| true);
        let of_bot = self.used(day, |row_bot, _| row_bot == bot);
        let of_subject = self.used(day, |row_bot, row_subject| {
            row_bot == bot && row_subject == subject
        });
        let exempt = limits.owner_exempt && principal == "operator";
        if limits.daily_tokens_global.is_some_and(|max| global >= max) {
            Some(Bucket::Global)
        } else if limits.daily_tokens_per_bot.is_some_and(|max| of_bot >= max) {
            Some(Bucket::Bot)
        } else if !exempt
            && limits
                .daily_tokens_per_user
                .is_some_and(|max| of_subject >= max)
        {
            Some(Bucket::User)
        } else {
            None
        }
    }
}

async fn open(path: &Path) -> Result<Arc<ExecutionStore>, TestCaseError> {
    ExecutionStore::open(path)
        .await
        .map(Arc::new)
        .map_err(TestCaseError::fail)
}

async fn run(limits: BudgetSettings, ops: Vec<Op>) -> Result<(), TestCaseError> {
    let dir = tempfile::tempdir().map_err(|error| TestCaseError::fail(error.to_string()))?;
    let path = dir.path().join("db.sqlite3");
    let clock = Arc::new(TestClock(AtomicU64::new(START_MS)));
    let mut store = open(&path).await?;
    let mut budgets = Budgets::with_clock(limits.clone(), store.clone(), clock.clone());
    let mut model = Model::default();
    let mut days: HashSet<String> = HashSet::new();

    for (step, op) in ops.into_iter().enumerate() {
        match op {
            Op::Advance { ms } => {
                clock.0.fetch_add(ms, Ordering::SeqCst);
            }
            Op::Restart => {
                drop(budgets);
                drop(store);
                store = open(&path).await?;
                budgets = Budgets::with_clock(limits.clone(), store.clone(), clock.clone());
            }
            Op::Turn {
                bot,
                caller,
                input,
                output,
            } => {
                let now = clock.now_ms();
                let day = utc_day(now);
                days.insert(day.clone());
                let (user_id, principal) = CALLERS[caller];
                let account = UsageAccount::for_caller(BOTS[bot], user_id, principal);
                let key = (day.clone(), account.bot_id.clone(), account.subject.clone());
                let expected =
                    model.refusal(&limits, &day, &account.bot_id, &account.subject, principal);
                let admission = budgets.admit(&account, principal).await;
                match (expected, admission) {
                    (None, Admission::Admitted) => {
                        store
                            .record_usage(&day, &account, input, output)
                            .await
                            .map_err(TestCaseError::fail)?;
                        let row = model.ledger.entry(key).or_default();
                        row.0 += input;
                        row.1 += output;
                        row.2 += 1;
                    }
                    (
                        Some(bucket),
                        Admission::Refused {
                            bucket: refused_by,
                            notify,
                            resets_at_ms,
                        },
                    ) => {
                        prop_assert_eq!(refused_by, bucket, "step {}: wrong limit", step);
                        prop_assert_eq!(resets_at_ms, next_reset_ms(now));
                        prop_assert!(resets_at_ms > now && utc_day(resets_at_ms) != day);
                        let first = principal != "peer" && model.told.insert(key);
                        prop_assert_eq!(
                            notify,
                            first,
                            "step {}: notice for {:?} on {}",
                            step,
                            account,
                            day
                        );
                    }
                    (expected, admission) => {
                        return Err(TestCaseError::fail(format!(
                            "step {step}: {account:?} ({principal}) on {day}: the model says \
                             {expected:?}, the store says {admission:?}"
                        )));
                    }
                }
            }
        }

        // Totals: every day seen so far equals the model, row for row.
        let mut stored = Ledger::new();
        for day in &days {
            for row in store.usage_rows(day).await.map_err(TestCaseError::fail)? {
                stored.insert(
                    (day.clone(), row.bot_id, row.subject),
                    (row.input_tokens, row.output_tokens, row.turns),
                );
            }
        }
        prop_assert_eq!(&stored, &model.ledger, "step {}: ledger differs", step);
    }
    Ok(())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

#[test]
fn a_turn_is_admitted_iff_every_applicable_bucket_is_under_its_limit() {
    let runtime = runtime();
    let mut runner = TestRunner::new(Config {
        cases: 48,
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(
        &(limits(), proptest::collection::vec(op(), 1..80)),
        |(limits, ops)| runtime.block_on(run(limits, ops)),
    );
    if let Err(error) = result {
        panic!("{error}");
    }
}

/// With no limit set, nothing is ever refused, whatever was used.
#[test]
fn without_limits_every_turn_is_admitted() {
    let runtime = runtime();
    let mut runner = TestRunner::new(Config {
        cases: 16,
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(&proptest::collection::vec(op(), 1..80), |ops| {
        runtime.block_on(run(BudgetSettings::default(), ops))
    });
    if let Err(error) = result {
        panic!("{error}");
    }
}
