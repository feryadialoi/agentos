//! Property test for reminder delivery backoff (`reminders.rs`:
//! `retry_delay_ms` through `mark_failed` and `due`), public API only.
//!
//! Invariant: after the n-th failed delivery at time `t` a reminder is
//! not due before `t + min(20 s * 2^(n-1), 1 h)` and is due from then on;
//! the 10th failure makes it `dead` (and `mark_failed` says so), and a
//! dead reminder is never due again.
//!
//! One database for the whole run (SQLite per case would be slow); each
//! case uses its own user and cancels its reminder at the end, so `due`
//! only ever sees the case's own row.

use std::sync::atomic::{AtomicU64, Ordering};

use agentos_server::reminders::ReminderStore;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

const MAX_ATTEMPTS: u32 = 10;

fn delay_ms(attempts: u32) -> i64 {
    (20_000_i64 << (attempts - 1).min(20)).min(3_600_000)
}

#[test]
fn reminder_backoff_doubles_to_the_cap_and_dies_after_ten_failures() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let store = runtime
        .block_on(ReminderStore::open(&dir.path().join("reminders.sqlite3")))
        .expect("store");
    let next_user = AtomicU64::new(0);
    let mut runner = TestRunner::new(Config {
        cases: 64,
        failure_persistence: None,
        ..Config::default()
    });
    // Gaps (ms) between failed deliveries; a failure happens no earlier
    // than the reminder is due again, as the dispatcher only sends due rows.
    let strategy = proptest::collection::vec(0i64..5_000_000, 1..14);
    let result = runner.run(&strategy, |gaps| {
        runtime.block_on(async {
            let user = format!("u{}", next_user.fetch_add(1, Ordering::Relaxed));
            let id = store
                .add(&user, "", "chan", "stretch", 0)
                .await
                .map_err(TestCaseError::fail)?;
            let due_ids = |now: i64| {
                let store = &store;
                async move {
                    store
                        .due(now)
                        .await
                        .map(|rows| rows.into_iter().map(|row| row.id).collect::<Vec<_>>())
                        .map_err(TestCaseError::fail)
                }
            };
            let mut now = 1_000_000_i64;
            let mut dead = false;
            for (index, gap) in gaps.iter().enumerate() {
                let attempts = index as u32 + 1;
                if dead {
                    prop_assert!(due_ids(now + gap).await?.is_empty(), "dead reminder is due");
                    break;
                }
                now += gap;
                let became_dead = store
                    .mark_failed(id, now)
                    .await
                    .map_err(TestCaseError::fail)?;
                prop_assert_eq!(
                    became_dead,
                    attempts >= MAX_ATTEMPTS,
                    "attempt {}",
                    attempts
                );
                dead = became_dead;
                if dead {
                    prop_assert!(
                        due_ids(i64::MAX / 2).await?.is_empty(),
                        "dead reminder is due"
                    );
                    continue;
                }
                let ready = now + delay_ms(attempts);
                prop_assert!(
                    !due_ids(ready - 1).await?.contains(&id),
                    "due before its backoff ended (attempt {})",
                    attempts
                );
                prop_assert!(
                    due_ids(ready).await?.contains(&id),
                    "not due when its backoff ended (attempt {})",
                    attempts
                );
                now = ready;
            }
            store.cancel(&user, id).await.map_err(TestCaseError::fail)?;
            Ok(())
        })
    });
    if let Err(error) = result {
        panic!("{error}");
    }
}
