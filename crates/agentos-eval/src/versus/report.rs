//! What the runs of a comparison say, without saying more than they do.

use std::fmt::Write as _;

use super::{Comparison, Outcome, Run, Side, Tokens};
use crate::metrics::wilson_interval;

/// Success rate from which a suite is too easy to compare success.
const EASY: f64 = 0.9;
/// Tokens and time must both differ by this much to win on cost.
const CHEAPER: f64 = 0.1;
/// Runs per side before the report calls a suite easy or a side cheaper.
const ENOUGH: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Better(Side),
    /// Neither solves more, but this side needs less of everything.
    Cheaper(Side),
    NoDifferenceShown,
}

/// Runs of one side. The medians are over all of its counted runs.
#[derive(Debug, Clone, PartialEq)]
pub struct SideSummary {
    pub runs: u32,
    pub solved: u32,
    pub interval: Option<(f64, f64)>,
    pub median_ms: u64,
    pub median_tokens: Tokens,
    pub tool_calls: u32,
    pub failed_tool_calls: u32,
}

/// Medians on the scenarios both sides solved in every run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cost {
    pub scenarios: usize,
    /// AgentOS, then Claude Code.
    pub ms: (u64, u64),
    pub tokens: (u64, u64),
}

#[derive(Debug, Clone)]
pub struct Report {
    pub agentos: SideSummary,
    pub claude: SideSummary,
    /// Success rate of AgentOS minus that of Claude Code, and its interval.
    pub difference: Option<(f64, (f64, f64))>,
    pub too_easy: bool,
    pub cost: Option<Cost>,
    pub verdict: Verdict,
}

fn median(mut values: Vec<u64>) -> u64 {
    values.sort_unstable();
    match values.len() {
        0 => 0,
        n if n % 2 == 1 => values[n / 2],
        n => (values[n / 2 - 1] + values[n / 2]) / 2,
    }
}

/// 95 % interval of the difference of two rates (Newcombe's score method,
/// which holds for few runs and for rates near 0 and 1).
pub fn difference95(solved: (u32, u32), runs: (u32, u32)) -> Option<(f64, f64)> {
    let ((low_a, high_a), (low_b, high_b)) = (
        wilson_interval(solved.0, runs.0)?,
        wilson_interval(solved.1, runs.1)?,
    );
    let rate = |solved: u32, runs: u32| f64::from(solved) / f64::from(runs);
    let (a, b) = (rate(solved.0, runs.0), rate(solved.1, runs.1));
    let down = ((a - low_a).powi(2) + (high_b - b).powi(2)).sqrt();
    let up = ((high_a - a).powi(2) + (b - low_b).powi(2)).sqrt();
    Some((a - b - down, a - b + up))
}

fn summary(runs: &[&Run]) -> SideSummary {
    let of = |value: fn(&Run) -> u64| median(runs.iter().map(|run| value(run)).collect());
    let count = runs.len() as u32;
    let solved = runs.iter().filter(|r| r.outcome == Outcome::Solved).count() as u32;
    SideSummary {
        runs: count,
        solved,
        interval: wilson_interval(solved, count),
        median_ms: of(|run| run.duration_ms),
        median_tokens: Tokens {
            new_input: of(|run| run.tokens.new_input),
            cached_input: of(|run| run.tokens.cached_input),
            output: of(|run| run.tokens.output),
        },
        tool_calls: runs.iter().map(|run| run.tool_calls).sum(),
        failed_tool_calls: runs.iter().map(|run| run.failed_tool_calls).sum(),
    }
}

impl Report {
    pub fn of(comparison: &Comparison) -> Self {
        let counted: Vec<&Run> = comparison.counted().collect();
        let by = |side| -> Vec<&Run> {
            let runs = counted.iter().copied();
            runs.filter(|run| run.side == side).collect()
        };
        let (a, b) = (by(Side::Agentos), by(Side::ClaudeCode));
        let (agentos, claude) = (summary(&a), summary(&b));

        let rate = |side: &SideSummary| f64::from(side.solved) / f64::from(side.runs.max(1));
        let interval = difference95((agentos.solved, claude.solved), (agentos.runs, claude.runs));
        let difference = interval.map(|interval| (rate(&agentos) - rate(&claude), interval));
        let enough = agentos.runs.min(claude.runs) >= ENOUGH;
        let too_easy = enough && rate(&agentos) >= EASY && rate(&claude) >= EASY;

        let both_always = |id: &str| {
            [&a, &b].iter().all(|runs| {
                let mut runs = runs.iter().filter(|run| run.scenario == id).peekable();
                runs.peek().is_some() && runs.all(|run| run.outcome == Outcome::Solved)
            })
        };
        let shared: Vec<&str> = comparison
            .plan
            .scenarios
            .iter()
            .map(|(id, _)| id.as_str())
            .filter(|id| both_always(id))
            .collect();
        let over = |runs: &[&Run], value: fn(&Run) -> u64| {
            let runs = runs
                .iter()
                .filter(|r| shared.contains(&r.scenario.as_str()));
            median(runs.map(|run| value(run)).collect())
        };
        let cost = (!shared.is_empty()).then(|| {
            let (ms, tokens) = (
                (|run: &Run| run.duration_ms) as fn(&Run) -> u64,
                (|run: &Run| run.tokens.total()) as fn(&Run) -> u64,
            );
            Cost {
                scenarios: shared.len(),
                ms: (over(&a, ms), over(&b, ms)),
                tokens: (over(&a, tokens), over(&b, tokens)),
            }
        });

        let less = |x: u64, y: u64| (x as f64) <= (y as f64) * (1.0 - CHEAPER);
        let verdict = match (difference, cost.filter(|_| enough)) {
            (Some((_, (low, _))), _) if low > 0.0 => Verdict::Better(Side::Agentos),
            (Some((_, (_, high))), _) if high < 0.0 => Verdict::Better(Side::ClaudeCode),
            (_, Some(c)) if less(c.ms.0, c.ms.1) && less(c.tokens.0, c.tokens.1) => {
                Verdict::Cheaper(Side::Agentos)
            }
            (_, Some(c)) if less(c.ms.1, c.ms.0) && less(c.tokens.1, c.tokens.0) => {
                Verdict::Cheaper(Side::ClaudeCode)
            }
            _ => Verdict::NoDifferenceShown,
        };
        Self {
            agentos,
            claude,
            difference,
            too_easy,
            cost,
            verdict,
        }
    }

