//! Owner alerts: the notify channel hears about a bot that stopped
//! answering, without anyone polling `/api/v1/gateway/health`.
//!
//! Five conditions are watched once a minute:
//! - a bot whose socket Discord closed for good (bad token, disallowed intents);
//! - a bot that has stayed disconnected for several minutes;
//! - a model provider that fails every run (expired key, no credit, outage);
//! - a primary model that is failing while a fallback model answers;
//! - SQLite backups with no good snapshot set for two intervals.
//!
//! The same tick posts the token budget alerts of [`crate::budgets`].
//!
//! Each condition is posted once when it starts and once when it clears.
//! The state is in memory: after a restart a condition that still holds is
//! posted again, which is the wanted behaviour for a problem nobody fixed.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;

use crate::gateway::BotRouter;
use crate::persist::ExecutionStore;

/// How often the conditions are evaluated.
const TICK: std::time::Duration = std::time::Duration::from_secs(60);
/// Ticks a bot must stay disconnected before it is reported. Reconnects
/// take seconds, so one missed tick is normal.
const DOWN_TICKS: u32 = 3;
/// The window in which provider failures are counted.
const PROVIDER_WINDOW_MS: u64 = 10 * 60 * 1000;
/// Failed runs in the window, with none succeeding, that mean the
/// provider is down rather than one request being bad.
const PROVIDER_FAILURES: u64 = 3;
/// Backup intervals without a good snapshot set that mean backups stopped
/// rather than one run being late.
const BACKUP_INTERVALS: u64 = crate::backup::OVERDUE_INTERVALS;
const HOUR_MS: u64 = 60 * 60 * 1000;

/// One bot's socket as seen at a tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotStatus {
    pub application_id: String,
    pub connected: bool,
    pub fatal_close_code: Option<u16>,
}

/// Runs that ended inside the provider window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderWindow {
    pub failed: u64,
    pub completed: u64,
    pub last_error: Option<String>,
}

/// The SQLite backups as seen at a tick. The default (`interval_ms` 0)
/// means backups are off and nothing is watched.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupWindow {
    /// The configured time between snapshot sets; 0 = backups are off.
    pub interval_ms: u64,
    pub now_ms: u64,
    /// The newest good set, or the process start when there is none yet.
    pub since_ms: u64,
    pub last_error: Option<String>,
}

impl BackupWindow {
    /// What the watchdog sees of a running backup schedule.
    pub fn from_health(health: &crate::backup::BackupHealth, now_ms: u64) -> Self {
        Self {
            interval_ms: health.interval_ms,
            now_ms,
            since_ms: health.since_ms,
            last_error: health.last_error.clone(),
        }
    }
}

/// Which conditions hold now and which were already reported.
#[derive(Debug, Default)]
pub struct Tracker {
    down_ticks: HashMap<String, u32>,
    /// Reported conditions: key to the line that closes it.
    active: BTreeMap<String, String>,
}

impl Tracker {
    /// Takes one observation and returns the messages to post: a line for
    /// each condition that just started and for each that just cleared.
    pub fn observe(
        &mut self,
        bots: &[BotStatus],
        provider: &ProviderWindow,
        backup: &BackupWindow,
    ) -> Vec<String> {
        self.observe_with_fallback(bots, provider, backup, None)
    }

