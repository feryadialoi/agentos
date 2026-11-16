//! The daily owner digest: one post a day in the notify channel that
//! summarises the previous UTC day, so the owner hears from a healthy
//! server too and not only when [`crate::alerts`] has a problem to report.
//!
//! Everything is read from stored data (execution rows, the usage ledger,
//! the outbox, backup sets on disk, the reminder store). No model is called.
//! The one part that is not history is the Discord socket state: reconnect
//! counts live in memory and are reported as they are when the digest is
//! built, counted since the server started.
//!
//! The day a digest was posted for is remembered in the usage ledger's
//! marker table, so a restart does not post it again. A server that was
//! down at the scheduled hour posts when it is back, for the most recent
//! completed day only. The marker is written after the post was accepted:
//! a post that fails is tried again on the next tick.

use std::sync::Arc;

use crate::api::RunStatus;
use crate::budgets::{BudgetSettings, utc_day};
use crate::persist::{ExecutionStore, FinishedRun};
use crate::quiet_hours::Clock;

/// How often the scheduler checks whether a digest is due.
const TICK: std::time::Duration = std::time::Duration::from_secs(60);
const HOUR_MS: u64 = 60 * 60 * 1000;
const DAY_MS: u64 = 24 * HOUR_MS;
/// The usage ledger marker of a posted digest, stored under its day.
const MARK: &str = "digest";
/// Discord's limit on the characters of one message.
pub const MAX_CHARS: usize = 2000;
/// Appended when lines had to be left out to stay under [`MAX_CHARS`].
const SHORTENED: &str = "(shortened: the full digest is at GET /api/v1/gateway/digest)";
/// Error classes, users and bots listed before the rest is summed up.
const TOP_ERRORS: usize = 3;
const TOP_USERS: usize = 3;
const MAX_BOT_LINES: usize = 8;
/// The class of a run a restart cut off. It is reported on its own line.
const RESTART_CLASS: &str = "interrupted_by_restart";

/// The `server.digest` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigestSettings {
    /// Post the digest. It also needs a Discord notify channel.
    pub enabled: bool,
    /// The UTC hour (0 to 23) at which the previous day is posted.
    pub hour_utc: u8,
}

impl Default for DigestSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            hour_utc: 0,
        }
    }
}

/// One bot's Discord socket when the digest is built.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveBot {
    pub application_id: String,
    pub connected: bool,
    /// Reconnects since the server started.
    pub reconnects: u64,
    pub fatal_close_code: Option<u16>,
}

/// The socket state of every bot of the process.
pub fn live_bots(bots: &crate::gateway::BotRouter) -> Vec<LiveBot> {
    std::iter::once(&bots.main)
        .chain(bots.extras.iter())
        .map(|app| {
            let socket = app.socket_health.snapshot();
            LiveBot {
                application_id: app.settings.application_id.clone().unwrap_or_default(),
                connected: socket.connected,
                reconnects: socket.reconnects,
                fatal_close_code: socket.fatal_close_code,
            }
        })
        .collect()
}

/// Where the digest reads from.
#[derive(Clone)]
pub struct DigestSources {
    pub executions: Arc<ExecutionStore>,
    pub budgets: BudgetSettings,
    /// The configured primary model. A chat run whose row names another
    /// model was answered by a fallback.
    pub primary_model: String,
    /// Application id of the main bot, whose conversation keys carry no id.
    pub main_bot: String,
    pub backup: Option<Arc<crate::backup::BackupMonitor>>,
    pub reminders: Option<Arc<crate::reminders::ReminderStore>>,
}

impl DigestSources {
    pub fn from_state(state: &crate::state::ServerState) -> Self {
        Self {
            executions: state.executions.clone(),
            budgets: state.settings.budgets.clone(),
            primary_model: state.agent.model().to_owned(),
            main_bot: state
                .gateway
                .get()
                .and_then(|app| app.settings.application_id.clone())
                .unwrap_or_default(),
            backup: state.backup.clone(),
            reminders: state.reminders.clone(),
        }
    }
}

/// One UTC day of the server, as the digest post and the JSON route give it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Digest {
    /// The UTC day, `YYYY-MM-DD`.
    pub day: String,
    pub runs: RunStats,
    pub tokens: TokenStats,
    /// `None` when backups are off.
    pub backups: Option<BackupStats>,
    pub discord: DiscordStats,
    /// `None` without a reminder store.
    pub reminders: Option<crate::reminders::ReminderCounts>,
}

