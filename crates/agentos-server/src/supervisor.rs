//! Execution plane: bounded queue → concurrency slots → run pumps.
//!
//! Backpressure is explicit (brief §10):
//! - submissions beyond `max_queued_runs` are refused with `503
//!   execution_queue_full` + `Retry-After`; nothing is silently dropped;
//! - a run's executor is spawned only after a concurrency slot is
//!   acquired from a `max_concurrent_runs`-slot semaphore;
//! - one active execution per session (submit rejects with
//!   `409 session_busy`; see the registry module);
//! - on shutdown the queue drains to cancellation and active runs get the
//!   grace period before forced cancellation.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use agentos::{Agent, RunOptions, RunResult, SessionId, SessionStore, Usage};

use crate::ServerSettings;
use crate::api::{ApiError, RunStatus};
use crate::broker::PermissionBroker;
use crate::events::{ExecutionEvent, error_class};
use crate::persist::{ExecutionStore, now_ms};
use crate::registry::{ExecutionEntry, ExecutionRegistry, ExecutionSpec, TerminalSnapshot};

/// AgentError import (cancellation detection + classification).
use agentos::AgentError;

/// A job waiting for a concurrency slot (still `queued`).
struct Job {
    entry: Arc<ExecutionEntry>,
}

/// Runs the bounded queue and the concurrency semaphore.
pub struct Supervisor {
    pub settings: ServerSettings,
    pub agent: Agent,
    pub registry: Arc<ExecutionRegistry>,
    pub store: Arc<ExecutionStore>,
    pub session_store: Arc<dyn SessionStore>,
    pub broker: Arc<PermissionBroker>,
    pub accepting: Arc<AtomicBool>,
    shutdown: CancellationToken,
    queue_tx: mpsc::Sender<Arc<Job>>,
    permits: Arc<Semaphore>,
    /// Serializes check-insert-track-enqueue so two concurrent submits
    /// cannot both pass the session serialization check.
    submit_lock: tokio::sync::Mutex<()>,
}

/// Submission result (created or idempotent replay).
pub enum Submission {
    Created(Arc<ExecutionEntry>),
    /// An identical earlier request (same principal + idempotency key +
    /// request hash) is replayed as-is (brief §8.3).
    Replayed(Arc<ExecutionEntry>),
    /// Replay whose run already finished and was evicted from memory.
    ReplayedRecorded(Box<crate::persist::ExecutionRow>),
}

impl Supervisor {
    /// Starts the supervisor and its dispatcher task.
    pub async fn start(
        settings: ServerSettings,
        agent: Agent,
        session_store: Arc<dyn SessionStore>,
        store: Arc<ExecutionStore>,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        let registry = Arc::new(ExecutionRegistry::default());
        let broker = Arc::new(PermissionBroker::new(
            store.clone(),
            registry.clone(),
            settings.permissions.clone(),
        ));
        let permits = Arc::new(Semaphore::new(
            settings.execution.max_concurrent_runs.max(1),
        ));
        let (queue_tx, queue_rx) = mpsc::channel(settings.execution.max_queued_runs.max(1));
        let accepting = Arc::new(AtomicBool::new(true));

        let supervisor = Arc::new(Self {
            settings,
            agent,
            registry,
            store,
            session_store,
            broker,
            accepting,
            shutdown,
            queue_tx,
            permits,
            submit_lock: tokio::sync::Mutex::new(()),
        });

        let dispatcher_supervisor = supervisor.clone();
        tokio::spawn(async move {
            dispatcher(dispatcher_supervisor, queue_rx).await;
        });

        supervisor
    }

