//! What was used today and in the last 7 days, and how much of the Claude
//! plan is left: for `/usage` in the chat and for `agentos usage`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use agentos::session::{SessionStore, UsageSlice};
use agentos_core::model::Usage;
use agentos_core::plan_limits::{self, PlanLimits, PlanWindow};
use serde::Serialize;

use crate::acp::records::{now_ms, write_private};
use crate::config_resolve::ResolvedConfig;

/// Days that the history covers, today included.
pub const DAYS: usize = 7;

/// Tokens together, with what is known of the cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Total {
    /// Runs in the history, and model calls in a session.
    pub count: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    /// The input for which it is known what came from the cache.
    #[serde(skip)]
    cache_known: u64,
}

impl Total {
    pub fn add_call(&mut self, usage: &Usage) {
        self.count += 1;
        self.input_tokens += usage.input_tokens;
        self.cached_input_tokens += usage.cached_input_tokens;
        self.output_tokens += usage.output_tokens;
        self.cache_known += usage.input_tokens;
    }

    fn add_slice(&mut self, slice: &UsageSlice) {
        self.count += slice.runs;
        self.input_tokens += slice.input_tokens;
        self.cached_input_tokens += slice.cached_input_tokens;
        self.output_tokens += slice.output_tokens;
        self.cache_known += slice.cache_known_input_tokens;
    }

    pub fn tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }

    /// The part of the input that came from the cache, in percent. `None`
    /// when no run recorded it.
    pub fn cached_percent(&self) -> Option<u64> {
        (self.cache_known > 0).then(|| self.cached_input_tokens * 100 / self.cache_known)
    }
}

/// What the runs in a session store used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct History {
    /// What it covers, in words.
    pub covers: String,
    pub today: Total,
    pub week: Total,
    /// The week by model, the most used first.
    pub models: Vec<(String, Total)>,
    /// Tokens of each day, the oldest first and today last.
    pub days: Vec<u64>,
}

pub async fn history(
    store: &dyn SessionStore,
    resolved: &ResolvedConfig,
) -> Result<History, String> {
    let starts = day_starts(now_ms());
    let slices = store.usage_since(starts[0]).await;
    let slices = slices.map_err(|e| format!("could not read the usage: {e}"))?;
    Ok(History {
        covers: match resolved.session_database_url {
            Some(_) => "everything in the shared database",
            None => "this folder",
        }
        .into(),
        ..add_up(&slices, &starts)
    })
}

fn add_up(slices: &[UsageSlice], starts: &[u64; DAYS]) -> History {
    let mut history = History {
        days: vec![0; DAYS],
        ..History::default()
    };
    let mut models = BTreeMap::<&str, Total>::new();
    for slice in slices {
        let Some(day) = starts.iter().rposition(|start| *start <= slice.at_ms) else {
            continue;
        };
        history.week.add_slice(slice);
        models.entry(&slice.model).or_default().add_slice(slice);
        history.days[day] += slice.input_tokens + slice.output_tokens;
        if day == DAYS - 1 {
            history.today.add_slice(slice);
        }
    }
    history.models = models
        .into_iter()
        .map(|(model, total)| (model.to_owned(), total))
        .collect();
    history
        .models
        .sort_by_key(|(_, total)| std::cmp::Reverse(total.tokens()));
    history
}

/// When each of the last days began on the clock of this computer.
fn day_starts(now_ms: u64) -> [u64; DAYS] {
    let now = (now_ms / 1000) as libc::time_t;
    std::array::from_fn(|day| {
        let back = DAYS - 1 - day;
        // SAFETY: `tm` is plain data that both calls only read and write;
        // all zero is a valid value of it.
        let start = unsafe {
            let mut time: libc::tm = std::mem::zeroed();
            libc::localtime_r(&now, &mut time);
            (time.tm_hour, time.tm_min, time.tm_sec) = (0, 0, 0);
            // `mktime` takes a day before the first of the month, and finds
            // out by itself whether summer time counted then.
            time.tm_mday -= back as i32;
            time.tm_isdst = -1;
            libc::mktime(&mut time)
        };
        u64::try_from(start).unwrap_or_default() * 1000
    })
}