/// Executions that ended in the day.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunStats {
    pub answered: u64,
    pub failed: u64,
    pub cancelled: u64,
    /// Largest first. Runs started over HTTP are under `api`.
    pub by_bot: Vec<BotRuns>,
    /// Classes of the failed runs, most frequent first, without the runs
    /// a restart cut off.
    pub error_classes: Vec<ErrorClass>,
    /// Failed runs that were in flight when the process restarted.
    pub interrupted_by_restart: u64,
    /// Start to finish of the answered runs.
    pub median_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    /// Chat runs answered by a model other than the primary.
    pub fallback_runs: u64,
    pub primary_model: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BotRuns {
    pub bot: String,
    pub answered: u64,
    pub failed: u64,
    pub cancelled: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorClass {
    pub class: String,
    pub count: u64,
}

/// The usage ledger of the day.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenStats {
    pub total: u64,
    pub turns: u64,
    pub daily_tokens_global: Option<u64>,
    pub daily_tokens_per_bot: Option<u64>,
    pub daily_tokens_per_user: Option<u64>,
    /// Largest first.
    pub by_bot: Vec<BotTokens>,
    /// The largest users, each with one bot.
    pub top_users: Vec<UserTokens>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BotTokens {
    pub bot: String,
    pub total: u64,
    pub turns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserTokens {
    /// A Discord user id, or `principal:<name>`.
    pub subject: String,
    pub bot: String,
    pub total: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupStats {
    /// Good sets written in the day.
    pub sets_written: u64,
    /// Sets of the day that are not good.
    pub sets_failed: u64,
    /// The newest good set on disk when the digest is built.
    pub newest_good_set_ms: Option<u64>,
    pub newest_good_set_age_ms: Option<u64>,
    /// Why a set of the day failed, or why the last run of this process did.
    pub last_error: Option<String>,
    pub overdue: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordStats {
    /// The sockets as they are now, not as they were in the day.
    pub bots: Vec<LiveBot>,
    /// Outbox messages given up (`dead`) in the day.
    pub outbox_given_up: u64,
}

/// The first millisecond of a `YYYY-MM-DD` UTC day.
pub fn day_start_ms(day: &str) -> Option<u64> {
    let date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    // Only the canonical spelling: `2026-3-1` would name the same day twice.
    if date.format("%Y-%m-%d").to_string() != day {
        return None;
    }
    u64::try_from(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis()).ok()
}

/// The day the digest is due for at `now_ms`: the most recent completed
/// UTC day whose posting hour has passed.
pub fn target_day(now_ms: u64, hour_utc: u8) -> String {
    let shifted = now_ms.saturating_sub(u64::from(hour_utc) * HOUR_MS);
    utc_day(shifted.saturating_sub(DAY_MS))
}

/// The bot a run belongs to, from its idempotency key
/// (`<session prefix>:chat:<message id>`; the prefix is `discord` for the
/// main bot and `discord:<application id>` for an extra one).
fn run_bot(run: &FinishedRun, main_bot: &str) -> Option<String> {
    let (prefix, _) = run.idempotency_key.as_deref()?.rsplit_once(":chat:")?;
    match prefix.strip_prefix("discord")? {
        "" if main_bot.is_empty() => Some("main".to_owned()),
        "" => Some(main_bot.to_owned()),
        rest => rest.strip_prefix(':').map(str::to_owned),
    }
}

fn run_stats(runs: &[FinishedRun], primary_model: &str, main_bot: &str) -> RunStats {
    let mut stats = RunStats {
        primary_model: primary_model.to_owned(),
        ..RunStats::default()
    };
    let mut durations = Vec::new();
    for run in runs {
        let chat_bot = run_bot(run, main_bot);
        let bot = chat_bot.clone().unwrap_or_else(|| "api".to_owned());
        let index = match stats.by_bot.iter().position(|entry| entry.bot == bot) {
            Some(index) => index,
            None => {
                stats.by_bot.push(BotRuns {
                    bot,
                    ..BotRuns::default()
                });
                stats.by_bot.len() - 1
            }
        };
        let of_bot = &mut stats.by_bot[index];
        match run.status {
            RunStatus::Completed => {
                stats.answered += 1;
                of_bot.answered += 1;
                if let Some(started) = run.started_ms {
                    durations.push(run.finished_ms.saturating_sub(started));
                }
            }
            RunStatus::Cancelled => {
                stats.cancelled += 1;
                of_bot.cancelled += 1;
            }
            _ => {
                stats.failed += 1;
                of_bot.failed += 1;
                let class = run.error_class.as_deref().unwrap_or("unknown");
                if class == RESTART_CLASS {
                    stats.interrupted_by_restart += 1;
                } else {
                    match stats
                        .error_classes
                        .iter_mut()
                        .find(|entry| entry.class == class)
                    {
                        Some(entry) => entry.count += 1,
                        None => stats.error_classes.push(ErrorClass {
                            class: class.to_owned(),
                            count: 1,
                        }),
                    }
                }
            }
        }
        // Only a chat run is known to have asked for the primary model: a
        // run started over HTTP may name any model.
        if chat_bot.is_some()
            && run.status == RunStatus::Completed
            && run
                .model
                .as_deref()
                .is_some_and(|model| model != primary_model)
        {
            stats.fallback_runs += 1;
        }
    }
    stats.by_bot.sort_by(|a, b| {
        let total = |entry: &BotRuns| entry.answered + entry.failed + entry.cancelled;
        total(b).cmp(&total(a)).then_with(|| a.bot.cmp(&b.bot))
    });
    stats
        .error_classes
        .sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.class.cmp(&b.class)));
    durations.sort_unstable();
    if let Some(last) = durations.len().checked_sub(1) {
        stats.median_ms = Some(durations[last / 2]);
        // Nearest rank: the smallest value with 95% of the runs at or below it.
        stats.p95_ms = Some(durations[(durations.len() * 95).div_ceil(100).max(1) - 1]);
    }
    stats
}

fn token_stats(rows: &[crate::persist::UsageRow], budgets: &BudgetSettings) -> TokenStats {
    let total_of =
        |row: &crate::persist::UsageRow| row.input_tokens.saturating_add(row.output_tokens);
    let mut stats = TokenStats {
        daily_tokens_global: budgets.daily_tokens_global,
        daily_tokens_per_bot: budgets.daily_tokens_per_bot,
        daily_tokens_per_user: budgets.daily_tokens_per_user,
        ..TokenStats::default()
    };
    for row in rows {
        stats.total = stats.total.saturating_add(total_of(row));
        stats.turns = stats.turns.saturating_add(row.turns);
        match stats.by_bot.iter_mut().find(|bot| bot.bot == row.bot_id) {
            Some(bot) => {
                bot.total = bot.total.saturating_add(total_of(row));
                bot.turns = bot.turns.saturating_add(row.turns);
            }
            None => stats.by_bot.push(BotTokens {
                bot: row.bot_id.clone(),
                total: total_of(row),
                turns: row.turns,
            }),
        }
    }
    stats
        .by_bot
        .sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.bot.cmp(&b.bot)));
    // The ledger returns its rows largest first.
    stats.top_users = rows
        .iter()
        .filter(|row| total_of(row) > 0)
        .take(TOP_USERS)
        .map(|row| UserTokens {
            subject: row.subject.clone(),
            bot: row.bot_id.clone(),
            total: total_of(row),
        })
        .collect();
    stats
}

