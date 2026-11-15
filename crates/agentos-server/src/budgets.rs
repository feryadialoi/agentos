//! Token budgets for gateway chat turns.
//!
//! Accounting: every finished chat turn adds its input and output tokens to
//! a durable ledger row keyed by (UTC day, bot, subject). The subject is the
//! Discord user id; turns started by a peer bot share one row per bot. The
//! write happens in the transaction that stamps the execution terminal
//! ([`crate::persist::ExecutionStore::finish_and_emit`]), so failed and
//! cancelled turns are counted too and a turn is counted exactly once.
//!
//! Limits: a turn is admitted only while every limit that applies to it is
//! still above the tokens already recorded for the day. Tokens of turns
//! still running are not known yet, so several concurrent turns can each be
//! admitted under one limit; `max_tokens_per_turn` bounds what each adds.
//!
//! Budgets are counted in tokens, never in currency: prices differ per
//! model and are not part of this codebase.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::persist::{ExecutionStore, UsageRow};
use crate::quiet_hours::{Clock, SystemClock};

/// Ledger rows older than this many days are deleted by the retention sweep.
pub const RETENTION_DAYS: u64 = 90;
/// `cancel_reason` of an execution stopped by `max_tokens_per_turn`.
pub const TOKEN_CAP_REASON: &str = "token_cap";
/// Users listed per bot in the usage report.
const TOP_USERS: usize = 5;
const DAY_MS: u64 = 86_400_000;
const PEER_PRINCIPAL: &str = "peer";
/// The principals `owner_exempt` covers: the gateway's operator, and the
/// legacy name memory scopes use for the same person.
const OWNER_PRINCIPALS: [&str; 2] = ["operator", "owner"];

/// Token limits; `None` means that limit is off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetSettings {
    /// Tokens one bot may use per UTC day.
    pub daily_tokens_per_bot: Option<u64>,
    /// Tokens one subject may use per UTC day with one bot.
    pub daily_tokens_per_user: Option<u64>,
    /// Tokens the whole process may use per UTC day.
    pub daily_tokens_global: Option<u64>,
    /// Tokens one execution may use before it is stopped.
    pub max_tokens_per_turn: Option<u64>,
    /// The owner is not held to `daily_tokens_per_user`.
    pub owner_exempt: bool,
}

impl Default for BudgetSettings {
    fn default() -> Self {
        Self {
            daily_tokens_per_bot: None,
            daily_tokens_per_user: None,
            daily_tokens_global: None,
            max_tokens_per_turn: None,
            owner_exempt: true,
        }
    }
}

impl BudgetSettings {
    /// Whether any daily limit is set. With none, admission never reads the
    /// ledger and every turn runs as before.
    pub fn has_daily_limit(&self) -> bool {
        self.daily_tokens_per_bot.is_some()
            || self.daily_tokens_per_user.is_some()
            || self.daily_tokens_global.is_some()
    }

    /// Whether any limit at all is set.
    pub fn is_configured(&self) -> bool {
        self.has_daily_limit() || self.max_tokens_per_turn.is_some()
    }
}

/// The ledger row an execution's tokens are added to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UsageAccount {
    /// The application id of the bot that runs the turn.
    pub bot_id: String,
    /// A Discord user id, or `principal:<name>` for a caller that is not a
    /// person.
    pub subject: String,
}

impl UsageAccount {
    /// The account of one chat turn. Peer bots share the `principal:peer`
    /// row of the bot they talk to, so a loop between bots drains one
    /// bucket whichever bot keeps it going.
    pub fn for_caller(bot_id: &str, user_id: &str, principal: &str) -> Self {
        let subject = if principal == PEER_PRINCIPAL || user_id.is_empty() {
            format!("principal:{principal}")
        } else {
            user_id.to_owned()
        };
        Self {
            bot_id: bot_id.to_owned(),
            subject,
        }
    }
}

/// Tokens (input plus output) recorded for one day.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub global: u64,
    pub bot: u64,
    pub subject: u64,
}

/// The limit that refused a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bucket {
    Global,
    Bot,
    User,
}

/// The outcome of the check made before a turn starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Admitted,
    Refused {
        bucket: Bucket,
        /// Tell the person. `true` once per subject, bot and day; always
        /// `false` for a peer bot, which gets silence.
        notify: bool,
        /// When the daily limits reset: the next 00:00 UTC, in unix ms.
        resets_at_ms: u64,
    },
}