    /// Like [`Tracker::observe`], with the state of the model chain when
    /// fallback models are configured: one line when a fallback starts
    /// answering for the primary, one when the primary answers again.
    pub fn observe_with_fallback(
        &mut self,
        bots: &[BotStatus],
        provider: &ProviderWindow,
        backup: &BackupWindow,
        fallback: Option<&agentos::FallbackStatus>,
    ) -> Vec<String> {
        // key -> (opening line, closing line)
        let mut current: BTreeMap<String, (String, String)> = BTreeMap::new();
        for bot in bots {
            let id = &bot.application_id;
            if let Some(code) = bot.fatal_close_code {
                current.insert(
                    format!("bot:{id}:fatal"),
                    (
                        format!(
                            "Bot {id} stopped: Discord closed its connection with code {code}. \
                             It will not reconnect until its token or intents are fixed and \
                             AgentOS is restarted."
                        ),
                        format!("Bot {id} is connected again."),
                    ),
                );
                continue;
            }
            let ticks = self.down_ticks.entry(id.clone()).or_default();
            *ticks = if bot.connected { 0 } else { *ticks + 1 };
            if *ticks >= DOWN_TICKS {
                current.insert(
                    format!("bot:{id}:down"),
                    (
                        format!(
                            "Bot {id} has been disconnected from Discord for {ticks} minutes \
                             and is still retrying."
                        ),
                        format!("Bot {id} is connected again."),
                    ),
                );
            }
        }
        if provider.failed >= PROVIDER_FAILURES && provider.completed == 0 {
            let detail = provider
                .last_error
                .as_deref()
                .map(|error| format!(" Last error: {}", clip(error, 200)))
                .unwrap_or_default();
            current.insert(
                "provider".into(),
                (
                    format!(
                        "The model provider failed {} runs in the last 10 minutes and none \
                         succeeded, so the bots cannot answer.{detail}",
                        provider.failed
                    ),
                    "The model provider is answering again.".into(),
                ),
            );
        }
        if let Some((status, answering)) =
            fallback.and_then(|status| Some((status, status.answering.as_deref()?)))
        {
            let primary = &status.primary;
            let reason = match (&status.error_class, &status.last_error) {
                (Some(class), Some(error)) => format!(" ({class}: {})", clip(error, 200)),
                (Some(class), None) => format!(" ({class})"),
                _ => String::new(),
            };
            current.insert(
                "fallback".into(),
                (
                    format!(
                        "The primary model {primary} is failing{reason}. Turns are answered \
                         by the fallback model {answering}."
                    ),
                    format!("The primary model {primary} is answering again."),
                ),
            );
        }
        let backup_age_ms = backup.now_ms.saturating_sub(backup.since_ms);
        if backup.interval_ms > 0
            && backup_age_ms >= backup.interval_ms.saturating_mul(BACKUP_INTERVALS)
        {
            let detail = backup
                .last_error
                .as_deref()
                .map(|error| format!(" Last error: {}", clip(error, 200)))
                .unwrap_or_default();
            current.insert(
                "backup".into(),
                (
                    format!(
                        "No database backup has succeeded for {} hours; one is due every {} \
                         hours.{detail}",
                        backup_age_ms / HOUR_MS,
                        backup.interval_ms / HOUR_MS
                    ),
                    "Database backups are succeeding again.".into(),
                ),
            );
        }

        let mut posts = Vec::new();
        let cleared: Vec<String> = self
            .active
            .keys()
            .filter(|key| !current.contains_key(*key))
            .cloned()
            .collect();
        for key in cleared {
            if let Some(closing) = self.active.remove(&key) {
                posts.push(format!("✅ {closing}"));
            }
        }
        for (key, (opening, closing)) in current {
            if let std::collections::btree_map::Entry::Vacant(slot) = self.active.entry(key) {
                posts.push(format!("⚠️ {opening}"));
                slot.insert(closing);
            }
        }
        posts
    }
}

/// The first `max` characters of `text`.
fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The socket state of every bot of the process.
pub fn bot_statuses(bots: &BotRouter) -> Vec<BotStatus> {
    std::iter::once(&bots.main)
        .chain(bots.extras.iter())
        .map(|app| {
            let socket = app.socket_health.snapshot();
            BotStatus {
                application_id: app.settings.application_id.clone().unwrap_or_default(),
                connected: socket.connected,
                fatal_close_code: socket.fatal_close_code,
            }
        })
        .collect()
}

