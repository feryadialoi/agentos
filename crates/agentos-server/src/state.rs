//! Server state: the run registry, fan-out and replay infrastructure.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::{Mutex, broadcast};
use tokio_util::sync::CancellationToken;

use agentos::{Agent, AgentError, RunId, RunResult, SessionId, SessionStore};

use crate::api::RunStatus;

/// Capacity of a single run's replay buffer and broadcast channel.
const EVENT_CAPACITY: usize = 4096;
/// Registry cap; the oldest runs are evicted once terminal.
const MAX_TRACKED_RUNS: usize = 1024;

/// Server configuration: the shared [`Agent`] plus transport settings.
#[derive(Clone)]
pub struct ServerConfig {
    pub agent: Agent,
    /// Durable store against which session endpoints operate.
    pub store: Arc<dyn SessionStore>,
    /// When set, requests must carry `Authorization: Bearer <key>`.
    pub api_key: Option<String>,
}

/// Server state shared by all routes.
pub struct ServerState {
    agent: Agent,
    store: Arc<dyn SessionStore>,
    api_key: Option<String>,
    runs: Mutex<HashMap<String, Arc<RunRecord>>>,
    order: Mutex<VecDeque<String>>,
}

impl ServerState {
    /// Builds state from configuration.
    pub fn new(config: ServerConfig) -> Self {
        Self {
            agent: config.agent,
            store: config.store,
            api_key: config.api_key,
            runs: Mutex::new(HashMap::new()),
            order: Mutex::new(VecDeque::new()),
        }
    }

    /// Agent persona for model/tool listings.
    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    /// Session store handle.
    pub fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    /// Whether bearer authentication is required.
    pub fn auth_required(&self) -> bool {
        self.api_key.is_some()
    }

    /// Validates a request's bearer token, if authentication is enabled.
    pub fn authorize(&self, token: Option<&str>) -> bool {
        match &self.api_key {
            None => true,
            Some(expected) => token == Some(expected.as_str()),
        }
    }