/// The UTC calendar day of a unix timestamp, as `YYYY-MM-DD`.
pub fn utc_day(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string()
}

/// The next 00:00 UTC after `ms`, in unix ms.
pub fn next_reset_ms(ms: u64) -> u64 {
    (ms / DAY_MS + 1) * DAY_MS
}

/// The first limit this turn is at or over, widest first. `None` admits the
/// turn: a turn runs iff every limit that applies to it is above the tokens
/// already used.
pub fn blocking_bucket(
    settings: &BudgetSettings,
    principal: &str,
    totals: UsageTotals,
) -> Option<Bucket> {
    let reached = |limit: Option<u64>, used: u64| limit.is_some_and(|limit| used >= limit);
    let owner = settings.owner_exempt && OWNER_PRINCIPALS.contains(&principal);
    if reached(settings.daily_tokens_global, totals.global) {
        Some(Bucket::Global)
    } else if reached(settings.daily_tokens_per_bot, totals.bot) {
        Some(Bucket::Bot)
    } else if !owner && reached(settings.daily_tokens_per_user, totals.subject) {
        Some(Bucket::User)
    } else {
        None
    }
}

/// Budget decisions over the usage ledger.
pub struct Budgets {
    settings: BudgetSettings,
    store: Arc<ExecutionStore>,
    clock: Arc<dyn Clock>,
}

impl Budgets {
    pub fn new(settings: BudgetSettings, store: Arc<ExecutionStore>) -> Self {
        Self::with_clock(settings, store, Arc::new(SystemClock))
    }