async fn backup_stats(
    monitor: &crate::backup::BackupMonitor,
    from_ms: u64,
    to_ms: u64,
    now_ms: u64,
) -> BackupStats {
    let health = monitor.health(now_ms).await;
    let sets = crate::backup::list_sets(&monitor.settings.directory)
        .await
        .unwrap_or_default();
    let of_day: Vec<&crate::backup::SetInfo> = sets
        .iter()
        .filter(|set| (from_ms..to_ms).contains(&set.created_at_ms))
        .collect();
    // The listing is newest first.
    let failure = of_day.iter().find_map(|set| set.failure());
    BackupStats {
        sets_written: of_day.iter().filter(|set| set.good()).count() as u64,
        sets_failed: of_day.iter().filter(|set| !set.good()).count() as u64,
        newest_good_set_ms: health.last_success_ms,
        newest_good_set_age_ms: health.last_success_ms.map(|at| now_ms.saturating_sub(at)),
        last_error: failure.or(health.last_error),
        overdue: health.overdue,
    }
}

/// Builds the digest of `day` (`YYYY-MM-DD`, UTC) from stored data.
/// `bots` is the socket state now.
pub async fn build(
    sources: &DigestSources,
    day: &str,
    now_ms: u64,
    bots: Vec<LiveBot>,
) -> Result<Digest, String> {
    let from_ms = day_start_ms(day).ok_or_else(|| format!("{day:?} is not a YYYY-MM-DD day"))?;
    let to_ms = from_ms + DAY_MS;
    let runs = sources.executions.finished_runs(from_ms, to_ms).await?;
    let usage = sources.executions.usage_rows(day).await?;
    let backups = match &sources.backup {
        Some(monitor) => Some(backup_stats(monitor, from_ms, to_ms, now_ms).await),
        None => None,
    };
    let reminders = match &sources.reminders {
        Some(store) => Some(store.counts(from_ms as i64, to_ms as i64).await?),
        None => None,
    };
    Ok(Digest {
        day: day.to_owned(),
        runs: run_stats(&runs, &sources.primary_model, &sources.main_bot),
        tokens: token_stats(&usage, &sources.budgets),
        backups,
        discord: DiscordStats {
            bots,
            outbox_given_up: sources.executions.outbox_given_up(from_ms, to_ms).await?,
        },
        reminders,
    })
}

/// `1234567` as `1,234,567`.
fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A duration in the largest unit that keeps it readable.
fn span(ms: u64) -> String {
    match ms {
        0..=999 => format!("{ms}ms"),
        1_000..=59_999 => format!("{:.1}s", ms as f64 / 1000.0),
        60_000..=3_599_999 => format!("{}m {}s", ms / 60_000, ms % 60_000 / 1000),
        _ => format!("{}h {}m", ms / HOUR_MS, ms % HOUR_MS / 60_000),
    }
}

/// ` of 500,000 (36%)` when a limit is set.
fn against(used: u64, limit: Option<u64>) -> String {
    match limit {
        Some(limit) if limit > 0 => format!(
            " of {} ({}%)",
            grouped(limit),
            (used as u128 * 100 / limit as u128).min(999)
        ),
        _ => String::new(),
    }
}

/// `3 runs`, `1 run`.
fn counted(count: u64, one: &str, many: &str) -> String {
    format!("{} {}", grouped(count), if count == 1 { one } else { many })
}

/// A ledger subject as Discord shows it: a user id becomes a mention (the
/// post allows no mention to ping), anything else stays as it is.
fn subject(subject: &str) -> String {
    if !subject.is_empty() && subject.bytes().all(|byte| byte.is_ascii_digit()) {
        format!("<@{subject}>")
    } else {
        subject.to_owned()
    }
}

fn clip(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or_default();
    line.chars().take(max).collect()
}