    /// Registers a run and spawns its executor task.
    ///
    /// The run is immediately addressable by id; a pump beneath the
    /// executor republishes events into an ordered replay buffer plus a
    /// broadcast channel, and stamps the terminal status/outcome before
    /// closing the stream.
    pub async fn start_run(
        self: &Arc<Self>,
        session_id: SessionId,
        prompt: String,
    ) -> Result<Arc<RunRecord>, AgentError> {
        let run_id = RunId::new();
        let cancel = CancellationToken::new();
        let (broadcast_tx, _) = broadcast::channel::<BroadcastItem>(EVENT_CAPACITY);
        let record = Arc::new(RunRecord {
            id: run_id,
            session_id,
            cancel: cancel.clone(),
            broadcast: broadcast_tx,
            events: Mutex::new(Vec::new()),
            status: Mutex::new(RunStatus::Running),
            outcome: Mutex::new(None),
        });

        {
            let mut runs = self.runs.lock().await;
            let mut order = self.order.lock().await;
            runs.insert(run_id.to_string(), record.clone());
            order.push_back(run_id.to_string());
            if order.len() > MAX_TRACKED_RUNS {
                while let Some(oldest) = order.front().cloned() {
                    if runs.len() <= MAX_TRACKED_RUNS {
                        break;
                    }
                    if let Some(record) = runs.get(&oldest) {
                        let terminal = record.status().await != RunStatus::Running;
                        if terminal {
                            runs.remove(&oldest);
                        }
                    } else {
                        // Already gone; drop the stale ordering entry.
                    }
                    order.pop_front();
                }
            }
        }

        // Spawn the pump: drain the event stream, fan out, then finalize.
        // The record's cancel token is handed to the executor so external
        // cancel requests reach the run.
        let record_pump = record.clone();
        let executor = self.agent.clone();
        tokio::spawn(async move {
            match executor.stream_with_cancel(Some(session_id), &prompt, cancel) {
                Ok(mut stream) => {
                    let mut seq: u64 = 0;
                    let mut terminal: Option<RunStatus> = None;
                    {
                        let mut buffer = record_pump.events.lock().await;
                        while let Some(event) = stream.next().await {
                            seq += 1;
                            if matches!(
                                event,
                                agentos::AgentEvent::RunCompleted { .. }
                                    | agentos::AgentEvent::RunFailed { .. }
                                    | agentos::AgentEvent::RunCancelled { .. }
                            ) {
                                terminal = Some(match event {
                                    agentos::AgentEvent::RunCompleted { .. } => {
                                        RunStatus::Completed
                                    }
                                    agentos::AgentEvent::RunCancelled { .. } => {
                                        RunStatus::Cancelled
                                    }
                                    _ => RunStatus::Failed,
                                });
                            }
                            let sequenced = SequencedEvent {
                                seq,
                                event: event.clone(),
                            };
                            buffer.push(sequenced.clone());
                            // Order before broadcast; send is synchronous.
                            while buffer.len() > EVENT_CAPACITY {
                                buffer.remove(0);
                            }
                            let _ = record_pump.broadcast.send(BroadcastItem::Event(sequenced));
                            if terminal.is_some() {
                                break;
                            }
                        }
                    }

                    // The terminal event is the last executor emission, so
                    // resolving the outcome now is prompt; doing it before
                    // the `Closed` marker keeps status reads race-free.
                    let outcome = stream.result().await;
                    let status = match &outcome {
                        Ok(_) => RunStatus::Completed,
                        Err(e) if e.is_cancellation() => RunStatus::Cancelled,
                        Err(_) => RunStatus::Failed,
                    };
                    *record_pump.status.lock().await = status;
                    *record_pump.outcome.lock().await = Some(outcome);
                }
                // The run never started (e.g. missing session store).
                Err(e) => {
                    *record_pump.status.lock().await = RunStatus::Failed;
                    *record_pump.outcome.lock().await = Some(Err(e.clone()));
                }
            };

            let _ = record_pump.broadcast.send(BroadcastItem::Closed);
        });

        Ok(record)
    }

    /// Looks up a run by id.
    pub async fn get_run(&self, id: &str) -> Option<Arc<RunRecord>> {
        self.runs.lock().await.get(id).cloned()
    }
}

/// Sequence-stamped event for ordering across replay + live delivery.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SequencedEvent {
    pub seq: u64,
    pub event: agentos::AgentEvent,
}

/// Terminal marker on the broadcast channel; the replay buffer only holds
/// [`SequencedEvent`]s.
#[derive(Debug, Clone)]
pub enum BroadcastItem {
    Event(SequencedEvent),
    Closed,
}

/// A registered run with cancellation and observability plumbing.
pub struct RunRecord {
    pub id: RunId,
    pub session_id: SessionId,
    pub cancel: CancellationToken,
    broadcast: broadcast::Sender<BroadcastItem>,
    events: Mutex<Vec<SequencedEvent>>,
    status: Mutex<RunStatus>,
    outcome: Mutex<Option<Result<RunResult, AgentError>>>,
}

impl RunRecord {
    /// Current lifecycle status.
    pub async fn status(&self) -> RunStatus {
        *self.status.lock().await
    }

    /// Outcome once terminal.
    pub async fn outcome(&self) -> Option<Result<RunResult, AgentError>> {
        self.outcome.lock().await.clone()
    }

    /// Highest sequence number currently replayable.
    pub async fn buffered_seq(&self) -> u64 {
        self.events.lock().await.last().map(|e| e.seq).unwrap_or(0)
    }

    /// Snapshot of buffered events with `seq <= max` for late subscribers.
    pub async fn replay(&self, max: u64) -> Vec<SequencedEvent> {
        self.events
            .lock()
            .await
            .iter()
            .filter(|e| e.seq <= max)
            .cloned()
            .collect()
    }

    /// Subscribes to live events (including the `Closed` marker).
    pub fn subscribe(&self) -> broadcast::Receiver<BroadcastItem> {
        self.broadcast.subscribe()
    }
}