/// Watches the conditions until shutdown and posts changes to `channel`.
pub async fn run_watchdog(
    bots: Arc<BotRouter>,
    executions: Arc<ExecutionStore>,
    agent: agentos::Agent,
    budgets: Arc<crate::budgets::Budgets>,
    backup: Option<Arc<crate::backup::BackupMonitor>>,
    channel: String,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let mut tracker = Tracker::default();
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(TICK) => {}
        }
        let since = crate::persist::now_ms().saturating_sub(PROVIDER_WINDOW_MS);
        let provider = match executions.provider_window(since).await {
            Ok(window) => window,
            Err(error) => {
                tracing::warn!(%error, "owner alert: reading recent runs failed");
                ProviderWindow::default()
            }
        };
        let backup = match &backup {
            Some(monitor) => {
                let now = crate::persist::now_ms();
                BackupWindow::from_health(&monitor.health(now).await, now)
            }
            None => BackupWindow::default(),
        };
        let fallback = agent.fallback_status();
        let posts = tracker.observe_with_fallback(
            &bot_statuses(&bots),
            &provider,
            &backup,
            fallback.as_ref(),
        );
        for text in posts {
            post(&bots, &channel, &text).await;
        }
        // Token budgets: one post at 80% of a daily limit and one at the
        // limit. The ledger remembers what was posted, so unlike the
        // conditions above these are not repeated after a restart.
        for text in budgets.due_alerts().await {
            post(&bots, &channel, &text).await;
        }
    }
}