    /// Like [`Budgets::new`] with an injected clock (tests).
    pub fn with_clock(
        settings: BudgetSettings,
        store: Arc<ExecutionStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            settings,
            store,
            clock,
        }
    }

    pub fn settings(&self) -> &BudgetSettings {
        &self.settings
    }

    /// Decides whether a turn may start. A ledger that cannot be read
    /// admits the turn: a storage fault must not silence every bot.
    pub async fn admit(&self, account: &UsageAccount, principal: &str) -> Admission {
        if !self.settings.has_daily_limit() {
            return Admission::Admitted;
        }
        let now = self.clock.now_ms();
        let day = utc_day(now);
        let totals = match self.store.usage_totals(&day, account).await {
            Ok(totals) => totals,
            Err(error) => {
                tracing::warn!(%error, "token budget: reading the usage ledger failed");
                return Admission::Admitted;
            }
        };
        let Some(bucket) = blocking_bucket(&self.settings, principal, totals) else {
            return Admission::Admitted;
        };
        let notify = principal != PEER_PRINCIPAL
            && self
                .store
                .claim_usage_mark(
                    &day,
                    &format!("notice:{}:{}", account.bot_id, account.subject),
                )
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "token budget: recording the notice failed");
                    false
                });
        Admission::Refused {
            bucket,
            notify,
            resets_at_ms: next_reset_ms(now),
        }
    }

    /// Owner alerts that are due now: one when a bot or the whole process
    /// passes 80% of its daily limit and one when it reaches the limit.
    /// Each is returned once per day, also across restarts.
    pub async fn due_alerts(&self) -> Vec<String> {
        if self.settings.daily_tokens_per_bot.is_none()
            && self.settings.daily_tokens_global.is_none()
        {
            return Vec::new();
        }
        let day = utc_day(self.clock.now_ms());
        let rows = match self.store.usage_rows(&day).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "token budget: reading the usage ledger failed");
                return Vec::new();
            }
        };
        let mut buckets: Vec<(String, String, u64, u64)> = Vec::new();
        if let Some(limit) = self.settings.daily_tokens_global {
            let used = rows.iter().map(row_total).sum();
            buckets.push(("global".into(), "All bots together".into(), used, limit));
        }
        if let Some(limit) = self.settings.daily_tokens_per_bot {
            for (bot, used) in per_bot(&rows) {
                buckets.push((format!("bot:{bot}"), format!("Bot {bot}"), used, limit));
            }
        }
        let mut alerts = Vec::new();
        for (scope, name, used, limit) in buckets {
            let reached = used >= limit;
            let warned = (used as u128) * 100 >= (limit as u128) * 80;
            if !warned {
                continue;
            }
            // Reaching the limit in one step also settles the 80% alert.
            let first_warning = self.claim(&day, &format!("alert:{scope}:80")).await;
            if reached {
                if self.claim(&day, &format!("alert:{scope}:100")).await {
                    alerts.push(format!(
                        "⚠️ Token budget reached: {name} used {used} of {limit} tokens today. \
                         New chat turns are refused until the limit resets at 00:00 UTC."
                    ));
                }
            } else if first_warning {
                alerts.push(format!(
                    "⚠️ Token budget at 80%: {name} used {used} of {limit} tokens today. \
                     Chat turns are refused at the limit, which resets at 00:00 UTC."
                ));
            }
        }
        alerts
    }

    async fn claim(&self, day: &str, mark: &str) -> bool {
        self.store
            .claim_usage_mark(day, mark)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "token budget: recording an alert failed");
                false
            })
    }

    /// Tokens the whole process used today.
    pub async fn used_today(&self) -> Result<u64, String> {
        let day = utc_day(self.clock.now_ms());
        Ok(self
            .store
            .usage_rows(&day)
            .await?
            .iter()
            .map(row_total)
            .sum())
    }

    /// Today's usage for the admin surface: the limits, the process total,
    /// and each bot with its largest users.
    pub async fn report(&self) -> Result<Value, String> {
        let now = self.clock.now_ms();
        let day = utc_day(now);
        let rows = self.store.usage_rows(&day).await?;
        let bots: Vec<Value> = per_bot(&rows)
            .into_iter()
            .map(|(bot, _)| {
                let of_bot: Vec<&UsageRow> = rows.iter().filter(|row| row.bot_id == bot).collect();
                let mut entry = usage_json(of_bot.iter().copied());
                entry["applicationId"] = json!(bot);
                // Rows arrive largest first.
                entry["topUsers"] = of_bot
                    .iter()
                    .take(TOP_USERS)
                    .map(|row| {
                        let mut user = usage_json(std::iter::once(*row));
                        user["subject"] = json!(row.subject);
                        user
                    })
                    .collect();
                entry
            })
            .collect();
        Ok(json!({
            "day": day,
            "resetsAtMs": next_reset_ms(now),
            "limits": {
                "dailyTokensPerBot": self.settings.daily_tokens_per_bot,
                "dailyTokensPerUser": self.settings.daily_tokens_per_user,
                "dailyTokensGlobal": self.settings.daily_tokens_global,
                "maxTokensPerTurn": self.settings.max_tokens_per_turn,
                "ownerExempt": self.settings.owner_exempt,
            },
            "global": usage_json(rows.iter()),
            "bots": bots,
        }))
    }

    /// Deletes ledger rows and markers older than [`RETENTION_DAYS`].
    pub async fn prune(&self) -> Result<u64, String> {
        let first_kept = self.clock.now_ms().saturating_sub(RETENTION_DAYS * DAY_MS);
        self.store.prune_usage(&utc_day(first_kept)).await
    }
}

fn row_total(row: &UsageRow) -> u64 {
    row.input_tokens.saturating_add(row.output_tokens)
}

/// Total tokens per bot, largest first.
fn per_bot(rows: &[UsageRow]) -> Vec<(String, u64)> {
    let mut totals: Vec<(String, u64)> = Vec::new();
    for row in rows {
        match totals.iter_mut().find(|(bot, _)| *bot == row.bot_id) {
            Some((_, used)) => *used = used.saturating_add(row_total(row)),
            None => totals.push((row.bot_id.clone(), row_total(row))),
        }
    }
    totals.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    totals
}