/// The name of a window for people.
pub fn window_name(window: &PlanWindow) -> String {
    match window.name.as_str() {
        "five_hour" => "5h".into(),
        "seven_day" => "week".into(),
        // Such as `seven_day_opus`.
        other => other.replace("seven_day_", "week ").replace('_', " "),
    }
}

/// How much of a window is used now, in percent: `None` when it began anew
/// after the provider spoke, so that nothing is known of it.
pub fn percent(window: &PlanWindow, now_ms: u64) -> Option<u64> {
    let is_over = window.resets_at_ms.is_some_and(|at| at <= now_ms);
    (!is_over).then_some((window.used.clamp(0.0, 1.0) * 100.0).round() as u64)
}

/// When a window begins anew.
pub fn resets(window: &PlanWindow, now_ms: u64) -> String {
    match window.resets_at_ms.map(|at| at.checked_sub(now_ms)) {
        Some(Some(left)) if left > 0 => format!("resets in {}", span(left)),
        Some(_) => "has reset; the next answer brings the number".into(),
        None => String::new(),
    }
}

/// How old the numbers are.
pub fn age(limits: &PlanLimits, now_ms: u64) -> String {
    match now_ms.saturating_sub(limits.at_ms) {
        0..60_000 => "as of just now".into(),
        // Whole minutes that have passed, while `span` rounds up.
        old => format!("as of {} ago", span(old / 60_000 * 60_000)),
    }
}

/// `3d 4h`, `1h 58m` or `12m`.
fn span(ms: u64) -> String {
    let minutes = ms.div_ceil(60_000);
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, minutes) => format!("{minutes}m"),
        (0, hours, minutes) => format!("{hours}h {minutes}m"),
        (days, hours, _) => format!("{days}d {hours}h"),
    }
}

fn file() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join(".agentos/plan-limits.json"))
}

/// The limits that some AgentOS on this computer heard last.
pub fn last_limits() -> Option<PlanLimits> {
    let mut limits: PlanLimits = serde_json::from_slice(&std::fs::read(file()?).ok()?).ok()?;
    limits.windows.sort_by(|a, b| a.name.cmp(&b.name));
    Some(limits)
}

/// Keeps what the provider says for the next start, and gives it to `tell`,
/// as long as this process runs.
pub fn follow_limits(tell: impl Fn(PlanLimits) + Send + 'static) {
    tokio::spawn(async move {
        let mut limits = plan_limits::watch();
        while limits.changed().await.is_ok() {
            let Some(now) = limits.borrow_and_update().clone() else {
                continue;
            };
            if let (Some(file), Ok(bytes)) = (file(), serde_json::to_vec(&now))
                && let Err(error) = write_private(&file, &bytes)
            {
                tracing::warn!(%error, "the limits of the plan are not kept");
            }
            tell(now);
        }
    });
}

/// `agentos usage`.
pub async fn run(
    resolved: &ResolvedConfig,
    store: &dyn SessionStore,
    as_json: bool,
) -> anyhow::Result<()> {
    let history = history(store, resolved).await.map_err(anyhow::Error::msg)?;
    let limits = last_limits();
    let text = match as_json {
        true => {
            let models = history.models.iter().map(|(model, total)| {
                let mut total = serde_json::to_value(total).unwrap_or_default();
                total["model"] = model.as_str().into();
                total
            });
            let doc = serde_json::json!({
                "plan": limits, "covers": history.covers,
                "today": history.today, "week": history.week,
                "models": models.collect::<Vec<_>>(), "days": history.days,
            });
            format!("{doc:#}\n")
        }
        false => as_text(&history, limits.as_ref(), now_ms()),
    };
    use std::io::Write as _;
    // Whoever reads it may have enough, such as `head`.
    let _ = std::io::stdout().write_all(text.as_bytes());
    Ok(())
}