/// Posts through the first bot that can: the bot the alert is about may be
/// the one that normally posts to the channel. `false` when no bot could.
pub(crate) async fn post(bots: &BotRouter, channel: &str, text: &str) -> bool {
    let payload = json!({ "content": text, "allowed_mentions": { "parse": [] } });
    for app in std::iter::once(&bots.main).chain(bots.extras.iter()) {
        match app.api.create_message(channel, &payload).await {
            Ok(_) => return true,
            Err(error) => tracing::warn!(%error, "owner alert post failed; trying the next bot"),
        }
    }
    tracing::error!(alert = text, "owner alert could not be posted by any bot");
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot(id: &str, connected: bool, fatal: Option<u16>) -> BotStatus {
        BotStatus {
            application_id: id.into(),
            connected,
            fatal_close_code: fatal,
        }
    }

    /// Backups switched off: nothing to watch.
    fn no_backup() -> BackupWindow {
        BackupWindow::default()
    }

    #[test]
    fn a_condition_is_posted_once_when_it_starts_and_once_when_it_clears() {
        let mut tracker = Tracker::default();
        let healthy = ProviderWindow::default();
        assert!(
            tracker
                .observe(&[bot("orbi", true, None)], &healthy, &no_backup())
                .is_empty()
        );

        let dead = [bot("orbi", false, Some(4014))];
        let posts = tracker.observe(&dead, &healthy, &no_backup());
        assert_eq!(posts.len(), 1);
        assert!(posts[0].starts_with("⚠️ Bot orbi stopped") && posts[0].contains("4014"));
        assert!(
            tracker.observe(&dead, &healthy, &no_backup()).is_empty(),
            "not repeated"
        );

        let posts = tracker.observe(&[bot("orbi", true, None)], &healthy, &no_backup());
        assert_eq!(posts, vec!["✅ Bot orbi is connected again.".to_owned()]);
    }

    #[test]
    fn a_short_disconnect_is_not_an_alert_and_a_long_one_is() {
        let mut tracker = Tracker::default();
        let healthy = ProviderWindow::default();
        let down = [bot("orbi", true, None), bot("zorp", false, None)];
        for _ in 1..DOWN_TICKS {
            assert!(tracker.observe(&down, &healthy, &no_backup()).is_empty());
        }
        let posts = tracker.observe(&down, &healthy, &no_backup());
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].contains("Bot zorp has been disconnected"));
        // A reconnect in between starts the count again.
        tracker.observe(
            &[bot("orbi", true, None), bot("zorp", true, None)],
            &healthy,
            &no_backup(),
        );
        assert!(tracker.observe(&down, &healthy, &no_backup()).is_empty());
    }

    #[test]
    fn a_fallback_is_posted_when_it_starts_and_when_the_primary_recovers() {
        let mut tracker = Tracker::default();
        let bots = [bot("orbi", true, None)];
        // The fallback answers, so runs complete and none fail.
        let runs = ProviderWindow {
            failed: 0,
            completed: 4,
            last_error: None,
        };
        let healthy = agentos::FallbackStatus {
            primary: "openai/gpt-5".into(),
            ..Default::default()
        };
        let degraded = agentos::FallbackStatus {
            primary: "openai/gpt-5".into(),
            answering: Some("anthropic/claude-sonnet-4-5".into()),
            error_class: Some("auth".into()),
            last_error: Some("authentication failed: 402 Payment Required".into()),
        };
        assert!(
            tracker
                .observe_with_fallback(&bots, &runs, &no_backup(), Some(&healthy))
                .is_empty()
        );

        let posts = tracker.observe_with_fallback(&bots, &runs, &no_backup(), Some(&degraded));
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(
            posts[0].starts_with("⚠️ The primary model openai/gpt-5 is failing (auth: ")
                && posts[0].contains("402 Payment Required")
                && posts[0].contains("fallback model anthropic/claude-sonnet-4-5"),
            "{posts:?}"
        );
        assert!(
            !posts[0].contains("model provider failed"),
            "the provider alert stays quiet while the fallback answers"
        );
        // Later turns answered by the fallback post nothing more.
        for _ in 0..5 {
            assert!(
                tracker
                    .observe_with_fallback(&bots, &runs, &no_backup(), Some(&degraded))
                    .is_empty()
            );
        }

        let posts = tracker.observe_with_fallback(&bots, &runs, &no_backup(), Some(&healthy));
        assert_eq!(
            posts,
            vec!["✅ The primary model openai/gpt-5 is answering again.".to_owned()]
        );
    }

    #[test]
    fn the_provider_alert_needs_several_failures_and_no_success() {
        let mut tracker = Tracker::default();
        let bots = [bot("orbi", true, None)];
        let window = |failed, completed| ProviderWindow {
            failed,
            completed,
            last_error: Some("authentication failed: 402 Payment Required".into()),
        };
        let off = no_backup();
        assert!(
            tracker.observe(&bots, &window(2, 0), &off).is_empty(),
            "too few"
        );
        assert!(
            tracker.observe(&bots, &window(9, 1), &off).is_empty(),
            "a success in the window means the provider works"
        );
        let posts = tracker.observe(&bots, &window(3, 0), &off);
        assert_eq!(posts.len(), 1);
        assert!(posts[0].contains("failed 3 runs") && posts[0].contains("402 Payment Required"));
        let posts = tracker.observe(&bots, &window(3, 1), &off);
        assert_eq!(
            posts,
            vec!["✅ The model provider is answering again.".to_owned()]
        );
    }

    #[test]
    fn the_backup_alert_needs_two_intervals_without_a_good_set() {
        let mut tracker = Tracker::default();
        let bots = [bot("orbi", true, None)];
        let healthy = ProviderWindow::default();
        const INTERVAL: u64 = 6 * HOUR_MS;
        let window = |since_ms, now_ms, last_error: Option<&str>| BackupWindow {
            interval_ms: INTERVAL,
            now_ms,
            since_ms,
            last_error: last_error.map(str::to_owned),
        };
        let failed = Some("sessions: VACUUM INTO: database disk image is malformed");

        // One failed run is in the health report and the log, not an alert.
        assert!(
            tracker
                .observe(&bots, &healthy, &window(0, 2 * INTERVAL - 1, failed))
                .is_empty(),
            "late by less than two intervals"
        );
        let posts = tracker.observe(&bots, &healthy, &window(0, 2 * INTERVAL, failed));
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(
            posts[0].starts_with("⚠️ No database backup has succeeded for 12 hours")
                && posts[0].contains("every 6 hours")
                && posts[0].contains("disk image is malformed"),
            "{posts:?}"
        );
        assert!(
            tracker
                .observe(&bots, &healthy, &window(0, 3 * INTERVAL, failed))
                .is_empty(),
            "not repeated"
        );

        // A good set, from the server or from `agentos backup run`, clears it.
        let posts = tracker.observe(
            &bots,
            &healthy,
            &window(3 * INTERVAL, 3 * INTERVAL + 1, None),
        );
        assert_eq!(
            posts,
            vec!["✅ Database backups are succeeding again.".to_owned()]
        );

        // Backups that are off are never reported, however old the clock.
        let mut tracker = Tracker::default();
        let off = BackupWindow {
            now_ms: 100 * INTERVAL,
            ..BackupWindow::default()
        };
        assert!(tracker.observe(&bots, &healthy, &off).is_empty());
    }
}