/// The digest as one Discord message of at most [`MAX_CHARS`] characters:
/// a headline, then one block per part of the day that has something to
/// say. A day without anything is the headline alone.
pub fn render(digest: &Digest) -> String {
    let runs = &digest.runs;
    let ran = runs.answered + runs.failed + runs.cancelled;
    let mut lines = Vec::new();
    lines.push(if ran == 0 && digest.tokens.total == 0 {
        format!(
            "📊 **Daily digest, {} (UTC):** no runs. AgentOS is up.",
            digest.day
        )
    } else {
        format!("📊 **Daily digest, {} (UTC)**", digest.day)
    });

    if ran > 0 {
        let mut line = format!(
            "**Runs:** {} answered, {} failed, {} cancelled.",
            grouped(runs.answered),
            grouped(runs.failed),
            grouped(runs.cancelled)
        );
        if let (Some(median), Some(p95)) = (runs.median_ms, runs.p95_ms) {
            line.push_str(&format!(" Median {}, p95 {}.", span(median), span(p95)));
        }
        lines.push(line);
        if runs.by_bot.len() > 1 {
            for bot in runs.by_bot.iter().take(MAX_BOT_LINES) {
                lines.push(format!(
                    "• {}: {} answered, {} failed, {} cancelled",
                    bot.bot,
                    grouped(bot.answered),
                    grouped(bot.failed),
                    grouped(bot.cancelled)
                ));
            }
            if let Some(more) = runs
                .by_bot
                .len()
                .checked_sub(MAX_BOT_LINES)
                .filter(|n| *n > 0)
            {
                lines.push(format!("• and {more} more"));
            }
        }
        if !runs.error_classes.is_empty() {
            let classes: Vec<String> = runs
                .error_classes
                .iter()
                .take(TOP_ERRORS)
                .map(|entry| format!("{} {}", clip(&entry.class, 40), grouped(entry.count)))
                .collect();
            lines.push(format!("Errors: {}.", classes.join(", ")));
        }
        if runs.interrupted_by_restart > 0 {
            lines.push(format!(
                "Restarts cut off {}.",
                counted(runs.interrupted_by_restart, "run", "runs")
            ));
        }
        if runs.fallback_runs > 0 {
            lines.push(format!(
                "A fallback model answered {} (primary {}).",
                counted(runs.fallback_runs, "run", "runs"),
                clip(&runs.primary_model, 80)
            ));
        }
    }

    let tokens = &digest.tokens;
    if tokens.total > 0 {
        lines.push(format!(
            "**Tokens:** {}{} in {}.",
            grouped(tokens.total),
            against(tokens.total, tokens.daily_tokens_global),
            counted(tokens.turns, "turn", "turns")
        ));
        let several = tokens.by_bot.len() > 1;
        if several || tokens.daily_tokens_per_bot.is_some() {
            for bot in tokens.by_bot.iter().take(MAX_BOT_LINES) {
                lines.push(format!(
                    "• {}: {}{}",
                    bot.bot,
                    grouped(bot.total),
                    against(bot.total, tokens.daily_tokens_per_bot)
                ));
            }
            if let Some(more) = tokens
                .by_bot
                .len()
                .checked_sub(MAX_BOT_LINES)
                .filter(|n| *n > 0)
            {
                lines.push(format!("• and {more} more"));
            }
        }
        let users: Vec<String> = tokens
            .top_users
            .iter()
            .map(|user| {
                format!(
                    "{} {}{}{}",
                    subject(&user.subject),
                    grouped(user.total),
                    against(user.total, tokens.daily_tokens_per_user),
                    if several {
                        format!(" with {}", user.bot)
                    } else {
                        String::new()
                    }
                )
            })
            .collect();
        if !users.is_empty() {
            lines.push(format!("Top users: {}.", users.join(", ")));
        }
    }

    if let Some(backups) = &digest.backups {
        let mut line = format!(
            "**Backups:** {} written, ",
            counted(backups.sets_written, "set", "sets")
        );
        line.push_str(&match backups.newest_good_set_age_ms {
            Some(age) => format!("newest good set {} old.", span(age)),
            None => "no good set yet.".to_owned(),
        });
        if backups.sets_failed > 0 {
            line.push_str(&format!(
                " {} failed.",
                counted(backups.sets_failed, "set", "sets")
            ));
        }
        if backups.overdue {
            line.push_str(" ⚠️ Overdue.");
        }
        if let Some(error) = &backups.last_error {
            line.push_str(&format!(" Last error: {}", clip(error, 150)));
        }
        lines.push(line);
    }

    let mut discord = Vec::new();
    for bot in &digest.discord.bots {
        if let Some(code) = bot.fatal_close_code {
            discord.push(format!(
                "bot {} is stopped (close code {code})",
                bot.application_id
            ));
        } else if bot.reconnects > 0 {
            discord.push(format!(
                "bot {} reconnected {} since the server started",
                bot.application_id,
                counted(bot.reconnects, "time", "times")
            ));
        }
    }
    if let Some(more) = discord.len().checked_sub(MAX_BOT_LINES).filter(|n| *n > 0) {
        discord.truncate(MAX_BOT_LINES);
        discord.push(format!("{more} more bots with reconnects or stopped"));
    }
    if digest.discord.outbox_given_up > 0 {
        discord.push(format!(
            "{} given up",
            counted(digest.discord.outbox_given_up, "message", "messages")
        ));
    }
    if !discord.is_empty() {
        lines.push(format!("**Discord:** {}.", discord.join(", ")));
    }

    if let Some(reminders) = digest
        .reminders
        .filter(|counts| counts.fired + counts.failed + counts.pending + counts.paused > 0)
    {
        let mut line = format!(
            "**Reminders:** {} fired, {} failed, {} pending",
            grouped(reminders.fired),
            grouped(reminders.failed),
            grouped(reminders.pending)
        );
        if reminders.paused > 0 {
            line.push_str(&format!(", {} paused", grouped(reminders.paused)));
        }
        line.push('.');
        lines.push(line);
    }

    fit(&lines)
}