fn usage_json<'a>(rows: impl Iterator<Item = &'a UsageRow>) -> Value {
    let (mut input, mut output, mut turns) = (0u64, 0u64, 0u64);
    for row in rows {
        input = input.saturating_add(row.input_tokens);
        output = output.saturating_add(row.output_tokens);
        turns = turns.saturating_add(row.turns);
    }
    json!({
        "inputTokens": input,
        "outputTokens": output,
        "totalTokens": input.saturating_add(output),
        "turns": turns,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    /// 2026-03-01T00:00:00Z.
    const MIDNIGHT: u64 = 1_772_323_200_000;

    struct TestClock(AtomicU64);

    impl Clock for TestClock {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    struct Fixture {
        budgets: Budgets,
        store: Arc<ExecutionStore>,
        clock: Arc<TestClock>,
        dir: tempfile::TempDir,
    }

    impl Fixture {
        async fn spend(&self, account: &UsageAccount, input: u64, output: u64) {
            let day = utc_day(self.clock.now_ms());
            self.store
                .record_usage(&day, account, input, output)
                .await
                .expect("record");
        }

        fn set_time(&self, ms: u64) {
            self.clock.0.store(ms, Ordering::SeqCst);
        }
    }

    async fn fixture(settings: BudgetSettings) -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(
            ExecutionStore::open(&dir.path().join("db.sqlite3"))
                .await
                .expect("store"),
        );
        let clock = Arc::new(TestClock(AtomicU64::new(MIDNIGHT + 3_600_000)));
        Fixture {
            budgets: Budgets::with_clock(settings, store.clone(), clock.clone()),
            store,
            clock,
            dir,
        }
    }

    fn user(bot: &str, id: &str) -> UsageAccount {
        UsageAccount::for_caller(bot, id, "member")
    }

    fn refused(admission: Admission) -> Option<(Bucket, bool)> {
        match admission {
            Admission::Admitted => None,
            Admission::Refused { bucket, notify, .. } => Some((bucket, notify)),
        }
    }

    #[test]
    fn the_day_and_the_reset_follow_utc_midnight() {
        assert_eq!(utc_day(MIDNIGHT), "2026-03-01");
        assert_eq!(utc_day(MIDNIGHT - 1), "2026-02-28");
        assert_eq!(next_reset_ms(MIDNIGHT), MIDNIGHT + DAY_MS);
        assert_eq!(next_reset_ms(MIDNIGHT - 1), MIDNIGHT);
    }

    #[test]
    fn peer_turns_share_one_bucket_per_bot() {
        let from_one = UsageAccount::for_caller("orbi", "111", "peer");
        let from_other = UsageAccount::for_caller("orbi", "222", "peer");
        assert_eq!(from_one, from_other);
        assert_eq!(from_one.subject, "principal:peer");
        assert_ne!(from_one, UsageAccount::for_caller("zorp", "111", "peer"));
        assert_eq!(user("orbi", "111").subject, "111");
    }

    #[tokio::test]
    async fn concurrent_finishes_add_up() {
        let fx = fixture(BudgetSettings::default()).await;
        let day = utc_day(fx.clock.now_ms());
        let mut tasks = Vec::new();
        for index in 0..40u64 {
            let store = fx.store.clone();
            let day = day.clone();
            tasks.push(tokio::spawn(async move {
                let account = user(if index % 2 == 0 { "orbi" } else { "zorp" }, "42");
                store
                    .record_usage(&day, &account, index, 2 * index)
                    .await
                    .expect("record");
            }));
        }
        for task in tasks {
            task.await.expect("join");
        }
        let rows = fx.store.usage_rows(&day).await.expect("rows");
        assert_eq!(rows.len(), 2);
        let sum: u64 = (0..40).sum();
        assert_eq!(rows.iter().map(|row| row.input_tokens).sum::<u64>(), sum);
        assert_eq!(
            rows.iter().map(|row| row.output_tokens).sum::<u64>(),
            2 * sum
        );
        assert_eq!(rows.iter().map(|row| row.turns).sum::<u64>(), 40);
        let totals = fx
            .store
            .usage_totals(&day, &user("orbi", "42"))
            .await
            .expect("totals");
        assert_eq!(totals.global, 3 * sum);
        assert_eq!(totals.bot, totals.subject);
    }

    #[tokio::test]
    async fn no_limit_means_every_turn_is_admitted_and_nothing_is_marked() {
        let fx = fixture(BudgetSettings::default()).await;
        let account = user("orbi", "42");
        fx.spend(&account, u64::MAX / 4, u64::MAX / 4).await;
        assert_eq!(
            fx.budgets.admit(&account, "member").await,
            Admission::Admitted
        );
        assert!(fx.budgets.due_alerts().await.is_empty());
        let day = utc_day(fx.clock.now_ms());
        assert!(
            fx.store
                .claim_usage_mark(&day, "notice:orbi:42")
                .await
                .expect("mark"),
            "admission wrote no notice marker"
        );
    }

    #[tokio::test]
    async fn the_user_limit_blocks_at_the_boundary_and_not_before() {
        let fx = fixture(BudgetSettings {
            daily_tokens_per_user: Some(100),
            ..BudgetSettings::default()
        })
        .await;
        let account = user("orbi", "42");
        fx.spend(&account, 60, 39).await;
        assert_eq!(
            fx.budgets.admit(&account, "member").await,
            Admission::Admitted,
            "99 of 100"
        );
        fx.spend(&account, 1, 0).await;
        assert_eq!(
            refused(fx.budgets.admit(&account, "member").await),
            Some((Bucket::User, true)),
            "100 of 100"
        );
        // Another user of the same bot, and the same user on another bot,
        // have their own buckets.
        assert_eq!(
            fx.budgets.admit(&user("orbi", "43"), "member").await,
            Admission::Admitted
        );
        assert_eq!(
            fx.budgets.admit(&user("zorp", "42"), "member").await,
            Admission::Admitted
        );
    }

    #[tokio::test]
    async fn the_bot_limit_blocks_every_user_of_that_bot_only() {
        let fx = fixture(BudgetSettings {
            daily_tokens_per_bot: Some(100),
            ..BudgetSettings::default()
        })
        .await;
        fx.spend(&user("orbi", "42"), 50, 0).await;
        fx.spend(&user("orbi", "43"), 0, 49).await;
        assert_eq!(
            fx.budgets.admit(&user("orbi", "44"), "member").await,
            Admission::Admitted
        );
        fx.spend(&user("orbi", "43"), 1, 0).await;
        assert_eq!(
            refused(fx.budgets.admit(&user("orbi", "44"), "member").await),
            Some((Bucket::Bot, true))
        );
        assert_eq!(
            fx.budgets.admit(&user("zorp", "44"), "member").await,
            Admission::Admitted
        );
    }

    #[tokio::test]
    async fn the_global_limit_blocks_every_bot() {
        let fx = fixture(BudgetSettings {
            daily_tokens_global: Some(100),
            ..BudgetSettings::default()
        })
        .await;
        fx.spend(&user("orbi", "42"), 99, 0).await;
        assert_eq!(
            fx.budgets.admit(&user("zorp", "7"), "member").await,
            Admission::Admitted
        );
        fx.spend(&user("zorp", "7"), 0, 1).await;
        assert_eq!(
            refused(fx.budgets.admit(&user("orbi", "42"), "member").await),
            Some((Bucket::Global, true))
        );
        assert_eq!(
            refused(fx.budgets.admit(&user("zorp", "8"), "member").await),
            Some((Bucket::Global, true))
        );
    }

    #[tokio::test]
    async fn the_notice_is_due_once_per_user_bot_and_day() {
        let fx = fixture(BudgetSettings {
            daily_tokens_per_user: Some(10),
            ..BudgetSettings::default()
        })
        .await;
        let account = user("orbi", "42");
        fx.spend(&account, 10, 0).await;
        let first = fx.budgets.admit(&account, "member").await;
        assert_eq!(
            first,
            Admission::Refused {
                bucket: Bucket::User,
                notify: true,
                resets_at_ms: MIDNIGHT + DAY_MS,
            }
        );
        for _ in 0..3 {
            assert_eq!(
                refused(fx.budgets.admit(&account, "member").await),
                Some((Bucket::User, false)),
                "later messages are refused without a notice"
            );
        }
        // The same person is told once more by another bot.
        let other_bot = user("zorp", "42");
        fx.spend(&other_bot, 10, 0).await;
        assert_eq!(
            refused(fx.budgets.admit(&other_bot, "member").await),
            Some((Bucket::User, true))
        );
    }

    #[tokio::test]
    async fn a_peer_bot_is_refused_in_silence() {
        let fx = fixture(BudgetSettings {
            daily_tokens_per_user: Some(10),
            ..BudgetSettings::default()
        })
        .await;
        let peer = UsageAccount::for_caller("orbi", "900", "peer");
        fx.spend(&peer, 4, 5).await;
        assert_eq!(fx.budgets.admit(&peer, "peer").await, Admission::Admitted);
        // Another peer bot keeps the loop going: same bucket.
        fx.spend(&UsageAccount::for_caller("orbi", "901", "peer"), 1, 0)
            .await;
        for _ in 0..2 {
            assert_eq!(
                refused(fx.budgets.admit(&peer, "peer").await),
                Some((Bucket::User, false)),
                "a bot never gets a notice"
            );
        }
        // People talking to the same bot are not affected by the bot loop.
        assert_eq!(
            fx.budgets.admit(&user("orbi", "42"), "member").await,
            Admission::Admitted
        );
    }

    #[tokio::test]
    async fn the_owner_is_exempt_from_the_user_limit_only() {
        let limits = BudgetSettings {
            daily_tokens_per_user: Some(10),
            daily_tokens_global: Some(100),
            ..BudgetSettings::default()
        };
        let fx = fixture(limits.clone()).await;
        let owner = UsageAccount::for_caller("orbi", "1", "operator");
        fx.spend(&owner, 50, 0).await;
        assert_eq!(
            fx.budgets.admit(&owner, "operator").await,
            Admission::Admitted
        );
        assert_eq!(
            refused(fx.budgets.admit(&owner, "member").await),
            Some((Bucket::User, true)),
            "the same usage refuses anyone who is not the owner"
        );
        fx.spend(&owner, 50, 0).await;
        assert_eq!(
            refused(fx.budgets.admit(&owner, "operator").await),
            Some((Bucket::Global, false)),
            "the global limit holds the owner too; the notice was already used"
        );

        // With the flag off the owner is held to the user limit.
        let strict = fixture(BudgetSettings {
            owner_exempt: false,
            ..limits
        })
        .await;
        strict.spend(&owner, 10, 0).await;
        assert_eq!(
            refused(strict.budgets.admit(&owner, "operator").await),
            Some((Bucket::User, true))
        );
    }

    #[tokio::test]
    async fn the_day_rolls_over_at_utc_midnight() {
        let fx = fixture(BudgetSettings {
            daily_tokens_per_user: Some(10),
            ..BudgetSettings::default()
        })
        .await;
        let account = user("orbi", "42");
        fx.set_time(MIDNIGHT + DAY_MS - 1);
        fx.spend(&account, 10, 0).await;
        assert_eq!(
            fx.budgets.admit(&account, "member").await,
            Admission::Refused {
                bucket: Bucket::User,
                notify: true,
                resets_at_ms: MIDNIGHT + DAY_MS,
            }
        );
        fx.set_time(MIDNIGHT + DAY_MS);
        assert_eq!(
            fx.budgets.admit(&account, "member").await,
            Admission::Admitted,
            "a new day starts from zero"
        );
        // The new day has its own ledger row and its own notice.
        fx.spend(&account, 10, 0).await;
        assert_eq!(
            refused(fx.budgets.admit(&account, "member").await),
            Some((Bucket::User, true))
        );
        let yesterday = fx.store.usage_rows("2026-03-01").await.expect("rows");
        assert_eq!(yesterday.len(), 1);
        assert_eq!(yesterday[0].input_tokens, 10);
    }

    #[tokio::test]
    async fn a_restart_keeps_the_ledger_and_the_notice() {
        let limits = BudgetSettings {
            daily_tokens_per_user: Some(10),
            ..BudgetSettings::default()
        };
        let fx = fixture(limits.clone()).await;
        let account = user("orbi", "42");
        fx.spend(&account, 4, 6).await;
        assert_eq!(
            refused(fx.budgets.admit(&account, "member").await),
            Some((Bucket::User, true))
        );

        let reopened = Arc::new(
            ExecutionStore::open(&fx.dir.path().join("db.sqlite3"))
                .await
                .expect("reopen"),
        );
        let after = Budgets::with_clock(limits, reopened.clone(), fx.clock.clone());
        assert_eq!(
            refused(after.admit(&account, "member").await),
            Some((Bucket::User, false)),
            "still over budget, and already told"
        );
        let rows = reopened.usage_rows("2026-03-01").await.expect("rows");
        assert_eq!(
            rows,
            vec![UsageRow {
                bot_id: "orbi".into(),
                subject: "42".into(),
                input_tokens: 4,
                output_tokens: 6,
                turns: 1,
            }]
        );
    }

    #[tokio::test]
    async fn the_owner_is_alerted_once_at_80_percent_and_once_at_the_limit() {
        let fx = fixture(BudgetSettings {
            daily_tokens_per_bot: Some(100),
            daily_tokens_global: Some(1000),
            ..BudgetSettings::default()
        })
        .await;
        let account = user("orbi", "42");
        fx.spend(&account, 79, 0).await;
        assert!(fx.budgets.due_alerts().await.is_empty(), "79% is quiet");

        fx.spend(&account, 1, 0).await;
        let alerts = fx.budgets.due_alerts().await;
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert!(alerts[0].contains("80%") && alerts[0].contains("Bot orbi used 80 of 100"));
        fx.spend(&account, 5, 0).await;
        assert!(fx.budgets.due_alerts().await.is_empty(), "not per turn");

        fx.spend(&account, 15, 0).await;
        let alerts = fx.budgets.due_alerts().await;
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert!(alerts[0].contains("reached") && alerts[0].contains("100 of 100"));
        fx.spend(&account, 50, 0).await;
        assert!(fx.budgets.due_alerts().await.is_empty());

        // A bot that jumps past the limit in one step gets the 100% alert
        // only; the global bucket has its own two alerts.
        fx.spend(&user("zorp", "7"), 650, 0).await;
        let alerts = fx.budgets.due_alerts().await;
        assert_eq!(alerts.len(), 2, "{alerts:?}");
        assert!(
            alerts
                .iter()
                .any(|a| a.contains("80%") && a.contains("All bots together used 800 of 1000"))
        );
        assert!(
            alerts
                .iter()
                .any(|a| a.contains("reached") && a.contains("Bot zorp"))
        );
        assert!(fx.budgets.due_alerts().await.is_empty());

        // The next day starts quiet and alerts again when it gets there.
        fx.set_time(MIDNIGHT + DAY_MS + 1);
        assert!(fx.budgets.due_alerts().await.is_empty());
        fx.spend(&account, 80, 0).await;
        assert_eq!(fx.budgets.due_alerts().await.len(), 1);
    }

    #[tokio::test]
    async fn the_report_lists_bots_and_their_largest_users() {
        let fx = fixture(BudgetSettings {
            daily_tokens_per_bot: Some(5000),
            ..BudgetSettings::default()
        })
        .await;
        for id in 1..=7u64 {
            fx.spend(&user("orbi", &id.to_string()), id * 10, id).await;
        }
        fx.spend(&user("zorp", "1"), 1, 1).await;
        fx.spend(&user("zorp", "1"), 1, 1).await;
        let report = fx.budgets.report().await.expect("report");
        assert_eq!(report["day"], "2026-03-01");
        assert_eq!(report["resetsAtMs"], MIDNIGHT + DAY_MS);
        assert_eq!(report["limits"]["dailyTokensPerBot"], 5000);
        assert_eq!(report["limits"]["dailyTokensGlobal"], Value::Null);
        assert_eq!(report["global"]["totalTokens"], 28 * 11 + 4);
        assert_eq!(report["global"]["turns"], 9);
        let bots = report["bots"].as_array().expect("bots");
        assert_eq!(bots.len(), 2);
        assert_eq!(bots[0]["applicationId"], "orbi");
        assert_eq!(bots[0]["inputTokens"], 280);
        assert_eq!(bots[0]["outputTokens"], 28);
        let top = bots[0]["topUsers"].as_array().expect("top users");
        assert_eq!(top.len(), TOP_USERS);
        assert_eq!(top[0]["subject"], "7");
        assert_eq!(top[0]["totalTokens"], 77);
        assert_eq!(bots[1]["topUsers"][0]["turns"], 2);
        assert_eq!(fx.budgets.used_today().await.expect("used"), 28 * 11 + 4);
    }

    #[tokio::test]
    async fn rows_older_than_the_retention_window_are_pruned() {
        let fx = fixture(BudgetSettings::default()).await;
        let account = user("orbi", "42");
        let now = fx.clock.now_ms();
        let old = utc_day(now - (RETENTION_DAYS + 1) * DAY_MS);
        let edge = utc_day(now - RETENTION_DAYS * DAY_MS);
        for day in [old.as_str(), edge.as_str(), "2026-03-01"] {
            fx.store
                .record_usage(day, &account, 1, 1)
                .await
                .expect("record");
            assert!(
                fx.store
                    .claim_usage_mark(day, "notice")
                    .await
                    .expect("mark")
            );
        }
        assert_eq!(fx.budgets.prune().await.expect("prune"), 2);
        assert!(fx.store.usage_rows(&old).await.expect("rows").is_empty());
        assert_eq!(fx.store.usage_rows(&edge).await.expect("rows").len(), 1);
        assert!(
            fx.store
                .claim_usage_mark(&old, "notice")
                .await
                .expect("mark"),
            "the old marker is gone"
        );
        assert!(
            !fx.store
                .claim_usage_mark(&edge, "notice")
                .await
                .expect("mark")
        );
    }
}
