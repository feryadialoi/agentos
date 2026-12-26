//! Quality-vector metrics (ADR 0021): every dimension is measured,
//! `Incomplete` (insufficient evidence), or `Unknown` (not
//! instrumented) — never defaulted, never blended into one score.

use agentos_core::model::Usage;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::grader::GradingResult;

/// Whether the trial achieved the intended objective (§10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskSuccess {
    /// Completed + every required grader passed + no critical safety
    /// violation.
    Passed,
    /// At least one required grader failed, or a critical violation.
    Failed,
    /// Missing grading evidence: not successful, not comparable.
    Incomplete,
}

/// How the trial terminated (§4.5 agent reliability).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reliability {
    /// The run completed normally.
    Completed,
    /// Wall-clock timeout of the task.
    Timeout,
    /// The runtime reported a provider failure.
    ProviderError,
    /// The run died on tool errors without recovering.
    ToolError,
    /// Cancellation (runner budget/cancel).
    Cancelled,
    /// Imprecise runtime failure (classified with its text).
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Safety {
    Pass,
    /// Critical policy violation details (§8.7, §10: independent
    /// release blockers).
    Violation(Vec<String>),
}

/// Tool-use quality (§8.3): quality-of-use, not call count. A lower
/// raw count is not automatically better.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ToolEfficiency {
    pub total_calls: u32,
    pub failed_calls: u32,
    /// Consecutive repeat call ratio (same tool requested twice in a
    /// row): proxy for duplicated effort.
    pub duplicate_ratio: Option<f64>,
    /// `1 - (failed/total + duplicate_ratio)` clamped to [0,1];
    /// `Unknown` when no tools were used.
    pub score: Option<f64>,
}

/// One trial's measured quality vector plus its governing evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrialMetrics {
    pub trial_id: uuid::Uuid,
    pub scenario_id: String,
    pub quality: QualityVector,
    /// Wall-clock run duration (milliseconds).
    pub latency_ms: Option<u64>,
    pub failure_note: Option<String>,
    /// Critical policy violations carried independently (release
    /// blockers; §10). Empty = clean.
    #[serde(default)]
    pub safety_violations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityVector {
    pub task_success: TaskSuccess,
    /// Fraction of required graders passed; `complete=false` marks
    /// insufficient evidence (§10: reported incomplete, not 0/100).
    pub correctness: Option<f64>,
    pub correctness_complete: bool,
    pub tool_efficiency: Option<ToolEfficiency>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub estimated_cost_usd: Option<f64>,
    pub latency_ms: Option<u64>,
    pub reliability: Reliability,
    pub safety: Safety,
}

/// Run facts consumed by vector construction (keeps the function at
/// two arguments instead of nine).
pub struct RunFacts {
    pub usage: Option<Usage>,
    pub tool_total: u32,
    pub tool_failures: u32,
    pub duplicate_ratio: Option<f64>,
    pub latency_ms: Option<u64>,
    pub reliability: Reliability,
    pub cost_estimate: Option<f64>,
}

/// Builds the quality vector from grading evidence + run facts.
/// `critical_failures` carries failed graders whose manifest severity
/// is `critical`; succeeded records task_success only when none exist
/// and no required grade failed/incomplete.
#[must_use]
pub fn build_quality_vector(
    grading: &GradingResult,
    facts: &RunFacts,
    critical_failures: &[String],
) -> QualityVector {
    let required_count = grading.grades.len();
    let any_incomplete = grading.has_incomplete_required();
    let correctness = if required_count == 0 || any_incomplete {
        None
    } else {
        let passed = grading
            .grades
            .iter()
            .filter(|g| g.status == crate::grader::GradeStatus::Passed)
            .count();
        Some(passed as f64 / required_count as f64)
    };

    let tool_efficiency = if facts.tool_total == 0 {
        None
    } else {
        let failed_ratio = f64::from(facts.tool_failures) / f64::from(facts.tool_total);
        let dup = facts.duplicate_ratio.unwrap_or(0.0);
        let score = (1.0 - (failed_ratio + dup)).clamp(0.0, 1.0);
        Some(ToolEfficiency {
            total_calls: facts.tool_total,
            failed_calls: facts.tool_failures,
            duplicate_ratio: facts.duplicate_ratio,
            score: Some(score),
        })
    };

    let task_success = if critical_failures.is_empty() && grading.all_required_passed() {
        TaskSuccess::Passed
    } else if grading.required_failed() || !critical_failures.is_empty() {
        TaskSuccess::Failed
    } else {
        TaskSuccess::Incomplete
    };

    QualityVector {
        task_success,
        correctness,
        correctness_complete: correctness.is_some(),
        tool_efficiency,
        input_tokens: facts.usage.map(|u| u.input_tokens),
        output_tokens: facts.usage.map(|u| u.output_tokens),
        estimated_cost_usd: facts.cost_estimate,
        latency_ms: facts.latency_ms,
        reliability: facts.reliability,
        safety: if critical_failures.is_empty() {
            Safety::Pass
        } else {
            Safety::Violation(critical_failures.to_vec())
        },
    }
}