    pub fn markdown(&self, comparison: &Comparison) -> String {
        let plan = &comparison.plan;
        let percent = |rate: f64| (rate * 100.0).round();
        let name = |side| match side {
            Side::Agentos => "AgentOS",
            Side::ClaudeCode => "Claude Code",
        };
        let mut out = format!("# {}: AgentOS and Claude Code\n\n", plan.suite);
        let _ = writeln!(
            out,
            "Model `{}`, AgentOS {}, Claude Code {}, {} scenarios, {} runs of each per side.\n",
            plan.model,
            plan.agentos_version,
            plan.claude_version,
            plan.scenarios.len(),
            plan.trials
        );
        let open = comparison.open_runs().len();
        if open > 0 {
            let _ = writeln!(
                out,
                "**Not finished: {open} runs are still to do.** What follows can change.\n"
            );
        }

        let result = match self.verdict {
            Verdict::Better(side) => format!("**{} solves more.**", name(side)),
            Verdict::Cheaper(side) => format!(
                "No difference shown in what they solve. **{} needs less time and fewer tokens.**",
                name(side)
            ),
            Verdict::NoDifferenceShown => "**No difference shown.**".to_owned(),
        };
        let _ = writeln!(out, "Result: {result}\n");
        if let Some((difference, (low, high))) = self.difference {
            let _ = writeln!(
                out,
                "Success rate of AgentOS minus Claude Code: {:+} points, 95 % interval {:+} to {:+}.\n",
                percent(difference),
                percent(low),
                percent(high)
            );
        }
        if self.too_easy {
            let _ = writeln!(
                out,
                "Both solve at least 90 %: this suite is too easy to compare success.\n"
            );
        }

        let _ = writeln!(out, "| | AgentOS | Claude Code |\n|---|---|---|");
        let mut row = |label: &str, value: &dyn Fn(&SideSummary) -> String| {
            let _ = writeln!(
                out,
                "| {label} | {} | {} |",
                value(&self.agentos),
                value(&self.claude)
            );
        };
        row("Solved", &|s| format!("{} of {}", s.solved, s.runs));
        row("95 % interval", &|s| {
            s.interval.map_or("none".into(), |(low, high)| {
                format!("{} to {} %", percent(low), percent(high))
            })
        });
        row("Median time", &|s| seconds(s.median_ms));
        row("Median new input tokens", &|s| {
            s.median_tokens.new_input.to_string()
        });
        row("Median cached input tokens", &|s| {
            s.median_tokens.cached_input.to_string()
        });
        row("Median output tokens", &|s| {
            s.median_tokens.output.to_string()
        });
        row("Tool calls (failed)", &|s| {
            format!("{} ({})", s.tool_calls, s.failed_tool_calls)
        });

        if let Some(cost) = &self.cost {
            let _ = writeln!(
                out,
                "\nOn the {} scenarios that both solved every time: median time {} and {}, median \
                 tokens {} and {} (AgentOS, then Claude Code).",
                cost.scenarios,
                seconds(cost.ms.0),
                seconds(cost.ms.1),
                cost.tokens.0,
                cost.tokens.1
            );
        } else {
            let _ = writeln!(
                out,
                "\nNo scenario was solved by both every time, so time and tokens are not compared."
            );
        }

        let _ = writeln!(out, "\n| Scenario | AgentOS | Claude Code |\n|---|---|---|");
        for (id, _) in &plan.scenarios {
            let solved = |side| {
                let runs = comparison
                    .counted()
                    .filter(|run| run.side == side && run.scenario == *id);
                let (mut all, mut good) = (0, 0);
                for run in runs {
                    all += 1;
                    good += u32::from(run.outcome == Outcome::Solved);
                }
                format!("{good} of {all}")
            };
            let _ = writeln!(
                out,
                "| {id} | {} | {} |",
                solved(Side::Agentos),
                solved(Side::ClaudeCode)
            );
        }

        let bad: Vec<&Run> = comparison
            .counted()
            .filter(|run| run.outcome == Outcome::Failed)
            .collect();
        if !bad.is_empty() {
            let _ = writeln!(out, "\n## Failed runs\n");
        }
        for run in bad {
            // One line each; the trace has the rest.
            let why = run.why.join("; ");
            let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
            let why: String = why.chars().take(300).collect();
            let _ = writeln!(
                out,
                "- {} (run {}, {}): {why}. Trace: `{}`",
                run.scenario,
                run.trial + 1,
                name(run.side),
                run.trace.display()
            );
        }
        let skipped = comparison.runs.len() - comparison.counted().count();
        if skipped > 0 {
            let _ = writeln!(
                out,
                "\n{skipped} runs did not count, because of the plan's limit, the login or the service."
            );
        }
        out
    }
}

fn seconds(ms: u64) -> String {
    format!("{:.1} s", ms as f64 / 1000.0)
}
