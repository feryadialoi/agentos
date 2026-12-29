//! Live execution state: the registry of known-to-this-process
//! executions, their records, the per-execution live hub, and the bound
//! sequence counter.
//!
//! The registry also enforces the session serialization rule ("one active
//! execution per session", brief §10): accepting a second execution for a
//! session that has a non-terminal one in the registry is rejected with
//! `409 session_busy`. Terminal history remains durably queryable.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::{Mutex, RwLock, broadcast, watch};
use tokio_util::sync::CancellationToken;

use crate::api::RunStatus;
use crate::events::EventEnvelope;

/// Cap on tracked executions in memory; the oldest terminal entries are
/// evicted. Their durable history is served from the store afterwards.
pub const MAX_TRACKED_EXECUTIONS: usize = 1024;

/// Immutable facts of one execution, set at submission time.
pub struct ExecutionSpec {
    pub id: String,
    pub session_id: String,
    pub input_text: String,
    pub model: String,
    pub working_directory: Option<String>,
    pub created_ms: u64,
    pub principal: String,
    /// The usage ledger row this execution's tokens are charged to; `None`
    /// for executions that are not gateway chat turns.
    pub usage_account: Option<crate::budgets::UsageAccount>,
    /// The tokens the turn's admission reserved; released when the
    /// execution reaches a terminal state.
    pub usage_reservation: Option<crate::budgets::Reservation>,
}

/// The live record of an execution known to this server process.
pub struct ExecutionEntry {
    pub spec: ExecutionSpec,
    pub cancel: CancellationToken,
    hub: broadcast::Sender<Arc<EventEnvelope>>,
    pub(crate) status: RwLock<LiveStatus>,
    /// Highest sequence number handed out so far.
    last_seq: Mutex<u64>,
    /// Highest sequence number given to the persistence writer.
    queued_seq: AtomicU64,
    /// Highest sequence number the persistence writer is done with.
    saved_seq: watch::Sender<u64>,
    /// Stamped exactly once when the run reaches a terminal state.
    pub terminal_snapshot: Mutex<Option<TerminalSnapshot>>,
    /// Cancelled when the server stops and the run goes on after the
    /// restart: no end follows here, so nobody may wait for one.
    pub(crate) paused: CancellationToken,
}

/// Events of a run that goes on are numbered from this far after the last
/// saved one. A client may have seen events that were never saved, and
/// would skip new ones with the same numbers.
const RESUMED_SEQ_GAP: u64 = 100_000;

/// Live status: the state machine plus the started timestamp.
#[derive(Debug, Clone)]
pub struct LiveStatus {
    pub status: RunStatus,
    pub started_at_ms: Option<u64>,
}

impl LiveStatus {
    fn initial(status: RunStatus) -> Self {
        Self {
            status,
            started_at_ms: None,
        }
    }
}

/// The outcome snapshot the supervisor stamps before publishing the
/// terminal event; consumers never observe a terminal status without it.
#[derive(Debug, Clone)]
pub struct TerminalSnapshot {
    pub status: RunStatus,
    pub finished_ms: u64,
    pub turns: u32,
    pub tool_calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub final_text: String,
    pub error_class: Option<String>,
    pub error_message: Option<String>,
    pub cancel_reason: Option<String>,
}

impl ExecutionEntry {
    /// Builds an entry with the hub capacity from event settings.
    pub fn new(spec: ExecutionSpec, initial_status: RunStatus, hub_capacity: usize) -> Self {
        let (hub, _) = broadcast::channel(hub_capacity);
        Self {
            spec,
            cancel: CancellationToken::new(),
            hub,
            status: RwLock::new(LiveStatus::initial(initial_status)),
            last_seq: Mutex::new(0),
            queued_seq: AtomicU64::new(0),
            saved_seq: watch::Sender::new(0),
            terminal_snapshot: Mutex::new(None),
            paused: CancellationToken::new(),
        }
    }

    /// Builds the queued entry of a run that goes on after a restart.
    pub(crate) fn going_on(
        spec: ExecutionSpec,
        hub_capacity: usize,
        last_seq: u64,
        started_at_ms: Option<u64>,
    ) -> Self {
        Self {
            status: RwLock::new(LiveStatus {
                status: RunStatus::Queued,
                started_at_ms,
            }),
            last_seq: Mutex::new(last_seq + RESUMED_SEQ_GAP),
            ..Self::new(spec, RunStatus::Queued, hub_capacity)
        }
    }

    /// Fans an envelope out to live subscribers.
    pub(crate) fn broadcast(&self, envelope: Arc<EventEnvelope>) {
        let _ = self.hub.send(envelope);
    }

    pub async fn status_async(&self) -> LiveStatus {
        self.status.read().await.clone()
    }

    /// Validates and applies a transition; returns the new status, or
    /// `Err(current)` when the transition is illegal.
    pub async fn transition_to(&self, next: RunStatus) -> Result<RunStatus, RunStatus> {
        let mut guard = self.status.write().await;
        if !guard.status.can_transition_to(next) {
            return Err(guard.status);
        }
        // Started timestamp is stamped at the first running transition.
        if matches!(next, RunStatus::Running) && guard.started_at_ms.is_none() {
            guard.started_at_ms = Some(crate::persist::now_ms());
        }
        guard.status = next;
        Ok(next)
    }

