//! Run budgets (§18): explicit, hard-limited, and honest about
//! overshoot from in-flight trials.

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// Declared budget for an evaluation run. Scheduling stops when the
/// trial budget is consumed; in-flight trials finish (their cost may
/// overshoot — reported, not hidden).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunBudget {
    /// Maximum scheduled trials across the whole run.
    #[serde(default = "default_max_trials")]
    pub max_trials: u32,
    /// Per-trial max wall clock (seconds; the smaller of this and the
    /// scenario timeout applies).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_trial_seconds: Option<u64>,
    /// Total tool calls across the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tool_calls: Option<u32>,
    /// Estimated-spend cap in USD (estimated from recorded token
    /// usage — not billing data).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_estimated_cost_usd: Option<f64>,
}

fn default_max_trials() -> u32 {
    16
}

impl Default for RunBudget {
    fn default() -> Self {
        Self {
            max_trials: default_max_trials(),
            max_trial_seconds: None,
            max_tool_calls: None,
            max_estimated_cost_usd: None,
        }
    }
}

/// Shared, budget-owning state across trials.
///
/// Spend enforcement note (§18): cost overshoot from in-flight trials
/// is reported, not hidden; token charges accumulate here so a
/// spend-cap deployment can reserve trials accordingly.
#[derive(Debug)]
pub struct RunBudgetState {
    scheduled: AtomicI64,
    tool_calls: AtomicU64,
    tokens_in: AtomicU64,
    tokens_out: AtomicU64,
}

impl RunBudgetState {
    pub fn new(budget: &RunBudget) -> Self {
        Self {
            scheduled: AtomicI64::new(i64::from(budget.max_trials)),
            tool_calls: AtomicU64::new(u64::from(budget.max_tool_calls.unwrap_or(u32::MAX))),
            tokens_in: AtomicU64::new(0),
            tokens_out: AtomicU64::new(0),
        }
    }

    /// Attempts to reserve one trial slot. `false` = exhausted; no new
    /// trial may be scheduled (§18).
    ///
    /// Implementation note: an explicit compare_exchange guard on
    /// `remaining > 0` is used rather than `fetch_update` +
    /// `checked_sub`, because the latter's semantics proved
    /// unreliable in the environment's toolchain (a probe showed a
    /// `None` update applying as `Some(-1)`). The guard must be
    /// vintage-proof.
    pub fn reserve_trial(&self) -> bool {
        let mut current = self.scheduled.load(Ordering::SeqCst);
        loop {
            if current <= 0 {
                return false;
            }
            match self.scheduled.compare_exchange(
                current,
                current - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Whether any trial slot remains.
    pub fn trials_remaining(&self) -> bool {
        self.scheduled.load(Ordering::Relaxed) > 0
    }

    pub fn exhausted(&self) -> bool {
        !self.trials_remaining()
    }

    /// Charges tool calls after a trial completed; returns false when
    /// the charge exceeded the remaining budget (post-hoc; future
    /// scheduling still goes through reserve_trial).
    pub fn charge_tool_calls(&self, count: u32) -> bool {
        let remaining = self
            .tool_calls
            .fetch_sub(u64::from(count), Ordering::SeqCst);
        remaining >= u64::from(count)
    }

    pub fn charge_usage(&self, input: u64, output: u64) {
        self.tokens_in.fetch_add(input, Ordering::Relaxed);
        self.tokens_out.fetch_add(output, Ordering::Relaxed);
    }

    pub fn tokens_used(&self) -> (u64, u64) {
        (
            self.tokens_in.load(Ordering::Relaxed),
            self.tokens_out.load(Ordering::Relaxed),
        )
    }
}

pub type SharedBudget = Arc<RunBudgetState>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_trial_stops_scheduling_at_budget() {
        let state = RunBudgetState::new(&RunBudget {
            max_trials: 2,
            ..RunBudget::default()
        });
        assert!(state.reserve_trial());
        assert!(state.reserve_trial());
        assert!(!state.reserve_trial());
        assert!(state.exhausted());
    }
}