    /// Starts a run for a session (brief §8.3).
    #[allow(clippy::too_many_arguments)]
    pub async fn submit(
        &self,
        session_id: String,
        input_text: String,
        model: Option<String>,
        working_directory: Option<String>,
        principal: &str,
        idempotency_key: Option<String>,
        request_hash: &str,
    ) -> Result<Submission, ApiError> {
        if !self.accepting.load(Ordering::SeqCst) {
            return Err(ApiError::shutting_down());
        }

        let _guard = self.submit_lock.lock().await;

        // Idempotency first: principal + operation scoped (brief §8.3).
        if let Some(key) = &idempotency_key {
            if let Some((existing_id, existing_hash)) = self
                .store
                .find_idempotent(principal, key)
                .await
                .map_err(ApiError::internal)?
            {
                return self
                    .replay(&existing_id, request_hash, &existing_hash)
                    .await;
            }
        }

        // One active execution per session (documented reject policy).
        if self.registry.session_is_busy(&session_id).await {
            return Err(ApiError::session_busy(&session_id));
        }

        // Explicit backpressure (brief §10): "queued" covers channel-pending
        // jobs and jobs waiting for their concurrency slot. Nothing is
        // accepted past `max_queued_runs` — the client retries.
        let (_active, queued_now) = self.registry.counts().await;
        if queued_now >= self.settings.execution.max_queued_runs as u64 {
            self.store
                .audit(
                    "execution",
                    principal,
                    None,
                    Some(&session_id),
                    "queue_full",
                    None,
                )
                .await
                .ok();
            return Err(ApiError::queue_full());
        }

        let entry = self
            .register_execution(
                session_id.clone(),
                input_text,
                model,
                working_directory,
                principal,
                idempotency_key.clone(),
                request_hash,
            )
            .await?;

        // Announce acceptance BEFORE enqueueing so a pump cannot race the
        // queued event (sequence + FIFO fan-out stay per-execution).
        let envelope = entry.stamp(ExecutionEvent::ExecutionQueued).await;
        self.emit(&entry, envelope).await;
        agentos_core::metrics::global().execution_queued();

        // Enqueue. A saturated queue rolls back cleanly and answers 503.
        if self
            .queue_tx
            .try_send(Arc::new(Job {
                entry: entry.clone(),
            }))
            .is_err()
        {
            self.registry.drop_entry(&entry.spec.id).await;
            let _ = self
                .store
                .finish_execution(
                    &entry.spec.id,
                    RunStatus::Failed,
                    now_ms(),
                    None,
                    None,
                    None,
                    None,
                    Some("queue_full"),
                    Some("submission rejected: execution queue at capacity"),
                    None,
                )
                .await;
            self.store
                .audit(
                    "execution",
                    principal,
                    Some(&entry.spec.id),
                    Some(&session_id),
                    "queue_full",
                    None,
                )
                .await
                .ok();
            return Err(ApiError::queue_full());
        }

        Ok(Submission::Created(entry))
    }

    /// Idempotent replay: same key + same body → the original execution.
    ///
    /// A different body is a client mistake, not a retry (brief §8.3).
    async fn replay(
        &self,
        execution_id: &str,
        request_hash: &str,
        stored_hash: &str,
    ) -> Result<Submission, ApiError> {
        if stored_hash != request_hash {
            return Err(ApiError::idempotency_conflict());
        }
        if let Some(entry) = self.registry.get(execution_id).await {
            return Ok(Submission::Replayed(entry));
        }
        match self.store.get_execution(execution_id).await {
            Ok(Some(row)) => Ok(Submission::ReplayedRecorded(Box::new(row))),
            Ok(None) => Err(ApiError::idempotency_missing()),
            Err(message) => Err(ApiError::internal(message)),
        }
    }