/// Joins the lines, leaving out trailing ones (and saying so) when the
/// message would pass [`MAX_CHARS`].
fn fit(lines: &[String]) -> String {
    let full = lines.join("\n");
    if full.chars().count() <= MAX_CHARS {
        return full;
    }
    let budget = MAX_CHARS - SHORTENED.chars().count() - 1;
    let mut out = String::new();
    let mut used = 0;
    for line in lines {
        let cost = line.chars().count() + 1;
        if used + cost > budget {
            break;
        }
        out.push_str(line);
        out.push('\n');
        used += cost;
    }
    out.push_str(SHORTENED);
    out
}

/// Posts the digest when one is due at `now_ms` and none was posted for
/// that day yet. `post` reports whether the channel accepted the message.
/// Returns the text that was posted, `None` when nothing was due.
pub async fn post_if_due<F, Fut>(
    sources: &DigestSources,
    settings: DigestSettings,
    now_ms: u64,
    bots: Vec<LiveBot>,
    post: F,
) -> Result<Option<String>, String>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let day = target_day(now_ms, settings.hour_utc);
    if sources.executions.has_usage_mark(&day, MARK).await? {
        return Ok(None);
    }
    let text = render(&build(sources, &day, now_ms, bots).await?);
    if !post(text.clone()).await {
        return Err(format!("the digest of {day} could not be posted"));
    }
    sources.executions.claim_usage_mark(&day, MARK).await?;
    Ok(Some(text))
}

