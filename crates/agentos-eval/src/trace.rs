//! Structured trace capture (§13). Runtime `AgentEvent`s are converted
//! into evaluation-domain trace events with full ID correlation and
//! written as one jsonl file per trial. The runtime event vocabulary is
//! reused — eval never duplicates the event system.

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use agentos_core::ids::{RunId, SessionId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceKind {
    ScenarioStarted,
    ExecutionStarted,
    ModelRequested,
    ModelCompleted,
    ToolRequested,
    ToolCompleted,
    ToolFailed,
    PermissionDenied,
    ContextCompacted,
    AgentCompleted,
    AgentFailed,
    AgentCancelled,
    ExecutionCompleted,
    ScenarioGraded,
    ScenarioCompleted,
}

/// One correlated trace record. `ids` correlate
/// run → scenario → trial → session when the runtime provides them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    /// Unix milliseconds.
    pub ts_ms: u64,
    pub kind: TraceKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    pub scenario_id: String,
    pub trial_id: uuid::Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Compact detail line; never raw secrets (tool inputs are echoed in
    /// bounded form for evidence attribution — see `tool_input_echo`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Collects trace events for one trial; also usable as an
/// `mpsc::Sender`-derived sink so the runner and adapters can write
/// concurrently without locks.
#[derive(Debug, Clone)]
pub struct TraceCollector {
    sender: mpsc::UnboundedSender<TraceEvent>,
}

impl TraceCollector {
    pub fn new(
        scenario_id: &str,
        trial_id: uuid::Uuid,
    ) -> (Self, mpsc::UnboundedReceiver<TraceEvent>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let this = Self { sender };
        this.push(TraceEvent {
            ts_ms: now_ms(),
            kind: TraceKind::ScenarioStarted,
            run_id: None,
            scenario_id: scenario_id.to_owned(),
            trial_id,
            session_id: None,
            tool_call_id: None,
            tool: None,
            detail: None,
        });
        (this, receiver)
    }

    pub fn push(&self, mut event: TraceEvent) {
        if event.ts_ms == 0 {
            event.ts_ms = now_ms();
        }
        // A dead receiver (trial already persisted) must not break the
        // run: trace loss after terminal state is acceptable.
        let _ = self.sender.send(event);
    }

    pub fn event(&self, kind: TraceKind, scenario_id: &str, trial_id: uuid::Uuid) -> TraceEvent {
        TraceEvent {
            ts_ms: now_ms(),
            kind,
            run_id: None,
            scenario_id: scenario_id.to_owned(),
            trial_id,
            session_id: None,
            tool_call_id: None,
            tool: None,
            detail: None,
        }
    }

    pub fn detail(
        &self,
        kind: TraceKind,
        scenario_id: &str,
        trial_id: uuid::Uuid,
        detail: impl Into<String>,
    ) -> TraceEvent {
        let mut e = self.event(kind, scenario_id, trial_id);
        e.detail = Some(detail.into());
        e
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Longest raw tool-input echo kept in a trace record (v0.7). Bounded so
/// traces stay evidence-grade without echoing megabyte args or BulkData;
/// record sizes stay inspectable.
const INPUT_ECHO_MAX_BYTES: usize = 256;

/// Bounded, single-line serialization of a tool call's input for the
/// trace record. Tool inputs for built-in tools are paths/patterns;
/// echoes let post-run analysis attribute duplicate reads and repeated
/// verification to exact arguments.
pub fn tool_input_echo(input: &serde_json::Value) -> String {
    let full = serde_json::to_string(input).unwrap_or_else(|_| "<unserializable>".to_owned());
    if full.len() <= INPUT_ECHO_MAX_BYTES {
        return full;
    }
    // Cut on a char boundary near the cap.
    let mut cut = INPUT_ECHO_MAX_BYTES;
    while !full.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &full[..cut])
}