    /// Creates the durable record, the registry entry and its row.
    #[allow(clippy::too_many_arguments)]
    async fn register_execution(
        &self,
        session_id: String,
        input_text: String,
        model: Option<String>,
        working_directory: Option<String>,
        principal: &str,
        idempotency_key: Option<String>,
        request_hash: &str,
    ) -> Result<Arc<ExecutionEntry>, ApiError> {
        let id = uuid::Uuid::now_v7().to_string();
        let model_final = model.unwrap_or_else(|| self.agent.model().to_owned());
        let created_ms = now_ms();
        // Working text kept verbatim; prompts live in the session store.
        let row = crate::persist::ExecutionRow {
            id: id.clone(),
            session_id: session_id.clone(),
            status: RunStatus::Queued,
            model: Some(model_final.clone()),
            input_text: input_text.clone(),
            error_class: None,
            error_message: None,
            cancel_reason: None,
            created_ms,
            started_ms: None,
            finished_ms: None,
            turns: None,
            tool_calls: None,
            input_tokens: None,
            output_tokens: None,
            working_directory: working_directory.clone(),
        };
        let inserted = self
            .store
            .insert_execution(
                &row,
                principal,
                idempotency_key.as_deref(),
                Some(request_hash),
            )
            .await
            .map_err(ApiError::internal)?;
        if !inserted {
            // A concurrent duplicate inserted the row first: replay it.
            if let Some(key) = &idempotency_key {
                if let Ok(Some((existing_id, existing_hash))) =
                    self.store.find_idempotent(principal, key).await
                {
                    return self
                        .replay(&existing_id, request_hash, &existing_hash)
                        .await
                        .map(|submission| match submission {
                            crate::supervisor::Submission::Replayed(entry) => entry,
                            _ => unreachable!("replay from a live row"),
                        });
                }
            }
            return Err(ApiError::conflict("execution id collision; retry"));
        }
        let spec = ExecutionSpec {
            id,
            session_id,
            input_text,
            model: model_final,
            working_directory,
            created_ms,
            principal: principal.to_owned(),
        };
        let entry = Arc::new(ExecutionEntry::new(
            spec,
            RunStatus::Queued,
            self.settings.events.subscriber_buffer_size,
        ));
        self.registry.track(entry.clone()).await;
        Ok(entry)
    }

    /// Inline lifecycle emission (before a pump starts): persist then fan
    /// out on the entry hub. Pump-time events go through the writer.
    async fn emit(&self, entry: &Arc<ExecutionEntry>, envelope: crate::events::EventEnvelope) {
        self.persist_direct(entry, &envelope).await;
        entry.broadcast(Arc::new(envelope));
    }

    async fn persist_direct(
        &self,
        entry: &Arc<ExecutionEntry>,
        envelope: &crate::events::EventEnvelope,
    ) {
        let json = serde_json::to_string(envelope).unwrap_or_else(|_| "{}".into());
        if let Err(message) = self
            .store
            .append_event(&entry.spec.id, envelope.seq, envelope.ts_ms, &json)
            .await
        {
            tracing::error!(execution = %entry.spec.id, %message, "persisting execution event");
        }
    }

    /// Explicit cancellation propagation (brief §2.8, §9).
    pub async fn cancel(&self, execution_id: &str) -> Result<RunStatus, ApiError> {
        if let Some(entry) = self.registry.get(execution_id).await {
            let current = entry.status_async().await.status;
            if current.is_terminal() {
                return Err(ApiError::already_terminal(
                    execution_id,
                    status_label(current),
                ));
            }
            let next = match entry.transition_to(RunStatus::Cancelling).await {
                Ok(next) => next,
                Err(current) => {
                    return Err(ApiError::already_terminal(
                        execution_id,
                        status_label(current),
                    ));
                }
            };
            let _ = self.store.mark_cancelling(execution_id).await;
            self.store
                .audit(
                    "execution",
                    &entry.spec.principal,
                    Some(execution_id),
                    Some(&entry.spec.session_id),
                    "cancel_requested",
                    None,
                )
                .await
                .ok();
            entry.cancel.cancel();
            return Ok(next);
        }

        // Not live: durable history is the remaining source of truth.
        match self.store.get_execution(execution_id).await {
            Ok(Some(row)) if row.status.is_terminal() => Err(ApiError::already_terminal(
                execution_id,
                status_label(row.status),
            )),
            Ok(Some(_)) => Err(ApiError::conflict(
                "execution is known to the store but not live to this process",
            )),
            Ok(None) => Err(ApiError::not_found("execution", execution_id)),
            Err(message) => Err(ApiError::internal(message)),
        }
    }

