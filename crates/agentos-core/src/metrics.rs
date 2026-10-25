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

    // Token plane (v0.7): provider-reported usage summed per turn. The
    // efficiency ground truth — without it, token spend is invisible to
    // operators and every optimization is opinion.
    model_input_tokens: AtomicU64,
    model_output_tokens: AtomicU64,

    // Model + execution timing plane.
    provider_requests: AtomicU64,
    provider_errors: AtomicU64,
    tool_duration_millis_sum: AtomicU64,
    tool_duration_millis_count: AtomicU64,
    execution_duration_millis_sum: AtomicU64,
    execution_duration_millis_count: AtomicU64,
    permission_decision_millis_sum: AtomicU64,
    permission_decision_millis_count: AtomicU64,

    // Fixed, label-free gauges (ADR 0015/0017): sampled at scrape time by
    // the server. Four known names behind atomics — never a string-keyed
    // map, never per-run labels.
    executions_active: AtomicU64,
    executions_queued: AtomicU64,
    event_subscribers_active: AtomicU64,
    ws_connections: AtomicU64,

    // Server plane (ADR 0017). Counters only; gauges are sampled by the
    // server itself from its live supervision state.
    http_requests: AtomicU64,
    http_request_millis: AtomicU64,
    executions_queued_total: AtomicU64,
    executions_completed_total: AtomicU64,
    executions_failed_total: AtomicU64,
    executions_cancelled_total: AtomicU64,
    event_persist_dropped_total: AtomicU64,
    event_delivery_failures_total: AtomicU64,
    http_4xx: AtomicU64,
    http_5xx: AtomicU64,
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

    /// Accumulates one turn's provider-reported usage.
    #[doc(hidden)]
    pub fn tokens(&self, input: u64, output: u64) {
        self.model_input_tokens.fetch_add(input, Ordering::Relaxed);
        self.model_output_tokens
            .fetch_add(output, Ordering::Relaxed);
    }

    /// Records one model request dispatched to a provider.
    #[doc(hidden)]
    pub fn provider_request(&self) {
        self.provider_requests.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one provider interaction that ended in an error (failed
    /// stream establishment, error item, or stream ended without a
    /// terminal event).
    #[doc(hidden)]
    pub fn provider_error(&self) {
        self.provider_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Accumulates one tool execution's wall time in milliseconds.
    #[doc(hidden)]
    pub fn tool_duration_millis(&self, millis: u64) {
        self.tool_duration_millis_sum
            .fetch_add(millis, Ordering::Relaxed);
        self.tool_duration_millis_count
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Accumulates one run's total wall time in milliseconds.
    #[doc(hidden)]
    pub fn execution_duration_millis(&self, millis: u64) {
        self.execution_duration_millis_sum
            .fetch_add(millis, Ordering::Relaxed);
        self.execution_duration_millis_count
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Accumulates one permission decision's wait time in milliseconds
    /// (pending registration to resolution, whatever resolved it).
    #[doc(hidden)]
    pub fn permission_decision_millis(&self, millis: u64) {
        self.permission_decision_millis_sum
            .fetch_add(millis, Ordering::Relaxed);
        self.permission_decision_millis_count
            .fetch_add(1, Ordering::Relaxed);
    }

    // ---- gauges ----

    /// Stores one gauge sample. The server calls this at scrape time with
    /// values from its live supervision state.
    pub fn set_gauge(&self, gauge: Gauge, value: u64) {
        self.cell_of(gauge).store(value, Ordering::Relaxed);
    }

    /// Reads one gauge (introspection; the scrape path uses the snapshot).
    pub fn gauge(&self, gauge: Gauge) -> u64 {
        self.cell_of(gauge).load(Ordering::Relaxed)
    }

    fn cell_of(&self, gauge: Gauge) -> &AtomicU64 {
        match gauge {
            Gauge::ExecutionsActive => &self.executions_active,
            Gauge::ExecutionsQueued => &self.executions_queued,
            Gauge::EventSubscribersActive => &self.event_subscribers_active,
            Gauge::WsConnections => &self.ws_connections,
        }
    }

    // ---- server plane ----

    /// Records one served HTTP request and its observed duration.
    #[doc(hidden)]
    pub fn http_request(&self, status_class: StatusClass, duration: std::time::Duration) {
        self.http_requests.fetch_add(1, Ordering::Relaxed);
        let millis = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        self.http_request_millis
            .fetch_add(millis, Ordering::Relaxed);
        match status_class {
            StatusClass::Success | StatusClass::Info | StatusClass::Redirection => {}
            StatusClass::ClientError => {
                self.http_4xx.fetch_add(1, Ordering::Relaxed);
            }
            StatusClass::ServerError => {
                self.http_5xx.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Records a queued execution (accepted into the supervisor).
    #[doc(hidden)]
    pub fn execution_queued(&self) {
        self.executions_queued_total.fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn execution_completed(&self) {
        self.executions_completed_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn execution_failed(&self) {
        self.executions_failed_total.fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn execution_cancelled(&self) {
        self.executions_cancelled_total
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records an in-flight event that the bounded persistence writer elided.
    #[doc(hidden)]
    pub fn event_persist_dropped(&self) {
        self.event_persist_dropped_total
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records a stream delivery failure (slow or gone subscriber).
    #[doc(hidden)]
    pub fn event_delivery_failure(&self) {
        self.event_delivery_failures_total
            .fetch_add(1, Ordering::Relaxed);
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
            model_input_tokens_total: self.model_input_tokens.load(Ordering::Relaxed),
            model_output_tokens_total: self.model_output_tokens.load(Ordering::Relaxed),
            provider_requests_total: self.provider_requests.load(Ordering::Relaxed),
            provider_errors_total: self.provider_errors.load(Ordering::Relaxed),
            tool_duration_millis_sum: self.tool_duration_millis_sum.load(Ordering::Relaxed),
            tool_duration_millis_count: self.tool_duration_millis_count.load(Ordering::Relaxed),
            execution_duration_millis_sum: self
                .execution_duration_millis_sum
                .load(Ordering::Relaxed),
            execution_duration_millis_count: self
                .execution_duration_millis_count
                .load(Ordering::Relaxed),
            permission_decision_millis_sum: self
                .permission_decision_millis_sum
                .load(Ordering::Relaxed),
            permission_decision_millis_count: self
                .permission_decision_millis_count
                .load(Ordering::Relaxed),
            executions_active: self.gauge(Gauge::ExecutionsActive),
            executions_queued: self.gauge(Gauge::ExecutionsQueued),
            event_subscribers_active: self.gauge(Gauge::EventSubscribersActive),
            ws_connections: self.gauge(Gauge::WsConnections),
            http_requests: self.http_requests.load(Ordering::Relaxed),
            http_request_millis: self.http_request_millis.load(Ordering::Relaxed),
            http_client_errors: self.http_4xx.load(Ordering::Relaxed),
            http_server_errors: self.http_5xx.load(Ordering::Relaxed),
            executions_queued_total: self.executions_queued_total.load(Ordering::Relaxed),
            executions_completed_total: self.executions_completed_total.load(Ordering::Relaxed),
            executions_failed_total: self.executions_failed_total.load(Ordering::Relaxed),
            executions_cancelled_total: self.executions_cancelled_total.load(Ordering::Relaxed),
            event_persist_dropped_total: self.event_persist_dropped_total.load(Ordering::Relaxed),
            event_delivery_failures_total: self
                .event_delivery_failures_total
                .load(Ordering::Relaxed),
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
                "# HELP agentos_model_input_tokens_total Provider-reported input tokens summed over turns.\n",
                "# TYPE agentos_model_input_tokens_total counter\n",
                "agentos_model_input_tokens_total {model_input_tokens_total}\n",
                "# HELP agentos_model_output_tokens_total Provider-reported output tokens summed over turns.\n",
                "# TYPE agentos_model_output_tokens_total counter\n",
                "agentos_model_output_tokens_total {model_output_tokens_total}\n",
                "# HELP agentos_provider_requests_total Model requests dispatched to a provider.\n",
                "# TYPE agentos_provider_requests_total counter\n",
                "agentos_provider_requests_total {provider_requests_total}\n",
                "# HELP agentos_provider_errors_total Provider interactions that ended in an error.\n",
                "# TYPE agentos_provider_errors_total counter\n",
                "agentos_provider_errors_total {provider_errors_total}\n",
                "# HELP agentos_tool_duration_millis_sum Cumulative tool execution wall time (milliseconds).\n",
                "# TYPE agentos_tool_duration_millis_sum counter\n",
                "agentos_tool_duration_millis_sum {tool_duration_millis_sum}\n",
                "# HELP agentos_tool_duration_millis_count Tool executions (duration sample).\n",
                "# TYPE agentos_tool_duration_millis_count counter\n",
                "agentos_tool_duration_millis_count {tool_duration_millis_count}\n",
                "# HELP agentos_execution_duration_millis_sum Cumulative run wall time (milliseconds).\n",
                "# TYPE agentos_execution_duration_millis_sum counter\n",
                "agentos_execution_duration_millis_sum {execution_duration_millis_sum}\n",
                "# HELP agentos_execution_duration_millis_count Runs (duration sample).\n",
                "# TYPE agentos_execution_duration_millis_count counter\n",
                "agentos_execution_duration_millis_count {execution_duration_millis_count}\n",
                "# HELP agentos_permission_decision_millis_sum Cumulative permission-decision wait time (milliseconds).\n",
                "# TYPE agentos_permission_decision_millis_sum counter\n",
                "agentos_permission_decision_millis_sum {permission_decision_millis_sum}\n",
                "# HELP agentos_permission_decision_millis_count Permission decisions (duration sample).\n",
                "# TYPE agentos_permission_decision_millis_count counter\n",
                "agentos_permission_decision_millis_count {permission_decision_millis_count}\n",
                "# HELP agentos_http_requests_total HTTP requests served.\n",
                "# TYPE agentos_http_requests_total counter\n",
                "agentos_http_requests_total {http_requests}\n",
                "# HELP agentos_http_request_duration_seconds_sum Cumulative HTTP request wall time.\n",
                "# TYPE agentos_http_request_duration_seconds_sum counter\n",
                "agentos_http_request_duration_seconds_sum {http_request_seconds_sum}\n",
                "# HELP agentos_http_request_duration_seconds_count HTTP requests (duration sample).\n",
                "# TYPE agentos_http_request_duration_seconds_count counter\n",
                "agentos_http_request_duration_seconds_count {http_requests}\n",
                "# HELP agentos_http_client_errors_total HTTP responses with 4xx status.\n",
                "# TYPE agentos_http_client_errors_total counter\n",
                "agentos_http_client_errors_total {http_client_errors}\n",
                "# HELP agentos_http_server_errors_total HTTP responses with 5xx status.\n",
                "# TYPE agentos_http_server_errors_total counter\n",
                "agentos_http_server_errors_total {http_server_errors}\n",
                "# HELP agentos_executions_queued_total Executions accepted into the supervisor queue.\n",
                "# TYPE agentos_executions_queued_total counter\n",
                "agentos_executions_queued_total {executions_queued_total}\n",
                "# HELP agentos_executions_completed_total Executions that completed successfully.\n",
                "# TYPE agentos_executions_completed_total counter\n",
                "agentos_executions_completed_total {executions_completed_total}\n",
                "# HELP agentos_executions_failed_total Executions that failed.\n",
                "# TYPE agentos_executions_failed_total counter\n",
                "agentos_executions_failed_total {executions_failed_total}\n",
                "# HELP agentos_executions_cancelled_total Executions that were cancelled.\n",
                "# TYPE agentos_executions_cancelled_total counter\n",
                "agentos_executions_cancelled_total {executions_cancelled_total}\n",
                "# HELP agentos_event_persist_dropped_total In-flight events elided by the persistence writer under saturation.\n",
                "# TYPE agentos_event_persist_dropped_total counter\n",
                "agentos_event_persist_dropped_total {event_persist_dropped_total}\n",
                "# HELP agentos_event_delivery_failures_total Stream deliveries that failed (subscriber gone or saturated).\n",
                "# TYPE agentos_event_delivery_failures_total counter\n",
                "agentos_event_delivery_failures_total {event_delivery_failures_total}\n",
                "# HELP agentos_executions_active Executions currently in flight.\n",
                "# TYPE agentos_executions_active gauge\n",
                "agentos_executions_active {executions_active}\n",
                "# HELP agentos_executions_queued Executions waiting for a slot.\n",
                "# TYPE agentos_executions_queued gauge\n",
                "agentos_executions_queued {executions_queued}\n",
                "# HELP agentos_event_subscribers_active Live SSE/WS subscriptions.\n",
                "# TYPE agentos_event_subscribers_active gauge\n",
                "agentos_event_subscribers_active {event_subscribers_active}\n",
                "# HELP agentos_ws_connections Live WebSocket connections.\n",
                "# TYPE agentos_ws_connections gauge\n",
                "agentos_ws_connections {ws_connections}\n",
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
            model_input_tokens_total = snapshot.model_input_tokens_total,
            model_output_tokens_total = snapshot.model_output_tokens_total,
            provider_requests_total = snapshot.provider_requests_total,
            provider_errors_total = snapshot.provider_errors_total,
            tool_duration_millis_sum = snapshot.tool_duration_millis_sum,
            tool_duration_millis_count = snapshot.tool_duration_millis_count,
            execution_duration_millis_sum = snapshot.execution_duration_millis_sum,
            execution_duration_millis_count = snapshot.execution_duration_millis_count,
            permission_decision_millis_sum = snapshot.permission_decision_millis_sum,
            permission_decision_millis_count = snapshot.permission_decision_millis_count,
            http_requests = snapshot.http_requests,
            http_request_seconds_sum =
                format!("{:.3}", snapshot.http_request_millis as f64 / 1000.0),
            http_client_errors = snapshot.http_client_errors,
            http_server_errors = snapshot.http_server_errors,
            executions_queued_total = snapshot.executions_queued_total,
            executions_completed_total = snapshot.executions_completed_total,
            executions_failed_total = snapshot.executions_failed_total,
            executions_cancelled_total = snapshot.executions_cancelled_total,
            event_persist_dropped_total = snapshot.event_persist_dropped_total,
            event_delivery_failures_total = snapshot.event_delivery_failures_total,
            executions_active = snapshot.executions_active,
            executions_queued = snapshot.executions_queued,
            event_subscribers_active = snapshot.event_subscribers_active,
            ws_connections = snapshot.ws_connections,
        )
    }
}

/// The known gauges: four fixed names, one atomic cell each (no labels,
/// no name strings — scrape-time samples from the server's live state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gauge {
    ExecutionsActive,
    ExecutionsQueued,
    EventSubscribersActive,
    WsConnections,
}

/// Coarse status class for HTTP metrics (no cardinality explosion).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusClass {
    Info,
    Success,
    Redirection,
    ClientError,
    ServerError,
}

impl StatusClass {
    pub fn from_code(code: u16) -> Self {
        match code {
            100..=199 => Self::Info,
            200..=299 => Self::Success,
            300..=399 => Self::Redirection,
            400..=499 => Self::ClientError,
            _ => Self::ServerError,
        }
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
    pub model_input_tokens_total: u64,
    pub model_output_tokens_total: u64,
    pub provider_requests_total: u64,
    pub provider_errors_total: u64,
    /// Cumulative tool execution wall time, in milliseconds.
    pub tool_duration_millis_sum: u64,
    /// Number of tool executions contributing to the duration sum.
    pub tool_duration_millis_count: u64,
    /// Cumulative run wall time, in milliseconds.
    pub execution_duration_millis_sum: u64,
    /// Number of runs contributing to the duration sum.
    pub execution_duration_millis_count: u64,
    /// Cumulative permission-decision wait time, in milliseconds.
    pub permission_decision_millis_sum: u64,
    /// Number of permission decisions contributing to the duration sum.
    pub permission_decision_millis_count: u64,
    pub http_requests: u64,
    /// Cumulative request wall time, in milliseconds.
    pub http_request_millis: u64,
    pub http_client_errors: u64,
    pub http_server_errors: u64,
    pub executions_queued_total: u64,
    pub executions_completed_total: u64,
    pub executions_failed_total: u64,
    pub executions_cancelled_total: u64,
    pub event_persist_dropped_total: u64,
    pub event_delivery_failures_total: u64,
    pub executions_active: u64,
    pub executions_queued: u64,
    pub event_subscribers_active: u64,
    pub ws_connections: u64,
}

static GLOBAL: OnceLock<Metrics> = OnceLock::new();

/// The process-wide metrics registry.
pub fn global() -> &'static Metrics {
    GLOBAL.get_or_init(Metrics::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_metrics_accumulate_and_render() {
        let metrics = Metrics::default();
        metrics.tokens(100, 5);
        metrics.tokens(40, 10);
        let render = metrics.render_prometheus();
        assert!(render.contains("agentos_model_input_tokens_total 140\n"));
        assert!(render.contains("agentos_model_output_tokens_total 15\n"));
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.model_input_tokens_total, 140);
        assert_eq!(snapshot.model_output_tokens_total, 15);
    }

    #[test]
    fn provider_and_duration_metrics_render_prometheus() {
        let metrics = Metrics::default();
        metrics.provider_request();
        metrics.provider_error();
        metrics.tool_duration_millis(150);
        metrics.execution_duration_millis(2_500);

        let render = metrics.render_prometheus();
        assert!(render.contains("agentos_provider_requests_total 1\n"));
        assert!(render.contains("agentos_provider_errors_total 1\n"));
        assert!(render.contains("agentos_tool_duration_millis_sum 150\n"));
        assert!(render.contains("agentos_tool_duration_millis_count 1\n"));
        assert!(render.contains("agentos_execution_duration_millis_sum 2500\n"));
        assert!(render.contains("agentos_execution_duration_millis_count 1\n"));

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.provider_requests_total, 1);
        assert_eq!(snapshot.provider_errors_total, 1);
        assert_eq!(snapshot.tool_duration_millis_sum, 150);
        assert_eq!(snapshot.tool_duration_millis_count, 1);
        assert_eq!(snapshot.execution_duration_millis_sum, 2_500);
        assert_eq!(snapshot.execution_duration_millis_count, 1);
    }

    #[test]
    fn gauges_and_permission_durations_render_and_roundtrip() {
        let metrics = Metrics::default();
        metrics.set_gauge(Gauge::ExecutionsActive, 3);
        metrics.set_gauge(Gauge::ExecutionsQueued, 2);
        metrics.set_gauge(Gauge::EventSubscribersActive, 5);
        metrics.set_gauge(Gauge::WsConnections, 1);
        metrics.permission_decision_millis(120);

        let render = metrics.render_prometheus();
        for (name, value) in [
            ("agentos_executions_active", 3),
            ("agentos_executions_queued", 2),
            ("agentos_event_subscribers_active", 5),
            ("agentos_ws_connections", 1),
        ] {
            assert!(
                render.contains(&format!("# TYPE {name} gauge\n")),
                "{render}"
            );
            assert!(render.contains(&format!("\n{name} {value}\n")), "{render}");
        }
        assert!(render.contains("agentos_permission_decision_millis_sum 120\n"));
        assert!(render.contains("agentos_permission_decision_millis_count 1\n"));

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.executions_active, 3);
        assert_eq!(snapshot.executions_queued, 2);
        assert_eq!(snapshot.event_subscribers_active, 5);
        assert_eq!(snapshot.ws_connections, 1);
        assert_eq!(snapshot.permission_decision_millis_sum, 120);
        assert_eq!(snapshot.permission_decision_millis_count, 1);
    }
}