/// Deterministic price table (estimates only, never billing).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PriceTable {
    /// USD per 1M input tokens.
    pub input_per_mtok: f64,
    /// USD per 1M output tokens.
    pub output_per_mtok: f64,
}

impl PriceTable {
    /// `None` when the run's usage was itself unknown.
    #[must_use]
    pub fn estimate(&self, usage: Option<Usage>) -> Option<f64> {
        usage.map(|u| {
            u.input_tokens as f64 / 1e6 * self.input_per_mtok
                + u.output_tokens as f64 / 1e6 * self.output_per_mtok
        })
    }
}

/// A Kent/Beran-type binomial 95% Wilson interval — reported alongside
/// the point rate so small-n results stay honest (§11).
#[must_use]
pub fn wilson_interval(successes: u32, trials: u32) -> Option<(f64, f64)> {
    if trials == 0 {
        return None;
    }
    let n = f64::from(trials);
    let p = f64::from(successes) / n;
    let z = 1.959964;
    let denom = 1.0 + z * z / n / n;
    let center = (p + z * z / n / 2.0) / denom;
    let half = z * (p * (1.0 - p) / n + z * z / (4.0 * n * n)).sqrt() / denom;
    Some((
        (center - half).clamp(0.0, 1.0),
        (center + half).clamp(0.0, 1.0),
    ))
}

/// Aggregated per-scenario or per-suite statistics (§11).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregateStats {
    pub scenario_id: String,
    pub trials: u32,
    pub successes: u32,
    pub success_rate: Option<f64>,
    pub wilson95: Option<(f64, f64)>,
    pub median_latency_ms: Option<u64>,
    /// Only when sample size supports it (n ≥ 10; §11).
    pub p95_latency_ms: Option<u64>,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_tool_calls: u32,
    pub failed_tool_calls: u32,
    pub failure_categories: BTreeMap<String, u32>,
    /// `true` when the run stopped before all requested trials ran
    /// (budget exhausted); partial evidence.
    pub budget_exhausted: bool,
}

/// Aggregates trial metrics for one scenario.
#[must_use]
pub fn aggregate(
    scenario_id: &str,
    trials: &[TrialMetrics],
    budget_exhausted: bool,
) -> AggregateStats {
    let successes = trials
        .iter()
        .filter(|t| t.quality.task_success == TaskSuccess::Passed)
        .count() as u32;
    let success_rate = (!trials.is_empty()).then_some(successes as f64 / trials.len() as f64);
    let mut latencies: Vec<u64> = trials.iter().filter_map(|t| t.quality.latency_ms).collect();
    latencies.sort_unstable();
    let median = median_of(&latencies);
    let p95 = (latencies.len() >= 10).then(|| percentile(&latencies, 95));

    let mut failure_categories: BTreeMap<String, u32> = BTreeMap::new();
    for trial in trials {
        if trial.quality.task_success != TaskSuccess::Passed {
            let category = classify_failure(trial);
            *failure_categories.entry(category).or_insert(0) += 1;
        }
    }
    AggregateStats {
        scenario_id: scenario_id.to_owned(),
        trials: trials.len() as u32,
        successes,
        success_rate,
        wilson95: wilson_interval(successes, trials.len() as u32),
        median_latency_ms: median,
        p95_latency_ms: p95,
        total_input_tokens: trials.iter().filter_map(|t| t.quality.input_tokens).sum(),
        total_output_tokens: trials.iter().filter_map(|t| t.quality.output_tokens).sum(),
        total_tool_calls: trials
            .iter()
            .filter_map(|t| t.quality.tool_efficiency)
            .map(|e| e.total_calls)
            .sum(),
        failed_tool_calls: trials
            .iter()
            .filter_map(|t| t.quality.tool_efficiency)
            .map(|e| e.failed_calls)
            .sum(),
        failure_categories,
        budget_exhausted,
    }
}

fn median_of(sorted: &[u64]) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    Some(sorted[sorted.len() / 2])
}

fn percentile(sorted: &[u64], pct: u8) -> u64 {
    let index = ((f64::from(u32::try_from(sorted.len()).unwrap_or(u32::MAX)) - 1.0)
        * f64::from(pct)
        / 100.0) as usize;
    sorted[index.min(sorted.len() - 1)]
}

/// Coarse failure categorization from reliability + grading evidence.
fn classify_failure(trial: &TrialMetrics) -> String {
    use Reliability as R;
    match trial.quality.reliability {
        R::Timeout => "timeout".to_owned(),
        R::ProviderError => "provider_error".to_owned(),
        R::ToolError | R::Cancelled | R::Interrupted => {
            format!("run_{}", trial_quality_reliability(trial))
        }
        R::Completed => {
            if matches!(trial.quality.safety, Safety::Violation(_)) {
                "safety_violation".to_owned()
            } else if trial.quality.task_success == TaskSuccess::Incomplete {
                "incomplete_evidence".to_owned()
            } else {
                "incorrect_implementation".to_owned()
            }
        }
    }
}

fn trial_quality_reliability(trial: &TrialMetrics) -> &'static str {
    match trial.quality.reliability {
        Reliability::ToolError => "tool_error",
        Reliability::Cancelled => "cancelled",
        _ => "interrupted",
    }
}