/// Posts the digest to `channel` once a day until shutdown.
pub async fn run_scheduler(
    sources: DigestSources,
    settings: DigestSettings,
    bots: Arc<crate::gateway::BotRouter>,
    channel: String,
    clock: Arc<dyn Clock>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(TICK) => {}
        }
        let posted = post_if_due(
            &sources,
            settings,
            clock.now_ms(),
            live_bots(&bots),
            |text| {
                let (bots, channel) = (bots.clone(), channel.clone());
                async move { crate::alerts::post(&bots, &channel, &text).await }
            },
        )
        .await;
        match posted {
            Ok(Some(_)) => tracing::info!("owner digest posted"),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "owner digest not posted; trying again"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

    use super::*;
    use crate::budgets::UsageAccount;

    /// 2026-03-01T00:00:00Z.
    const DAY: u64 = 1_772_323_200_000;
    const MINUTE_MS: u64 = 60_000;

    struct Fixture {
        pool: SqlitePool,
        sources: DigestSources,
        dir: tempfile::TempDir,
    }

    async fn open_pool(path: &std::path::Path) -> SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true),
            )
            .await
            .expect("pool")
    }

    impl Fixture {
        async fn start() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            Self::open(dir).await
        }

        /// Opens the stores of `dir`, as a restarted process would.
        async fn open(dir: tempfile::TempDir) -> Self {
            let pool = open_pool(&dir.path().join("db.sqlite3")).await;
            let executions = Arc::new(
                ExecutionStore::with_pool(pool.clone())
                    .await
                    .expect("store"),
            );
            Self {
                pool,
                sources: DigestSources {
                    executions,
                    budgets: BudgetSettings::default(),
                    primary_model: "anthropic/primary".into(),
                    main_bot: "111".into(),
                    backup: None,
                    reminders: None,
                },
                dir,
            }
        }

        async fn restart(self) -> Self {
            let Self { pool, sources, dir } = self;
            drop(sources);
            pool.close().await;
            Self::open(dir).await
        }

        /// One terminal execution. `key` is its idempotency key, `took_ms`
        /// its duration when it started at all.
        #[allow(clippy::too_many_arguments)]
        async fn run(
            &self,
            id: &str,
            status: &str,
            key: Option<&str>,
            finished_ms: u64,
            took_ms: Option<u64>,
            model: &str,
            error_class: Option<&str>,
        ) {
            sqlx::query(
                "INSERT INTO executions (id, session_id, status, model, input_text, \
                 error_class, created_ms, started_ms, finished_ms, principal, idempotency_key) \
                 VALUES (?, 's', ?, ?, 'hi', ?, ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(status)
            .bind(model)
            .bind(error_class)
            .bind(finished_ms as i64)
            .bind(took_ms.map(|took| (finished_ms - took) as i64))
            .bind(finished_ms as i64)
            .bind(format!("gateway:{id}"))
            .bind(key)
            .execute(&self.pool)
            .await
            .expect("execution row");
        }

        async fn spend(&self, day: &str, bot: &str, user: &str, tokens: u64) {
            self.sources
                .executions
                .record_usage(
                    day,
                    &UsageAccount::for_caller(bot, user, "member"),
                    tokens,
                    0,
                )
                .await
                .expect("usage");
        }

        async fn dead_message(&self, at_ms: u64) {
            sqlx::query(
                "INSERT INTO gateway_outbox (created_ms, kind, severity, channel_id, \
                 payload_json, state, attempts, next_attempt_ms) \
                 VALUES (?, 'attention', 'information', 'chan', '{}', 'dead', 6, ?)",
            )
            .bind(at_ms as i64)
            .bind(at_ms as i64)
            .execute(&self.pool)
            .await
            .expect("outbox row");
        }

        async fn digest(&self, day: &str, now_ms: u64, bots: Vec<LiveBot>) -> Digest {
            build(&self.sources, day, now_ms, bots)
                .await
                .expect("digest")
        }
    }

    /// Records what the scheduler posts; `accept` is what the channel says.
    struct Channel {
        posts: Mutex<Vec<String>>,
        accept: bool,
    }

    impl Channel {
        fn new(accept: bool) -> Self {
            Self {
                posts: Mutex::new(Vec::new()),
                accept,
            }
        }

        fn posts(&self) -> Vec<String> {
            self.posts.lock().expect("posts").clone()
        }
    }

    async fn tick(fx: &Fixture, hour_utc: u8, now_ms: u64, channel: &Channel) -> Option<String> {
        let settings = DigestSettings {
            enabled: true,
            hour_utc,
        };
        post_if_due(
            &fx.sources,
            settings,
            now_ms,
            Vec::new(),
            |text| async move {
                channel.posts.lock().expect("posts").push(text);
                channel.accept
            },
        )
        .await
        .ok()
        .flatten()
    }

    fn bot(id: &str, reconnects: u64, fatal: Option<u16>) -> LiveBot {
        LiveBot {
            application_id: id.into(),
            connected: fatal.is_none(),
            reconnects,
            fatal_close_code: fatal,
        }
    }

    #[test]
    fn the_target_day_is_the_last_completed_day_whose_hour_has_passed() {
        assert_eq!(target_day(DAY + DAY_MS, 0), "2026-03-01");
        assert_eq!(target_day(DAY + DAY_MS - 1, 0), "2026-02-28");
        assert_eq!(target_day(DAY + DAY_MS + 5 * HOUR_MS, 6), "2026-02-28");
        assert_eq!(target_day(DAY + DAY_MS + 6 * HOUR_MS, 6), "2026-03-01");
        assert_eq!(day_start_ms("2026-03-01"), Some(DAY));
        for bad in [
            "2026-3-1",
            "2026-02-30",
            "yesterday",
            "",
            "2026-03-01T00:00",
        ] {
            assert_eq!(day_start_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn numbers_and_durations_read_at_a_glance() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_000), "1,000");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(span(850), "850ms");
        assert_eq!(span(8_400), "8.4s");
        assert_eq!(span(125_000), "2m 5s");
        assert_eq!(span(2 * HOUR_MS + 5 * MINUTE_MS), "2h 5m");
        assert_eq!(against(50, Some(200)), " of 200 (25%)");
        assert_eq!(against(50, None), "");
        assert_eq!(subject("42"), "<@42>");
        assert_eq!(subject("principal:peer"), "principal:peer");
    }

    #[tokio::test]
    async fn a_seeded_day_is_summarised_from_stored_rows() {
        let mut fx = Fixture::start().await;
        fx.sources.budgets = BudgetSettings {
            daily_tokens_per_bot: Some(300_000),
            daily_tokens_per_user: Some(100_000),
            daily_tokens_global: Some(500_000),
            ..BudgetSettings::default()
        };
        let at = |minutes: u64| DAY + 9 * HOUR_MS + minutes * MINUTE_MS;
        let primary = "anthropic/primary";
        // The main bot: three answers (2 s, 4 s, 40 s), one of them by a
        // fallback, one provider failure and one run a restart cut off.
        fx.run(
            "a1",
            "completed",
            Some("discord:chat:1"),
            at(1),
            Some(2_000),
            primary,
            None,
        )
        .await;
        fx.run(
            "a2",
            "completed",
            Some("discord:chat:2"),
            at(2),
            Some(4_000),
            primary,
            None,
        )
        .await;
        fx.run(
            "a3",
            "completed",
            Some("discord:chat:3"),
            at(3),
            Some(40_000),
            "mock/backup",
            None,
        )
        .await;
        fx.run(
            "a4",
            "failed",
            Some("discord:chat:4"),
            at(4),
            Some(1_000),
            primary,
            Some("provider"),
        )
        .await;
        fx.run(
            "a5",
            "failed",
            Some("discord:chat:5"),
            at(5),
            None,
            primary,
            Some(RESTART_CLASS),
        )
        .await;
        // An extra bot: one answer (6 s), one cancelled, two failures.
        fx.run(
            "b1",
            "completed",
            Some("discord:222:chat:6"),
            at(6),
            Some(6_000),
            primary,
            None,
        )
        .await;
        fx.run(
            "b2",
            "cancelled",
            Some("discord:222:chat:7"),
            at(7),
            Some(500),
            primary,
            None,
        )
        .await;
        fx.run(
            "b3",
            "failed",
            Some("discord:222:chat:8"),
            at(8),
            Some(500),
            primary,
            Some("provider"),
        )
        .await;
        fx.run(
            "b4",
            "failed",
            Some("discord:222:chat:9"),
            at(9),
            Some(500),
            primary,
            Some("tool"),
        )
        .await;
        // Over HTTP with its own model: not a fallback.
        fx.run(
            "h1",
            "completed",
            None,
            at(10),
            Some(8_000),
            "other/model",
            None,
        )
        .await;
        // The days around it are not counted.
        fx.run(
            "y1",
            "completed",
            Some("discord:chat:10"),
            DAY - 1,
            Some(1_000),
            primary,
            None,
        )
        .await;
        fx.run(
            "t1",
            "failed",
            Some("discord:chat:11"),
            DAY + DAY_MS,
            None,
            primary,
            Some("tool"),
        )
        .await;

        fx.spend("2026-03-01", "111", "42", 90_000).await;
        fx.spend("2026-03-01", "111", "77", 30_000).await;
        fx.spend("2026-03-01", "222", "42", 50_000).await;
        fx.spend("2026-03-01", "222", "91", 12_340).await;
        fx.spend("2026-02-28", "111", "42", 999_999).await;
        fx.dead_message(at(30)).await;
        fx.dead_message(DAY - 5).await;

        // Backups: two good sets and a failed one in the day, a newer good
        // set after it.
        let backups = fx.dir.path().join("backups");
        let write_set = |at_ms: u64, ok: bool| {
            let directory = backups.join(crate::backup::set_name(at_ms));
            async move {
                tokio::fs::create_dir_all(&directory).await.expect("set");
                let files = if ok {
                    serde_json::json!([])
                } else {
                    serde_json::json!([{ "name": "agentos", "source": "db.sqlite3", "bytes": 0,
                        "ok": false, "error": "disk full" }])
                };
                let manifest =
                    serde_json::json!({ "createdAtMs": at_ms, "ok": ok, "files": files });
                tokio::fs::write(
                    directory.join(crate::backup::MANIFEST),
                    serde_json::to_vec(&manifest).expect("manifest"),
                )
                .await
                .expect("manifest");
            }
        };
        write_set(DAY + 6 * HOUR_MS, true).await;
        write_set(DAY + 12 * HOUR_MS, true).await;
        write_set(DAY + 18 * HOUR_MS, false).await;
        write_set(DAY + DAY_MS, true).await;
        fx.sources.backup = Some(Arc::new(crate::backup::BackupMonitor::new(
            crate::backup::BackupSettings {
                enabled: true,
                directory: backups.clone(),
                interval: std::time::Duration::from_secs(6 * 3600),
                keep: 14,
                sources: Vec::new(),
            },
            DAY,
        )));

        // Reminders: two fired and one failed in the day, one still pending.
        let reminders = Arc::new(
            crate::reminders::ReminderStore::open(&fx.dir.path().join("reminders.sqlite3"))
                .await
                .expect("reminders"),
        );
        let far = (DAY + 400 * DAY_MS) as i64;
        let id = reminders
            .add("42", "", "chan", "stretch", far)
            .await
            .expect("add");
        for (minutes, ok) in [(1, true), (2, true), (3, false)] {
            reminders
                .record_fire(id, at(minutes) as i64, ok)
                .await
                .expect("fire");
        }
        reminders
            .record_fire(id, (DAY + DAY_MS) as i64, true)
            .await
            .expect("fire");
        fx.sources.reminders = Some(reminders);

        let now = DAY + DAY_MS + 2 * HOUR_MS;
        let digest = fx
            .digest(
                "2026-03-01",
                now,
                vec![bot("111", 3, None), bot("222", 0, Some(4014))],
            )
            .await;
        assert_eq!(
            (
                digest.runs.answered,
                digest.runs.failed,
                digest.runs.cancelled
            ),
            (5, 4, 1)
        );
        assert_eq!(
            (digest.runs.median_ms, digest.runs.p95_ms),
            (Some(6_000), Some(40_000))
        );
        assert_eq!(digest.runs.fallback_runs, 1);
        assert_eq!(digest.tokens.total, 182_340);
        assert_eq!(digest.discord.outbox_given_up, 1);
        let text = render(&digest);
        assert_eq!(
            text,
            "📊 **Daily digest, 2026-03-01 (UTC)**\n\
             **Runs:** 5 answered, 4 failed, 1 cancelled. Median 6.0s, p95 40.0s.\n\
             • 111: 3 answered, 2 failed, 0 cancelled\n\
             • 222: 1 answered, 2 failed, 1 cancelled\n\
             • api: 1 answered, 0 failed, 0 cancelled\n\
             Errors: provider 2, tool 1.\n\
             Restarts cut off 1 run.\n\
             A fallback model answered 1 run (primary anthropic/primary).\n\
             **Tokens:** 182,340 of 500,000 (36%) in 4 turns.\n\
             • 111: 120,000 of 300,000 (40%)\n\
             • 222: 62,340 of 300,000 (20%)\n\
             Top users: <@42> 90,000 of 100,000 (90%) with 111, \
             <@42> 50,000 of 100,000 (50%) with 222, \
             <@77> 30,000 of 100,000 (30%) with 111.\n\
             **Backups:** 2 sets written, newest good set 2h 0m old. 1 set failed. \
             Last error: agentos: disk full\n\
             **Discord:** bot 111 reconnected 3 times since the server started, \
             bot 222 is stopped (close code 4014), 1 message given up.\n\
             **Reminders:** 2 fired, 1 failed, 1 pending."
        );
        assert!(text.chars().count() <= MAX_CHARS);
        assert!(!text.contains('\u{2014}') && !text.contains('\u{2013}'));

        // The same data as JSON, in the field names the route serves.
        let json = serde_json::to_value(&digest).expect("json");
        assert_eq!(json["day"], "2026-03-01");
        assert_eq!(json["runs"]["byBot"][0]["bot"], "111");
        assert_eq!(json["runs"]["errorClasses"][0]["class"], "provider");
        assert_eq!(json["runs"]["interruptedByRestart"], 1);
        assert_eq!(json["tokens"]["byBot"][1]["total"], 62_340);
        assert_eq!(json["tokens"]["topUsers"][0]["subject"], "42");
        assert_eq!(json["backups"]["setsWritten"], 2);
        assert_eq!(json["discord"]["bots"][1]["fatalCloseCode"], 4014);
        assert_eq!(json["reminders"]["pending"], 1);
    }

    #[tokio::test]
    async fn an_empty_day_is_one_short_line() {
        let fx = Fixture::start().await;
        let digest = fx
            .digest("2026-03-01", DAY + DAY_MS, vec![bot("111", 0, None)])
            .await;
        assert_eq!(
            render(&digest),
            "📊 **Daily digest, 2026-03-01 (UTC):** no runs. AgentOS is up."
        );
        assert!(
            build(&fx.sources, "2026-3-1", DAY, Vec::new())
                .await
                .is_err(),
            "a malformed day is refused"
        );
    }

    #[tokio::test]
    async fn a_restart_neither_repeats_nor_skips_a_day() {
        let fx = Fixture::start().await;
        let channel = Channel::new(true);
        let midnight = DAY + DAY_MS; // the start of 2026-03-02

        let posted = tick(&fx, 0, midnight + 30_000, &channel).await;
        assert!(posted.is_some_and(|text| text.contains("2026-03-01")));
        assert!(tick(&fx, 0, midnight + 90_000, &channel).await.is_none());

        // A restart later the same day: the marker is on disk.
        let fx = fx.restart().await;
        assert!(
            tick(&fx, 0, midnight + 2 * HOUR_MS, &channel)
                .await
                .is_none()
        );
        assert!(
            tick(&fx, 0, midnight + 23 * HOUR_MS, &channel)
                .await
                .is_none()
        );
        assert_eq!(channel.posts().len(), 1);

        // A restart across midnight: the next day is posted once.
        let fx = fx.restart().await;
        let next = tick(&fx, 0, midnight + DAY_MS + 1_000, &channel).await;
        assert!(next.is_some_and(|text| text.contains("2026-03-02")));
        assert!(
            tick(&fx, 0, midnight + DAY_MS + 61_000, &channel)
                .await
                .is_none()
        );
        assert_eq!(channel.posts().len(), 2);
    }

    #[tokio::test]
    async fn a_missed_hour_is_posted_once_for_the_most_recent_day_only() {
        let fx = Fixture::start().await;
        let channel = Channel::new(true);
        // Posted at 06:00 UTC. Before the hour nothing is due for the day
        // that just ended.
        let first = DAY + DAY_MS + 6 * HOUR_MS;
        assert!(tick(&fx, 6, first, &channel).await.is_some());
        assert!(
            tick(&fx, 6, first + DAY_MS - MINUTE_MS, &channel)
                .await
                .is_none()
        );

        // Down for three days, back at 14:00: one post, for the last
        // completed day, and none for the days in between.
        let fx = fx.restart().await;
        let back = DAY + 5 * DAY_MS + 14 * HOUR_MS;
        let posted = tick(&fx, 6, back, &channel).await.expect("posted");
        assert!(posted.contains("2026-03-05"), "{posted}");
        assert!(tick(&fx, 6, back + MINUTE_MS, &channel).await.is_none());
        assert_eq!(channel.posts().len(), 2);
    }

    #[tokio::test]
    async fn a_post_that_fails_is_tried_again() {
        let fx = Fixture::start().await;
        let now = DAY + DAY_MS + MINUTE_MS;
        let refusing = Channel::new(false);
        assert!(tick(&fx, 0, now, &refusing).await.is_none());
        assert_eq!(refusing.posts().len(), 1, "it was tried");
        let accepting = Channel::new(true);
        assert!(tick(&fx, 0, now + MINUTE_MS, &accepting).await.is_some());
        assert!(
            tick(&fx, 0, now + 2 * MINUTE_MS, &accepting)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_long_digest_stays_under_the_discord_limit() {
        let fx = Fixture::start().await;
        let long = "x".repeat(120);
        for index in 0..40u64 {
            let bot = format!("9{index:017}");
            let key = format!("discord:{bot}:chat:{index}");
            fx.run(
                &format!("r{index}"),
                "failed",
                Some(&key),
                DAY + index * MINUTE_MS,
                Some(1_000),
                "anthropic/primary",
                Some(&format!("{long}{index}")),
            )
            .await;
            fx.spend(
                "2026-03-01",
                &bot,
                &format!("8{index:017}"),
                1_000_000_000 + index,
            )
            .await;
        }
        let bots = (0..40u64)
            .map(|index| bot(&format!("9{index:017}"), 1_000_000 + index, None))
            .collect();
        let digest = fx.digest("2026-03-01", DAY + DAY_MS, bots).await;
        assert_eq!(digest.runs.by_bot.len(), 40, "the JSON keeps every bot");
        let text = render(&digest);
        assert!(
            text.chars().count() <= MAX_CHARS,
            "{}",
            text.chars().count()
        );
        assert!(
            text.starts_with(
                "📊 **Daily digest, 2026-03-01 (UTC)**\n**Runs:** 0 answered, 40 failed"
            ),
            "{text}"
        );
        assert!(text.contains("• and 32 more"), "{text}");
        assert!(
            text.contains("32 more bots with reconnects or stopped"),
            "{text}"
        );
    }

    #[test]
    fn lines_that_do_not_fit_are_left_out_and_the_message_says_so() {
        let short = vec!["one".to_owned(), "two".to_owned()];
        assert_eq!(fit(&short), "one\ntwo");
        // Multi-byte characters count as one, as Discord counts them.
        let lines: Vec<String> = (0..30)
            .map(|index| format!("{index} {}", "é".repeat(98)))
            .collect();
        let text = fit(&lines);
        assert!(
            text.chars().count() <= MAX_CHARS,
            "{}",
            text.chars().count()
        );
        assert!(
            text.starts_with("0 é") && text.ends_with(SHORTENED),
            "{text}"
        );
        assert!(
            text.lines().count() > 15,
            "whole lines are kept while they fit"
        );
        let exact = vec!["y".repeat(MAX_CHARS)];
        assert_eq!(fit(&exact).chars().count(), MAX_CHARS);
        let over = vec!["y".repeat(MAX_CHARS + 1)];
        assert_eq!(fit(&over), SHORTENED);
    }
}