    /// Graceful shutdown (brief §17) deterministically:
    /// 1. readiness/accepting → false;
    /// 2. the dispatcher drains queued jobs to `cancelled(shutdown)`;
    /// 3. active runs get `shutdown_grace` to finish;
    /// 4. the remainder is cancelled and stamped terminal.
    pub async fn shutdown(&self) {
        self.accepting.store(false, Ordering::SeqCst);
        self.shutdown.cancel();

        // The dispatcher exits after draining; observe active executions.
        let deadline = tokio::time::Instant::now() + self.settings.execution.shutdown_grace;
        while tokio::time::Instant::now() < deadline {
            let (active, _queued) = self.registry.counts().await;
            if active == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // Whatever is still active is cancelled; pumps stamp terminal
        // states on their own; give them a short window to finish.
        let entries = self.registry.active_entries().await;
        for entry in entries {
            let live = entry.status_async().await;
            if !live.status.is_terminal() {
                entry.cancel.cancel();
            }
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if self.registry.active_entries().await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
}
/// Concurrency loop wait helper names for shutdown (clarity over cleverness).
fn status_label(status: RunStatus) -> &'static str {
    crate::persist::status_text(status)
}

/// Dequeues jobs, waits for a concurrency slot, spawns the run pump.
async fn dispatcher(supervisor: Arc<Supervisor>, mut queue_rx: mpsc::Receiver<Arc<Job>>) {
    loop {
        let maybe = tokio::select! {
            // Shutdown drains the queue to cancellation (brief §17.5).
            _ = supervisor.shutdown.cancelled() => {
                while let Ok(job) = queue_rx.try_recv() {
                    shutdown_cancel(&supervisor, &job.entry).await;
                }
                break;
            }
            maybe = queue_rx.recv() => maybe,
        };
        let Some(job) = maybe else {
            break;
        };

        let acquired = tokio::select! {
            _ = supervisor.shutdown.cancelled() => {
                shutdown_cancel(&supervisor, &job.entry).await;
                continue;
            }
            acquired = supervisor.permits.clone().acquire_owned() => match acquired {
                Ok(permit) => Some(permit),
                Err(_closed) => {
                    shutdown_cancel(&supervisor, &job.entry).await;
                    continue;
                }
            },
        };
        let Some(permit) = acquired else {
            // Semaphores are only closed during shutdown.
            continue;
        };

        tokio::spawn(run_pump(supervisor.clone(), job.entry.clone(), permit));
    }
}

/// Marks a never-started job as cancelled due to shutdown.
async fn shutdown_cancel(supervisor: &Arc<Supervisor>, entry: &Arc<ExecutionEntry>) {
    if let Err(current) = entry.transition_to(RunStatus::Cancelled).await {
        tracing::warn!(execution = %entry.spec.id, "shutdown cancel raced with {current:?}");
        return;
    }
    let finished_ms = now_ms();
    *entry.terminal_snapshot.lock().await = Some(TerminalSnapshot {
        status: RunStatus::Cancelled,
        finished_ms,
        turns: 0,
        tool_calls: 0,
        input_tokens: 0,
        output_tokens: 0,
        final_text: String::new(),
        error_class: None,
        error_message: None,
        cancel_reason: Some("shutdown".into()),
    });
    let _ = supervisor
        .store
        .finish_execution(
            &entry.spec.id,
            RunStatus::Cancelled,
            finished_ms,
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            None,
            None,
            Some("shutdown"),
        )
        .await;
    let envelope = entry
        .stamp(ExecutionEvent::ExecutionCancelled {
            reason: "shutdown".into(),
        })
        .await;
    supervisor.emit(entry, envelope).await;
    agentos_core::metrics::global().execution_cancelled();
}

/// Drives one execution end-to-end: stamp started → persist + fan out
/// events → stamp a single terminal event → snapshot.
async fn run_pump(
    supervisor: Arc<Supervisor>,
    entry: Arc<ExecutionEntry>,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    // Transition to running (a raced cancellation skips it).
    if entry.transition_to(RunStatus::Running).await.is_ok() {
        let _ = supervisor
            .store
            .mark_started(&entry.spec.id, now_ms())
            .await;
    }
    let envelope = entry
        .stamp(ExecutionEvent::ExecutionStarted {
            model: entry.spec.model.clone(),
        })
        .await;
    supervisor.emit(&entry, envelope).await;

    // Bounded persistence writer; bytes are tiny, the cap bounds DB pressure.
    let (writer_tx, mut writer_rx) = mpsc::channel::<Arc<crate::events::EventEnvelope>>(1024);
    let writer_store = supervisor.store.clone();
    let writer_id = entry.spec.id.clone();
    let writer_task = tokio::spawn(async move {
        while let Some(envelope) = writer_rx.recv().await {
            let json = serde_json::to_string(envelope.as_ref()).unwrap_or_else(|_| "{}".into());
            if let Err(message) = writer_store
                .append_event(&writer_id, envelope.seq, envelope.ts_ms, &json)
                .await
            {
                tracing::error!(execution = %writer_id, %message, "persisting execution event");
            }
        }
    });

    // Per-run approval handler (permission broker correlation).
    let scoped_approval = supervisor.broker.scoped(
        entry.spec.id.clone(),
        entry.spec.session_id.clone(),
        entry.cancel.clone(),
    );

    // The cancelled run carries the entry's token; lifecycle events are
    // translated, terminal ones derived from the outcome below.
    let stream = supervisor.agent.stream_with_options(
        Some(parse_session_id(&entry.spec.session_id)),
        &entry.spec.input_text,
        entry.cancel.clone(),
        RunOptions {
            approval: Some(scoped_approval),
        },
    );

    let outcome = match stream {
        Ok(mut stream) => {
            while let Some(event) = futures::StreamExt::next(&mut stream).await {
                let Some(translation) = crate::events::translate(&event) else {
                    continue;
                };
                publish(&entry, &writer_tx, translation).await;
            }
            stream.result().await
        }
        Err(agent_error) => Err(agent_error),
    };

    // Flush the writer so the terminal event can never precede its
    // predecessors in the durable log.
    drop(writer_tx);
    let _ = writer_task.await;

    let finished_ms = now_ms();
    match outcome {
        Ok(result) => finish_completed(supervisor.clone(), entry, result).await,
        Err(agent_error) if agent_error.is_cancellation() => {
            finish_cancelled(supervisor.clone(), entry, finished_ms, "cancelled".into()).await
        }
        Err(agent_error) => {
            finish_failed(supervisor.clone(), entry, finished_ms, agent_error).await
        }
    }
}

/// Sends an event into the pump's pipeline: bounded Mr Writer first, then
/// live fan-out.
async fn publish(
    entry: &Arc<ExecutionEntry>,
    writer: &mpsc::Sender<Arc<crate::events::EventEnvelope>>,
    event: ExecutionEvent,
) {
    let envelope = entry.stamp(event).await;
    let arc = Arc::new(envelope);
    if writer.try_send(arc.clone()).is_err() {
        if arc.elidable_under_backpressure() {
            // Delta-class events are recoverable from the message history.
            agentos_core::metrics::global().event_persist_dropped();
        } else {
            // Correctness-required event: wait for the writer.
            let _ = writer.send(arc.clone()).await;
        }
    }
    entry.broadcast(arc);
}

#[allow(clippy::too_many_arguments)]
async fn terminal_stamp(
    supervisor: &Arc<Supervisor>,
    entry: &Arc<ExecutionEntry>,
    snapshot: TerminalSnapshot,
) {
    // The transition is validated: cancellations converge on `cancelled`,
    // other runs on completed/failed; terminal states are immutable.
    let _ = entry.transition_to(snapshot.status).await;
    *entry.terminal_snapshot.lock().await = Some(snapshot.clone());
    let status = snapshot.status;
    let _ = supervisor
        .store
        .finish_execution(
            &entry.spec.id,
            status,
            snapshot.finished_ms,
            Some(snapshot.turns),
            Some(snapshot.tool_calls),
            Some(snapshot.input_tokens),
            Some(snapshot.output_tokens),
            snapshot.error_class.as_deref(),
            snapshot.error_message.as_deref(),
            snapshot.cancel_reason.as_deref(),
        )
        .await;
    supervisor.broker.finish_execution(&entry.spec.id).await;
    let event = match status {
        RunStatus::Completed => ExecutionEvent::ExecutionCompleted {
            usage: Usage {
                input_tokens: snapshot.input_tokens,
                output_tokens: snapshot.output_tokens,
            },
            turns: snapshot.turns,
        },
        RunStatus::Failed => ExecutionEvent::ExecutionFailed {
            error_class: snapshot
                .error_class
                .clone()
                .unwrap_or_else(|| "unknown".into()),
            error: snapshot.error_message.clone().unwrap_or_default(),
        },
        RunStatus::Cancelled => ExecutionEvent::ExecutionCancelled {
            reason: snapshot
                .cancel_reason
                .clone()
                .unwrap_or_else(|| "cancelled".into()),
        },
        _ => return,
    };
    match status {
        RunStatus::Completed => agentos_core::metrics::global().execution_completed(),
        RunStatus::Failed => agentos_core::metrics::global().execution_failed(),
        RunStatus::Cancelled => agentos_core::metrics::global().execution_cancelled(),
        _ => {}
    }
    let envelope = entry.stamp(event).await;
    supervisor.emit(entry, envelope).await;
}

/// Session ids are always stored as UUID text; parse centrally.
fn parse_session_id(text: &str) -> SessionId {
    match uuid::Uuid::parse_str(text) {
        Ok(uuid) => SessionId::from_uuid(uuid),
        Err(_) => SessionId::from_uuid(uuid::Uuid::nil()),
    }
}

async fn finish_completed(
    supervisor: Arc<Supervisor>,
    entry: Arc<ExecutionEntry>,
    result: RunResult,
) {
    let snapshot = TerminalSnapshot {
        status: RunStatus::Completed,
        finished_ms: now_ms(),
        turns: result.turns,
        tool_calls: result.tool_calls,
        input_tokens: result.usage.input_tokens,
        output_tokens: result.usage.output_tokens,
        final_text: result.text.clone(),
        error_class: None,
        error_message: None,
        cancel_reason: None,
    };
    terminal_stamp(&supervisor, &entry, snapshot).await;
}

async fn finish_cancelled(
    supervisor: Arc<Supervisor>,
    entry: Arc<ExecutionEntry>,
    finished_ms: u64,
    reason: String,
) {
    let snapshot = TerminalSnapshot {
        status: RunStatus::Cancelled,
        finished_ms,
        turns: 0,
        tool_calls: 0,
        input_tokens: 0,
        output_tokens: 0,
        final_text: String::new(),
        error_class: None,
        error_message: None,
        cancel_reason: Some(reason),
    };
    terminal_stamp(&supervisor, &entry, snapshot).await;
}

async fn finish_failed(
    supervisor: Arc<Supervisor>,
    entry: Arc<ExecutionEntry>,
    finished_ms: u64,
    error: AgentError,
) {
    let class = error_class(&error).to_owned();
    let snapshot = TerminalSnapshot {
        status: RunStatus::Failed,
        finished_ms,
        turns: 0,
        tool_calls: 0,
        input_tokens: 0,
        output_tokens: 0,
        final_text: String::new(),
        error_class: Some(class),
        error_message: Some(error.to_string()),
        cancel_reason: None,
    };
    terminal_stamp(&supervisor, &entry, snapshot).await;
}