fn as_text(history: &History, limits: Option<&PlanLimits>, now_ms: u64) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if let Some(limits) = limits {
        let _ = writeln!(out, "Claude plan, {}", age(limits, now_ms));
        for window in &limits.windows {
            let used = percent(window, now_ms).map_or("?".into(), |used| format!("{used}%"));
            let name = window_name(window);
            let _ = writeln!(out, "  {name:<12}{used:>5}  {}", resets(window, now_ms));
        }
        out.push('\n');
    }
    let _ = writeln!(out, "AgentOS, {}", history.covers);
    let _ = writeln!(
        out,
        "  {:<28}{:>8}{:>12}{:>8}{:>6}",
        "", "input", "from cache", "output", "runs"
    );
    let lines = [("today", &history.today), ("last 7 days", &history.week)];
    let models = history.models.iter().map(|(name, total)| (&**name, total));
    for (name, total) in lines.into_iter().chain(models) {
        let _ = writeln!(
            out,
            "  {name:<28}{:>8}{:>12}{:>8}{:>6}",
            crate::tui::tokens(total.input_tokens),
            cache(total),
            crate::tui::tokens(total.output_tokens),
            total.count
        );
    }
    out
}

/// The part from the cache for a table.
pub fn cache(total: &Total) -> String {
    total
        .cached_percent()
        .map_or("-".into(), |part| format!("{part}%"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600_000;

    fn window(name: &str, used: f64, resets_at_ms: u64) -> PlanWindow {
        PlanWindow {
            name: name.into(),
            used,
            resets_at_ms: Some(resets_at_ms),
        }
    }

    // spec: usage.R-001, usage.R-002
    #[test]
    fn a_window_says_how_full_it_is_until_it_resets() {
        let five = window("five_hour", 0.034, 10 * HOUR);
        assert_eq!(window_name(&five), "5h");
        assert_eq!(percent(&five, 8 * HOUR), Some(3));
        assert_eq!(resets(&five, 8 * HOUR + 120_000), "resets in 1h 58m");
        assert_eq!(resets(&five, 0), "resets in 10h 0m");
        assert_eq!(percent(&five, 10 * HOUR), None);
        assert!(resets(&five, 11 * HOUR).starts_with("has reset"));
        let week = window("seven_day_opus", 1.2, 80 * HOUR);
        assert_eq!(window_name(&week), "week opus");
        assert_eq!(percent(&week, 0), Some(100));
        assert_eq!(resets(&week, 0), "resets in 3d 8h");
    }

    // spec: usage.R-005, usage.R-006
    #[test]
    fn days_and_models_are_added_up() {
        let starts = std::array::from_fn(|day| (day as u64 + 1) * 24 * HOUR);
        let slice = |at_ms, model: &str, input_tokens, cached: Option<u64>| UsageSlice {
            at_ms,
            model: model.into(),
            runs: 1,
            input_tokens,
            output_tokens: 10,
            cached_input_tokens: cached.unwrap_or_default(),
            cache_known_input_tokens: cached.map_or(0, |_| input_tokens),
        };
        let history = add_up(
            &[
                slice(HOUR, "too/old", 9_999, None),
                slice(starts[0], "a/small", 100, Some(50)),
                slice(starts[6] - 1, "b/big", 1000, None),
                slice(starts[6], "b/big", 400, Some(300)),
            ],
            &starts,
        );
        assert_eq!(history.days, [110, 0, 0, 0, 0, 1010, 410]);
        assert_eq!((history.today.count, history.week.count), (1, 3));
        assert_eq!(history.today.cached_percent(), Some(75));
        // The run that did not record it is no miss.
        assert_eq!(history.week.cached_percent(), Some(70));
        let models: Vec<_> = history.models.iter().map(|(name, _)| &**name).collect();
        assert_eq!(models, ["b/big", "a/small"]);
        assert_eq!(Total::default().cached_percent(), None);
    }

    // spec: usage.R-005
    #[test]
    fn days_begin_at_midnight_here() {
        let now = now_ms();
        let starts = day_starts(now);
        assert!(starts[6] <= now && now - starts[6] < 25 * HOUR);
        for pair in starts.windows(2) {
            // 23 or 25 hours where the clock changes.
            assert!((23 * HOUR..=25 * HOUR).contains(&(pair[1] - pair[0])));
        }
    }
}