    /// Records that the persistence writer has event `seq` to save. To be
    /// called before that event is broadcast.
    pub(crate) fn queued_for_saving(&self, seq: u64) {
        self.queued_seq.fetch_max(seq, Ordering::SeqCst);
    }

    /// Records that the persistence writer is done with events up to `seq`.
    pub(crate) fn saved(&self, seq: u64) {
        self.saved_seq.send_modify(|saved| *saved = seq.max(*saved));
    }

    /// Waits until every event broadcast so far is in the store.
    pub(crate) async fn all_saved(&self) {
        let queued = self.queued_seq.load(Ordering::SeqCst);
        let mut saved = self.saved_seq.subscribe();
        let _ = saved.wait_for(|saved| *saved >= queued).await;
    }

    /// Subscribes for someone who reads the earlier events from the store.
    /// Events are broadcast before they are saved, so this waits for the
    /// store: an event in between would reach the reader neither way.
    pub(crate) async fn subscribe_after_history(&self) -> broadcast::Receiver<Arc<EventEnvelope>> {
        let live = self.subscribe();
        self.all_saved().await;
        live
    }

    /// Subscribes to live events only.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<EventEnvelope>> {
        self.hub.subscribe()
    }

    /// Stamps a new envelope, allocating the next sequence number.
    pub async fn stamp(&self, event: crate::events::ExecutionEvent) -> EventEnvelope {
        let seq = {
            let mut guard = self.last_seq.lock().await;
            *guard += 1;
            *guard
        };
        EventEnvelope::new(seq, crate::persist::now_ms(), self.spec.id.clone(), event)
    }

    pub async fn highest_seq(&self) -> u64 {
        *self.last_seq.lock().await
    }

    /// Live subscriber count (metrics gauge sample).
    pub(crate) fn receiver_count(&self) -> usize {
        self.hub.receiver_count()
    }
}

/// Registry of live/known executions.
#[derive(Default)]
pub struct ExecutionRegistry {
    entries: Mutex<HashMap<String, Arc<ExecutionEntry>>>,
}

impl ExecutionRegistry {
    /// Tracks a freshly accepted execution and evicts terminal entries
    /// beyond the cap (eviction only drops live fan-out state).
    pub async fn track(&self, entry: Arc<ExecutionEntry>) {
        let mut entries = self.entries.lock().await;
        entries.insert(entry.spec.id.clone(), entry);
        if entries.len() <= MAX_TRACKED_EXECUTIONS {
            return;
        }
        let mut terminal_ids: Vec<String> = Vec::new();
        for (id, entry) in entries.iter() {
            if entry.status_async().await.status.is_terminal() {
                terminal_ids.push(id.clone());
            }
        }
        terminal_ids.sort();
        for id in terminal_ids {
            if entries.len() <= MAX_TRACKED_EXECUTIONS {
                break;
            }
            entries.remove(&id);
        }
    }

    pub async fn get(&self, id: &str) -> Option<Arc<ExecutionEntry>> {
        self.entries.lock().await.get(id).cloned()
    }

    /// Removes an entry (submission rollback path).
    pub(crate) async fn drop_entry(&self, id: &str) {
        self.entries.lock().await.remove(id);
    }

    /// Active (non-terminal) entries currently tracked.
    pub async fn active_entries(&self) -> Vec<Arc<ExecutionEntry>> {
        let entries = self.entries.lock().await;
        let mut out = Vec::new();
        for entry in entries.values() {
            if !entry.status_async().await.status.is_terminal() {
                out.push(entry.clone());
            }
        }
        out
    }

    /// Whether the session has at least one non-terminal execution.
    pub async fn session_is_busy(&self, session_id: &str) -> bool {
        let entries = self.entries.lock().await;
        for entry in entries.values() {
            if entry.spec.session_id != session_id {
                continue;
            }
            if entry.status_async().await.status.is_active() {
                return true;
            }
        }
        false
    }

    /// Non-terminal executions for a session (used by session DELETE).
    pub async fn active_for_session(&self, session_id: &str) -> Vec<Arc<ExecutionEntry>> {
        let entries = self.entries.lock().await;
        let mut out = Vec::new();
        for entry in entries.values() {
            if entry.spec.session_id != session_id {
                continue;
            }
            if entry.status_async().await.status.is_active() {
                out.push(entry.clone());
            }
        }
        out
    }

    /// Removes terminal entries of a session (session DELETE cleanup).
    pub async fn drop_session_entries(&self, session_id: &str) {
        let mut entries = self.entries.lock().await;
        let doomed: Vec<String> = entries
            .iter()
            .filter(|(_, e)| e.spec.session_id == session_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in doomed {
            entries.remove(&id);
        }
    }

    /// Snapshot for metric gauges (no per-id labels).
    pub async fn counts(&self) -> (u64, u64) {
        // (active, queued)
        let entries = self.entries.lock().await;
        let mut active = 0;
        let mut queued = 0;
        for entry in entries.values() {
            match entry.status_async().await.status {
                RunStatus::Queued => queued += 1,
                RunStatus::Running | RunStatus::WaitingPermission | RunStatus::Cancelling => {
                    active += 1;
                }
                _ => {}
            }
        }
        (active, queued)
    }

    /// Live subscriber count across all hubs (gauge sample).
    pub async fn subscribers(&self) -> u64 {
        let entries = self.entries.lock().await;
        entries
            .values()
            .map(|entry| entry.receiver_count())
            .sum::<usize>() as u64
    }
}
