//! Process-wide runtime metrics (ADR 0015): lock-free counters exposed
//! in Prometheus text format by the server's `/v1/metrics` route and
//! printable by the CLI's `doctor`.
//!
//! The registry is a single static; increments are atomic and cheap (no
//! exporters, no network). Instrumentation points live in the executor
//! (runs, tool calls, denials, compactions) — anyone else with the
//! `metrics::global()` handle can add increments.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Runtime metric names and totals.
#[derive(Debug, Default)]
pub struct Metrics {
    runs_started: AtomicU64,
    runs_completed: AtomicU64,
    runs_failed: AtomicU64,
    runs_cancelled: AtomicU64,
    tool_calls: AtomicU64,
    tool_errors: AtomicU64,
    permission_denials: AtomicU64,
    approvals_requested: AtomicU64,
    context_compactions: AtomicU64,
}

impl Metrics {
    #[doc(hidden)]
    pub fn run_started(&self) {
        self.runs_started.fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn run_completed(&self) {
        self.runs_completed.fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn run_failed(&self) {
        self.runs_failed.fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn run_cancelled(&self) {
        self.runs_cancelled.fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn tool_call(&self, errored: bool) {
        self.tool_calls.fetch_add(1, Ordering::Relaxed);
        if errored {
            self.tool_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[doc(hidden)]
    pub fn denied(&self) {
        self.permission_denials.fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn approval_requested(&self) {
        self.approvals_requested.fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn approval_denied(&self) {
        self.permission_denials.fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn compaction(&self) {
        self.context_compactions.fetch_add(1, Ordering::Relaxed);
    }

    /// Every counter visibility for introspection/debugging.
    pub fn snapshot(&self) -> MetricSnapshot {
        MetricSnapshot {
            runs_started: self.runs_started.load(Ordering::Relaxed),
            runs_completed: self.runs_completed.load(Ordering::Relaxed),
            runs_failed: self.runs_failed.load(Ordering::Relaxed),
            runs_cancelled: self.runs_cancelled.load(Ordering::Relaxed),
            tool_calls: self.tool_calls.load(Ordering::Relaxed),
            tool_errors: self.tool_errors.load(Ordering::Relaxed),
            permission_denials: self.permission_denials.load(Ordering::Relaxed),
            approvals_requested: self.approvals_requested.load(Ordering::Relaxed),
            context_compactions: self.context_compactions.load(Ordering::Relaxed),
        }
    }

    /// Prometheus text exposition of this snapshot.
    pub fn render_prometheus(&self) -> String {
        let snapshot = self.snapshot();
        format!(
            concat!(
                "# HELP agentos_runs_started_total Model runs started.\n",
                "# TYPE agentos_runs_started_total counter\n",
                "agentos_runs_started_total {runs_started}\n",
                "# HELP agentos_runs_completed_total Model runs completed.\n",
                "# TYPE agentos_runs_completed_total counter\n",
                "agentos_runs_completed_total {runs_completed}\n",
                "# HELP agentos_runs_failed_total Model runs failed.\n",
                "# TYPE agentos_runs_failed_total counter\n",
                "agentos_runs_failed_total {runs_failed}\n",
                "# HELP agentos_runs_cancelled_total Model runs cancelled.\n",
                "# TYPE agentos_runs_cancelled_total counter\n",
                "agentos_runs_cancelled_total {runs_cancelled}\n",
                "# HELP agentos_tool_calls_total Tool executions started.\n",
                "# TYPE agentos_tool_calls_total counter\n",
                "agentos_tool_calls_total {tool_calls}\n",
                "# HELP agentos_tool_errors_total Tool executions that failed.\n",
                "# TYPE agentos_tool_errors_total counter\n",
                "agentos_tool_errors_total {tool_errors}\n",
                "# HELP agentos_permission_denials_total Tool calls the policy denied.\n",
                "# TYPE agentos_permission_denials_total counter\n",
                "agentos_permission_denials_total {permission_denials}\n",
                "# HELP agentos_approvals_requested_total Tool calls that required an approval.\n",
                "# TYPE agentos_approvals_requested_total counter\n",
                "agentos_approvals_requested_total {approvals_requested}\n",
                "# HELP agentos_context_compactions_total Context compactions performed.\n",
                "# TYPE agentos_context_compactions_total counter\n",
                "agentos_context_compactions_total {context_compactions}\n",
            ),
            runs_started = snapshot.runs_started,
            runs_completed = snapshot.runs_completed,
            runs_failed = snapshot.runs_failed,
            runs_cancelled = snapshot.runs_cancelled,
            tool_calls = snapshot.tool_calls,
            tool_errors = snapshot.tool_errors,
            permission_denials = snapshot.permission_denials,
            approvals_requested = snapshot.approvals_requested,
            context_compactions = snapshot.context_compactions,
        )
    }
}

/// Point-in-time counter values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub struct MetricSnapshot {
    pub runs_started: u64,
    pub runs_completed: u64,
    pub runs_failed: u64,
    pub runs_cancelled: u64,
    pub tool_calls: u64,
    pub tool_errors: u64,
    pub permission_denials: u64,
    pub approvals_requested: u64,
    pub context_compactions: u64,
}

static GLOBAL: OnceLock<Metrics> = OnceLock::new();

/// The process-wide metrics registry.
pub fn global() -> &'static Metrics {
    GLOBAL.get_or_init(Metrics::default)
}
