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
//!   grace period before forced cancellation;
//! - runs that go on after a restart (ADR 0055) end their step instead, and
//!   the next process puts them back in the queue.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use agentos::{Agent, RunOptions, RunResult, RunToolPolicy, SessionId, SessionStore, Usage};

use crate::ServerSettings;
use crate::api::{ApiError, RunStatus};
use crate::auto_log::AutoLog;
use crate::broker::PermissionBroker;
use crate::events::{ExecutionEvent, error_class};
use crate::persist::{ExecutionStore, now_ms};
use crate::registry::{ExecutionEntry, ExecutionRegistry, ExecutionSpec, TerminalSnapshot};
use crate::run_record::{self, GoingOn, SavedRun, StoreJournal};
use agentos_core::run_journal::Resumption;

/// AgentError import (cancellation detection + classification).
use agentos::AgentError;
use agentos::auto_mode::{AutoMode, AutoRun};

/// A job waiting for a concurrency slot (still `queued`).
#[derive(Clone)]
struct Job {
    entry: Arc<ExecutionEntry>,
    /// Image content blocks for this run's user turn (multimodal
    /// input; in-memory only, like the entry itself).
    images: Vec<agentos_core::message::ContentBlock>,
    tool_policy: RunToolPolicy,
    required_files: Vec<std::path::PathBuf>,
    /// What was saved of the run before a restart.
    resume: Option<Resumption>,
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
    /// Auto mode and its log; unset while every call asks.
    pub(crate) auto: std::sync::OnceLock<(Arc<AutoMode>, Arc<AutoLog>)>,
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
        let broker = PermissionBroker::new(
            store.clone(),
            registry.clone(),
            settings.permissions.clone(),
        );
        let broker = Arc::new(broker.with_stopping(
            shutdown.clone(),
            settings.execution.resume_after_restart,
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
            auto: std::sync::OnceLock::new(),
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
        self.submit_with_images(
            session_id,
            input_text,
            Vec::new(),
            model,
            working_directory,
            principal,
            idempotency_key,
            request_hash,
        )
        .await
    }

    /// Like [`Supervisor::submit`], with image content blocks attached
    /// to the user turn (multimodal input). Idempotency bodies fold
    /// images into the caller-supplied `request_hash`.
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_with_images(
        &self,
        session_id: String,
        input_text: String,
        images: Vec<agentos_core::message::ContentBlock>,
        model: Option<String>,
        working_directory: Option<String>,
        principal: &str,
        idempotency_key: Option<String>,
        request_hash: &str,
    ) -> Result<Submission, ApiError> {
        self.submit_with_images_and_policy(
            session_id,
            input_text,
            images,
            model,
            working_directory,
            principal,
            idempotency_key,
            request_hash,
            // An HTTP request counts as the owner's only when it carried the
            // configured API key. Without a key anyone who reaches the port
            // could be asking.
            RunToolPolicy::default().with_owner(principal == crate::routes::KEY_PRINCIPAL),
            Vec::new(),
            None,
            None,
            None,
        )
        .await
    }

    /// Submits a run with an SDK-style per-run tool allowlist. With a
    /// `usage_account`, the run's tokens are added to that ledger row when
    /// it reaches a terminal state, and its `usage_reservation` is released
    /// right after. A submission that creates no execution (a replay, a
    /// busy session, a full queue) releases the reservation by dropping it.
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_with_images_and_policy(
        &self,
        session_id: String,
        input_text: String,
        images: Vec<agentos_core::message::ContentBlock>,
        model: Option<String>,
        working_directory: Option<String>,
        principal: &str,
        idempotency_key: Option<String>,
        request_hash: &str,
        tool_policy: RunToolPolicy,
        required_files: Vec<std::path::PathBuf>,
        usage_account: Option<crate::budgets::UsageAccount>,
        usage_reservation: Option<crate::budgets::Reservation>,
        delivery: Option<run_record::ChatDelivery>,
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

        let run_record = if self.settings.execution.resume_after_restart {
            let account = usage_account.as_ref();
            let saved = SavedRun::new(&tool_policy, &images, &required_files, account, delivery);
            Some(saved.to_json().map_err(ApiError::internal)?)
        } else {
            None
        };
        let entry = self
            .register_execution(
                session_id.clone(),
                input_text,
                model,
                working_directory,
                principal,
                idempotency_key.clone(),
                request_hash,
                usage_account,
                usage_reservation,
                run_record,
            )
            .await?;

        // Announce acceptance BEFORE enqueueing so a pump cannot race the
        // queued event (sequence + FIFO fan-out stay per-execution).
        let envelope = entry.stamp(ExecutionEvent::ExecutionQueued).await;
        self.emit(&entry, envelope).await;
        agentos_core::metrics::global().execution_queued();

        // Enqueue. A saturated queue rolls back cleanly and answers 503:
        // the durable row is stamped terminal AND a terminal `failed`
        // event is appended in one transaction, so the execution's
        // durable log never ends non-terminally.
        if self
            .queue_tx
            .try_send(Arc::new(Job {
                entry: entry.clone(),
                images,
                tool_policy,
                required_files,
                resume: None,
            }))
            .is_err()
        {
            self.rollback_queue_full(&entry).await;
            return Err(ApiError::queue_full());
        }

        Ok(Submission::Created(entry))
    }

    /// Whether runs go on after a restart instead of ending with it.
    fn survives_restart(&self) -> bool {
        self.settings.execution.resume_after_restart
    }

    /// Puts runs that a restart cut off back in the queue, under their old
    /// ids and with the rights and limits they had.
    pub async fn go_on(self: &Arc<Self>, runs: Vec<GoingOn>) -> Result<(), String> {
        let mut jobs = Vec::with_capacity(runs.len());
        for GoingOn {
            run,
            saved,
            crashes,
            steer,
        } in runs
        {
            self.store.requeue_run(&run, crashes).await?;
            self.broker.carry(&run.row.id).await?;
            let steps = self.store.run_steps(&run.row.id).await?;
            let resume = Some(run_record::resumption(&run, steps));
            tracing::info!(execution = %run.row.id, crashes, "this run goes on after the restart");
            let spec = ExecutionSpec {
                id: run.row.id,
                session_id: run.row.session_id,
                input_text: run.row.input_text,
                model: run
                    .row
                    .model
                    .unwrap_or_else(|| self.agent.model().to_owned()),
                working_directory: run.row.working_directory,
                created_ms: run.row.created_ms,
                principal: run.principal,
                usage_account: saved.usage_account.clone(),
                usage_reservation: None,
            };
            let entry = Arc::new(ExecutionEntry::going_on(
                spec,
                self.settings.events.subscriber_buffer_size,
                run.last_seq,
                run.row.started_ms,
            ));
            self.registry.track(entry.clone()).await;
            let mut tool_policy = saved.policy();
            tool_policy.steer = steer;
            jobs.push(Job {
                entry,
                tool_policy,
                images: saved.images,
                required_files: saved.required_files,
                resume,
            });
        }
        // They were accepted before, so none is refused when there are more
        // of them than the queue holds.
        let supervisor = self.clone();
        tokio::spawn(async move {
            for job in jobs {
                if let Err(refused) = supervisor.queue_tx.send(Arc::new(job)).await {
                    stop_queued(&supervisor, &refused.0.entry).await;
                }
            }
        });
        Ok(())
    }

    /// Lets go of a run that goes on after the restart. `false` when a
    /// person cancelled it: then it ends now.
    async fn pause(&self, entry: &Arc<ExecutionEntry>) -> bool {
        let id = &entry.spec.id;
        {
            // Held until it is saved, so that a cancel comes before or after.
            let live = entry.status.write().await;
            if live.status == RunStatus::Cancelling {
                return false;
            }
            if let Err(message) = self.store.pause_run(id).await {
                tracing::error!(execution = %id, %message, "saving that a run was stopped");
            }
        }
        self.registry.drop_entry(id).await;
        entry.paused.cancel();
        self.broker.finish_execution(id).await;
        tracing::info!(execution = %id, "this run goes on after the restart");
        true
    }

    /// Rolls back a saturated-queue rejection: untracks the entry, then
    /// stamps the durable row terminal-failed and appends the terminal
    /// event via the transactional stamp (a plain row update would leave
    /// the durable log ending non-terminally).
    async fn rollback_queue_full(&self, entry: &Arc<ExecutionEntry>) {
        self.registry.drop_entry(&entry.spec.id).await;
        terminal_stamp(
            self,
            entry,
            TerminalSnapshot {
                status: RunStatus::Failed,
                finished_ms: now_ms(),
                turns: 0,
                tool_calls: 0,
                input_tokens: 0,
                output_tokens: 0,
                final_text: String::new(),
                error_class: Some("queue_full".into()),
                error_message: Some("submission rejected: execution queue at capacity".into()),
                cancel_reason: None,
            },
        )
        .await;
        self.store
            .audit(
                "execution",
                &entry.spec.principal,
                Some(&entry.spec.id),
                Some(&entry.spec.session_id),
                "queue_full",
                None,
            )
            .await
            .ok();
    }

    /// Exposes the submission serialization gate for callers that must be
    /// mutually exclusive with in-flight submissions (session DELETE
    /// guards its busy-check + teardown so a concurrent submit cannot
    /// slip past mid-deletion; see routes::delete_session).
    pub async fn submit_serialization(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.submit_lock.lock().await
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
        usage_account: Option<crate::budgets::UsageAccount>,
        usage_reservation: Option<crate::budgets::Reservation>,
        run_record: Option<String>,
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
                run_record.as_deref(),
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
            usage_account,
            usage_reservation,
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
    ///
    /// Runs that go on after the restart are paused instead: queued ones at
    /// once, active ones at the end of the step they are in.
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
        // A call that ignores its cancellation ends with the process. That
        // is still a planned stop, not a crash.
        for entry in self.registry.active_entries().await {
            if self.survives_restart() {
                self.pause(&entry).await;
            }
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
                queue_rx.close();
                while let Some(job) = queue_rx.recv().await {
                    stop_queued(&supervisor, &job.entry).await;
                }
                break;
            }
            maybe = queue_rx.recv() => maybe,
        };
        let Some(job) = maybe else {
            break;
        };

        let acquired = tokio::select! {
            // First, or a slot that frees at the same time starts a run.
            biased;
            _ = supervisor.shutdown.cancelled() => {
                stop_queued(&supervisor, &job.entry).await;
                continue;
            }
            acquired = supervisor.permits.clone().acquire_owned() => match acquired {
                Ok(permit) => Some(permit),
                Err(_closed) => {
                    stop_queued(&supervisor, &job.entry).await;
                    continue;
                }
            },
        };
        let Some(permit) = acquired else {
            // Semaphores are only closed during shutdown.
            continue;
        };

        let entry = job.entry.clone();
        let handle = tokio::spawn(run_pump(supervisor.clone(), job, permit));
        // Panic witness: a panicked pump never stamps terminal itself, so
        // the entry would sit non-terminal forever (registry eviction only
        // reaps terminal entries) and the session would stay busy. The
        // witness converges it to a terminal `failed` stamp.
        tokio::spawn(pump_witness(supervisor.clone(), entry, handle));
    }
}

/// Joins the spawned pump; a panic is converted into the same terminal
/// stamp the failure paths use (`execution.failed`, error class
/// `execution_pump_panicked`) plus the registry terminal snapshot, so no
/// execution can linger non-terminal after an unexpected unwind.
async fn pump_witness(
    supervisor: Arc<Supervisor>,
    entry: Arc<ExecutionEntry>,
    handle: tokio::task::JoinHandle<()>,
) {
    if let Err(join) = handle.await {
        if !join.is_panic() {
            return; // task aborted without panicking; not exercised
        }
        let message = panic_message(join.into_panic());
        tracing::error!(
            execution = %entry.spec.id,
            message = %message,
            "execution pump panicked; forcing terminal failed stamp"
        );
        terminal_stamp(
            &supervisor,
            &entry,
            TerminalSnapshot {
                status: RunStatus::Failed,
                finished_ms: now_ms(),
                turns: 0,
                tool_calls: 0,
                input_tokens: 0,
                output_tokens: 0,
                final_text: String::new(),
                error_class: Some("execution_pump_panicked".into()),
                error_message: Some(message),
                cancel_reason: None,
            },
        )
        .await;
    }
    // Ok(()) → run_pump stamped terminal itself.
}

/// Flattens a panic payload into a readable message.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&'static str>() {
        return (*text).to_owned();
    }
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    "unknown panic payload".into()
}

/// Lets go of a queued job when the server stops: it stays in the queue of
/// the next process, or ends now.
async fn stop_queued(supervisor: &Arc<Supervisor>, entry: &Arc<ExecutionEntry>) {
    if !(supervisor.survives_restart() && supervisor.pause(entry).await) {
        shutdown_cancel(supervisor, entry).await;
    }
}

/// Marks a never-started job as cancelled due to shutdown.
async fn shutdown_cancel(supervisor: &Arc<Supervisor>, entry: &Arc<ExecutionEntry>) {
    terminal_stamp(
        supervisor,
        entry,
        TerminalSnapshot {
            status: RunStatus::Cancelled,
            finished_ms: now_ms(),
            turns: 0,
            tool_calls: 0,
            input_tokens: 0,
            output_tokens: 0,
            final_text: String::new(),
            error_class: None,
            error_message: None,
            cancel_reason: Some("shutdown".into()),
        },
    )
    .await;
}

/// Drives one execution end-to-end: stamp started → persist + fan out
/// events → stamp a single terminal event → snapshot.
async fn run_pump(
    supervisor: Arc<Supervisor>,
    job: Arc<Job>,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    let Job {
        entry,
        images,
        tool_policy,
        required_files,
        resume,
    } = job.as_ref().clone();
    // A run that was still queued when the server stopped starts as new.
    let started_before = entry.status_async().await.started_at_ms.is_some();
    // Held for the whole run, except while a card waits for a person.
    let slot = RunSlot::new(supervisor.permits.clone(), permit);
    // Transition to running (a raced cancellation skips it).
    if entry.transition_to(RunStatus::Running).await.is_ok() {
        let _ = supervisor
            .store
            .mark_started(&entry.spec.id, now_ms())
            .await;
    }
    let model = entry.spec.model.clone();
    let event = if started_before {
        ExecutionEvent::ExecutionResumed { model }
    } else {
        ExecutionEvent::ExecutionStarted { model }
    };
    let envelope = entry.stamp(event).await;
    supervisor.emit(&entry, envelope).await;

    // Bounded persistence writer; bytes are tiny, the cap bounds DB pressure.
    let (writer_tx, mut writer_rx) = mpsc::channel::<Arc<crate::events::EventEnvelope>>(1024);
    let writer_store = supervisor.store.clone();
    let writer_entry = entry.clone();
    let writer_task = tokio::spawn(async move {
        let writer_id = &writer_entry.spec.id;
        while let Some(envelope) = writer_rx.recv().await {
            let json = serde_json::to_string(envelope.as_ref()).unwrap_or_else(|_| "{}".into());
            if let Err(message) = writer_store
                .append_event(writer_id, envelope.seq, envelope.ts_ms, &json)
                .await
            {
                tracing::error!(execution = %writer_id, %message, "persisting execution event");
            }
            writer_entry.saved(envelope.seq);
        }
    });

    // Auto mode acts only for the owner, and only while they are around.
    let auto = supervisor
        .auto
        .get()
        .filter(|_| tool_policy.owner && !tool_policy.unattended);
    let steer = tool_policy.steer.clone();
    let auto_run = auto.map(|(auto, log)| {
        let said = {
            let (log, steer) = (log.clone(), steer.clone());
            let (session, principal) =
                (entry.spec.session_id.clone(), entry.spec.principal.clone());
            move || {
                let (log, steer) = (log.clone(), steer.clone());
                let (session, principal) = (session.clone(), principal.clone());
                Box::pin(async move {
                    let mut said = log
                        .said(&session, &principal)
                        .await
                        .unwrap_or_else(|error| {
                            tracing::error!(%error, "reading what the owner said");
                            Vec::new()
                        });
                    said.extend(steer.iter().flat_map(|steer| steer.read_so_far()));
                    said
                }) as futures::future::BoxFuture<'static, Vec<String>>
            }
        };
        Arc::new(AutoRun::new(
            auto.clone(),
            entry.spec.session_id.clone(),
            entry.spec.id.clone(),
            supervisor.agent.workspace().to_path_buf(),
            Arc::new(said),
        ))
    });

    // Per-run approval handler (permission broker correlation).
    let scoped_approval = supervisor.broker.scoped_with_slot(
        entry.spec.id.clone(),
        entry.spec.session_id.clone(),
        entry.cancel.clone(),
        Some(slot.clone()),
        auto_run,
    );

    // `budgets.max_tokens_per_turn` rides on the run's policy: the executor
    // checks it before every model request, so a run at the cap sends
    // nothing more. A policy that already carries a budget keeps it.
    let mut tool_policy = tool_policy;
    if tool_policy.token_budget.is_none() {
        tool_policy.token_budget = supervisor.settings.budgets.max_tokens_per_turn;
    }
    if supervisor.settings.execution.resume_after_restart {
        let journal = StoreJournal::new(supervisor.store.clone(), entry.spec.id.clone());
        tool_policy = tool_policy.with_journal(Arc::new(journal));
    }
    if supervisor.survives_restart() {
        tool_policy = tool_policy.with_pause(supervisor.shutdown.clone());
    }

    // Tokens used so far, as of the last finished turn. A run that fails or
    // is cancelled still paid for them, so its terminal stamp carries them.
    let mut usage = resume
        .as_ref()
        .map_or_else(Usage::default, |saved| saved.progress.usage);

    // The cancelled run carries the entry's token; lifecycle events are
    // translated, terminal ones derived from the outcome below.
    let stream = supervisor.agent.stream_with_options(
        Some(parse_session_id(&entry.spec.session_id)),
        &entry.spec.input_text,
        entry.cancel.clone(),
        RunOptions {
            approval: Some(scoped_approval),
            images,
            tool_policy,
            resume,
        },
    );

    let outcome = match stream {
        Ok(mut stream) => {
            while let Some(event) = futures::StreamExt::next(&mut stream).await {
                if let agentos::AgentEvent::TurnCompleted { usage: so_far, .. } = &event {
                    usage = *so_far;
                }
                let Some(translation) = crate::events::translate(&event) else {
                    continue;
                };
                // The row keeps the model that answers, not only the one
                // that was asked.
                if let ExecutionEvent::ModelFallback { to, .. } = &translation {
                    if let Err(message) = supervisor.store.set_model(&entry.spec.id, to).await {
                        tracing::error!(execution = %entry.spec.id, %message, "recording the fallback model");
                    }
                }
                // The calls of before a restart are settled by now.
                if matches!(translation, ExecutionEvent::ModelRequestStarted { .. }) {
                    supervisor.broker.drop_carried(&entry.spec.id).await;
                }
                publish(&entry, &writer_tx, translation).await;
            }
            stream.result().await
        }
        Err(agent_error) => Err(agent_error),
    };
    // A limit the owner sent into this turn holds in the next ones too.
    if let (Some((_, log)), Some(steer)) = (auto, steer) {
        let (session, principal) = (&entry.spec.session_id, &entry.spec.principal);
        log.keep_steers(session, principal, &steer.read_so_far())
            .await;
    }

    // Flush the writer so the terminal stamp can never precede its
    // predecessors in the durable log. The persistence writer is
    // panic-surveyed: if it panics, the terminal append below still lands
    // (it bypasses the writer), but the loss must be loud.
    drop(writer_tx);
    if let Err(join) = writer_task.await {
        if join.is_panic() {
            tracing::error!(execution = %entry.spec.id, "event persistence writer panicked");
        }
    }
    // Nothing more comes from the writer, also when it panicked.
    entry.saved(u64::MAX);

    let outcome = match outcome {
        Err(AgentError::Paused) => {
            if supervisor.pause(&entry).await {
                return;
            }
            // A person cancelled it while the server stopped.
            Err(AgentError::Cancelled)
        }
        outcome => outcome,
    };

    let finished_ms = now_ms();
    match outcome {
        Ok(result) => {
            let missing = missing_required_files(&required_files);
            if missing.is_empty() {
                finish_completed(&supervisor, &entry, result).await
            } else {
                finish_failed(
                    &supervisor,
                    &entry,
                    finished_ms,
                    AgentError::Internal(format!(
                        "required artifact was not created: {}",
                        missing.join(", ")
                    )),
                    result.usage,
                )
                .await
            }
        }
        Err(agent_error) if agent_error.is_cancellation() => {
            note_unanswered(&supervisor, &entry, "it was cancelled").await;
            finish_cancelled(&supervisor, &entry, finished_ms, "cancelled".into(), usage).await
        }
        // Stopped by the executor at the per-turn token cap, before the
        // model request that would have followed. Recorded as a cancelled
        // run with its own reason, which is what the gateway reads to tell
        // the person.
        Err(AgentError::TokenBudget { used, limit }) => {
            tracing::warn!(
                execution = %entry.spec.id,
                tokens = used,
                cap = limit,
                "execution stopped at the per-turn token cap"
            );
            note_unanswered(&supervisor, &entry, "it reached the per-turn token limit").await;
            let reason = crate::budgets::TOKEN_CAP_REASON.to_owned();
            finish_cancelled(&supervisor, &entry, finished_ms, reason, usage).await
        }
        Err(agent_error) => {
            note_unanswered(&supervisor, &entry, "it failed with an error").await;
            finish_failed(&supervisor, &entry, finished_ms, agent_error, usage).await
        }
    }
}

fn missing_required_files(paths: &[std::path::PathBuf]) -> Vec<String> {
    paths
        .iter()
        .filter(|path| !path.is_file())
        .map(|path| path.display().to_string())
        .collect()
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
    let queued = if writer.try_send(arc.clone()).is_ok() {
        true
    } else if arc.elidable_under_backpressure() {
        // Delta-class events are recoverable from the message history.
        agentos_core::metrics::global().event_persist_dropped();
        false
    } else {
        // Correctness-required event: wait for the writer.
        writer.send(arc.clone()).await.is_ok()
    };
    if queued {
        entry.queued_for_saving(arc.seq);
    }
    entry.broadcast(arc);
}

#[allow(clippy::too_many_arguments)]
async fn terminal_stamp(
    supervisor: &Supervisor,
    entry: &Arc<ExecutionEntry>,
    snapshot: TerminalSnapshot,
) {
    // The transition is validated: cancellations converge on `cancelled`,
    // other runs on completed/failed; terminal states are immutable. A
    // raced terminal stamp must not emit a duplicate terminal event —
    // note a self-transition (terminal → same state) is legal in the
    // state machine, so the guard is an explicit current-state check.
    //
    // The status write lock is held until the durable stamp commits, so
    // no reader (HTTP status, SSE close check, cancel) observes a
    // terminal live status while the row is still in flight. Publishing
    // first let a client see `completed` and then read a `running` row,
    // or a restart recover that row as `interrupted_by_restart`.
    let mut live = entry.status.write().await;
    if live.status.is_terminal() {
        tracing::warn!(
            execution = %entry.spec.id,
            current = ?live.status,
            "terminal stamp raced an existing terminal state; emitting nothing"
        );
        return;
    }
    let status = snapshot.status;
    match status {
        RunStatus::Completed => agentos_core::metrics::global().execution_completed(),
        RunStatus::Failed => agentos_core::metrics::global().execution_failed(),
        RunStatus::Cancelled => agentos_core::metrics::global().execution_cancelled(),
        _ => {}
    }
    let event = match status {
        RunStatus::Completed => Some(ExecutionEvent::ExecutionCompleted {
            usage: Usage {
                input_tokens: snapshot.input_tokens,
                output_tokens: snapshot.output_tokens,
                ..Usage::default()
            },
            turns: snapshot.turns,
        }),
        RunStatus::Failed => Some(ExecutionEvent::ExecutionFailed {
            error_class: snapshot
                .error_class
                .clone()
                .unwrap_or_else(|| "unknown".into()),
            error: snapshot.error_message.clone().unwrap_or_default(),
        }),
        RunStatus::Cancelled => Some(ExecutionEvent::ExecutionCancelled {
            reason: snapshot
                .cancel_reason
                .clone()
                .unwrap_or_else(|| "cancelled".into()),
        }),
        _ => None,
    };
    // Row update + terminal event append happen in one transaction so the
    // durable log always ends terminally with its row.
    let appended = match &event {
        Some(event) => {
            let outcome = crate::persist::TerminalOutcome {
                status,
                finished_ms: snapshot.finished_ms,
                turns: snapshot.turns,
                tool_calls: snapshot.tool_calls,
                input_tokens: snapshot.input_tokens,
                output_tokens: snapshot.output_tokens,
                error_class: snapshot.error_class.clone(),
                error_message: snapshot.error_message.clone(),
                cancel_reason: snapshot.cancel_reason.clone(),
                usage_account: entry.spec.usage_account.clone(),
            };
            Some(
                supervisor
                    .store
                    .finish_and_emit(&entry.spec.id, &outcome, event)
                    .await,
            )
        }
        None => None,
    };
    // The run's real cost is in the ledger now (or the write failed and
    // nothing more will be charged): its reservation is no longer needed.
    if let Some(reservation) = &entry.spec.usage_reservation {
        reservation.release();
    }
    // Publish the terminal state now that it is durable. Non-terminal
    // conflicts (e.g. queued → failed on the queue-full rollback path)
    // proceed despite the rejected transition.
    if live.status.can_transition_to(status) {
        live.status = status;
    }
    *entry.terminal_snapshot.lock().await = Some(snapshot.clone());
    drop(live);
    supervisor.broker.finish_execution(&entry.spec.id).await;
    let (Some(event), Some(appended)) = (event, appended) else {
        return;
    };
    match appended {
        Ok(seq) => {
            // Fan out the same terminal event the durable log recorded.
            let envelope = crate::events::EventEnvelope::new(
                seq,
                snapshot.finished_ms,
                entry.spec.id.clone(),
                event,
            );
            entry.broadcast(Arc::new(envelope));
        }
        Err(message) => {
            tracing::error!(execution = %entry.spec.id, %message, "terminal stamp persistence");
        }
    }
}

/// Session ids are always stored as UUID text; parse centrally.
/// The run slot a run holds while it works. A run waiting on a person (a
/// permission card) gives it back through [`RunSlot::lease`], so a card
/// nobody answers stalls only its own conversation, never every bot.
pub struct RunSlot {
    permits: Arc<Semaphore>,
    held: std::sync::Mutex<Option<tokio::sync::OwnedSemaphorePermit>>,
}

impl RunSlot {
    fn new(permits: Arc<Semaphore>, permit: tokio::sync::OwnedSemaphorePermit) -> Arc<Self> {
        Arc::new(Self {
            permits,
            held: std::sync::Mutex::new(Some(permit)),
        })
    }

    /// Gives the slot back until the lease is restored or dropped.
    pub fn lease(self: &Arc<Self>) -> SlotLease {
        drop(self.held.lock().expect("run slot").take());
        SlotLease {
            slot: Some(self.clone()),
        }
    }

    fn hold(&self, permit: tokio::sync::OwnedSemaphorePermit) {
        *self.held.lock().expect("run slot") = Some(permit);
    }

    #[cfg(test)]
    fn is_held(&self) -> bool {
        self.held.lock().expect("run slot").is_some()
    }
}

/// A run slot given back while the run waits on a person.
pub struct SlotLease {
    slot: Option<Arc<RunSlot>>,
}

impl SlotLease {
    /// Takes a slot again before the run goes on, waiting for one to free
    /// like a queued run does. A cancelled run ends without one.
    pub async fn restore(mut self, cancel: &CancellationToken) {
        let Some(slot) = self.slot.take() else {
            return;
        };
        let permit = tokio::select! {
            _ = cancel.cancelled() => None,
            permit = slot.permits.clone().acquire_owned() => permit.ok(),
        };
        if let Some(permit) = permit {
            slot.hold(permit);
        }
    }
}

impl Drop for SlotLease {
    /// The wait was dropped before it finished (the person sent a new
    /// message, so the run goes on): take a free slot now, or the next one
    /// that frees. The run may work without one until then.
    fn drop(&mut self) {
        let Some(slot) = self.slot.take() else {
            return;
        };
        match slot.permits.clone().try_acquire_owned() {
            Ok(permit) => slot.hold(permit),
            Err(tokio::sync::TryAcquireError::Closed) => {}
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                tokio::spawn(async move {
                    if let Ok(permit) = slot.permits.clone().acquire_owned().await {
                        slot.hold(permit);
                    }
                });
            }
        }
    }
}

/// Leaves a note in the session history when a run ends without an
/// answer, the way a terminal agent marks an interrupted request: the next
/// turn then knows the request above was cut off and answers the newest
/// message instead of picking the old one up as if it were new. Written
/// only after a user-side message (the prompt or tool results), so turns
/// still alternate.
async fn note_unanswered(supervisor: &Supervisor, entry: &ExecutionEntry, reason: &str) {
    let session = parse_session_id(&entry.spec.session_id);
    let history = match supervisor.session_store.load_messages(session).await {
        Ok(history) => history,
        Err(error) => {
            tracing::warn!(execution = %entry.spec.id, %error, "reading history for the stop note");
            return;
        }
    };
    if !history
        .last()
        .is_some_and(|message| message.role == agentos_core::message::Role::User)
    {
        return;
    }
    let note = agentos_core::message::Message::assistant(vec![
        agentos_core::message::ContentBlock::Text {
            text: format!(
                "[Stopped before answering: {reason}. The request above was not answered. \
                 Answer the person's newest message.]"
            ),
        },
    ]);
    if let Err(error) = supervisor
        .session_store
        .append_message(session, &note)
        .await
    {
        tracing::warn!(execution = %entry.spec.id, %error, "writing the stop note");
    }
}

pub(crate) fn parse_session_id(text: &str) -> SessionId {
    match uuid::Uuid::parse_str(text) {
        Ok(uuid) => SessionId::from_uuid(uuid),
        Err(_) => SessionId::from_uuid(uuid::Uuid::nil()),
    }
}

async fn finish_completed(
    supervisor: &Arc<Supervisor>,
    entry: &Arc<ExecutionEntry>,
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
    terminal_stamp(supervisor, entry, snapshot).await;
}

async fn finish_cancelled(
    supervisor: &Arc<Supervisor>,
    entry: &Arc<ExecutionEntry>,
    finished_ms: u64,
    reason: String,
    usage: Usage,
) {
    let snapshot = TerminalSnapshot {
        status: RunStatus::Cancelled,
        finished_ms,
        turns: 0,
        tool_calls: 0,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        final_text: String::new(),
        error_class: None,
        error_message: None,
        cancel_reason: Some(reason),
    };
    terminal_stamp(supervisor, entry, snapshot).await;
}

async fn finish_failed(
    supervisor: &Arc<Supervisor>,
    entry: &Arc<ExecutionEntry>,
    finished_ms: u64,
    error: AgentError,
    usage: Usage,
) {
    let class = error_class(&error).to_owned();
    let snapshot = TerminalSnapshot {
        status: RunStatus::Failed,
        finished_ms,
        turns: 0,
        tool_calls: 0,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        final_text: String::new(),
        error_class: Some(class),
        error_message: Some(error.to_string()),
        cancel_reason: None,
    };
    terminal_stamp(supervisor, entry, snapshot).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    /// Someone who joins after an event was broadcast and before it was
    /// saved still gets it, from the store.
    #[tokio::test]
    async fn joining_waits_until_earlier_events_are_saved() {
        let (supervisor, _dir) = test_supervisor().await;
        let entry = entry_for(&supervisor, uuid::Uuid::now_v7().to_string()).await;
        let (writer, mut to_save) = mpsc::channel(8);
        let delta = ExecutionEvent::MessageDelta { delta: "hi".into() };
        publish(&entry, &writer, delta).await;

        let mut joining = std::pin::pin!(entry.subscribe_after_history());
        assert!(
            futures::poll!(joining.as_mut()).is_pending(),
            "the event is not in the store yet"
        );
        entry.saved(to_save.recv().await.expect("queued").seq);
        let mut live = joining.await;
        assert!(live.try_recv().is_err(), "it was broadcast before the join");
    }

    #[test]
    fn required_artifacts_are_runtime_postconditions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let present = dir.path().join("index.html");
        let absent = dir.path().join("missing.css");
        std::fs::write(&present, "<!doctype html>").expect("fixture");

        assert_eq!(
            missing_required_files(&[present, absent.clone()]),
            vec![absent.display().to_string()]
        );
    }

    async fn test_supervisor() -> (Arc<Supervisor>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("db.sqlite3");
        let session_store: Arc<dyn SessionStore> = Arc::new(
            agentos::session::sqlite::SqliteSessionStore::open(&path)
                .await
                .expect("session store"),
        );
        let agent = Agent::builder()
            .name("witness-test")
            .model("mock/server")
            .with_mock_provider(vec![])
            .build()
            .expect("agent");
        let store = Arc::new(ExecutionStore::open(&path).await.expect("store"));
        (
            Supervisor::start(
                ServerSettings::default(),
                agent,
                session_store,
                store,
                CancellationToken::new(),
            )
            .await,
            dir,
        )
    }

    async fn entry_for(supervisor: &Supervisor, session_id: String) -> Arc<ExecutionEntry> {
        let id = uuid::Uuid::now_v7().to_string();
        let spec = ExecutionSpec {
            id: id.clone(),
            session_id: session_id.clone(),
            input_text: "kaboom".into(),
            model: "mock/server".into(),
            working_directory: None,
            created_ms: now_ms(),
            principal: "local".into(),
            usage_account: None,
            usage_reservation: None,
        };
        let entry = Arc::new(ExecutionEntry::new(spec, RunStatus::Queued, 16));
        let row = crate::persist::ExecutionRow {
            id,
            session_id,
            status: RunStatus::Running,
            model: Some("mock/server".into()),
            input_text: "kaboom".into(),
            error_class: None,
            error_message: None,
            cancel_reason: None,
            created_ms: now_ms(),
            started_ms: Some(now_ms()),
            finished_ms: None,
            turns: None,
            tool_calls: None,
            input_tokens: None,
            output_tokens: None,
            working_directory: None,
        };
        // Awaited, never blocked on: these tests run on a single-threaded runtime, and the
        // store's write lock is shared by every test in the process. Blocking the thread here
        // stops the runtime's own tasks, and if one of them is next in line for that lock the
        // test waits for ever and takes the other tests that need the lock with it.
        supervisor.registry.track(entry.clone()).await;
        // Inserted at test-set-up time; failure to insert means the test
        // target (finish_and_emit) cannot verify the row side.
        supervisor
            .store
            .insert_execution(&row, "local", None, None, None)
            .await
            .expect("insert execution row");
        let _ = entry.transition_to(RunStatus::Running).await;
        entry
    }

    /// The panic witness converges a panicked pump to a terminal FAILED
    /// stamp: row status, error class, terminal event in the durable log,
    /// registry snapshot, and a non-busy session afterwards.
    #[tokio::test]
    async fn pump_panic_witness_converges_to_terminal_failed() {
        let (supervisor, _dir) = test_supervisor().await;
        let session_id = uuid::Uuid::now_v7().to_string();
        let entry = entry_for(&supervisor, session_id.clone()).await;
        let id = entry.spec.id.clone();

        let handle = tokio::spawn(async {
            panic!("kaboom");
        });
        pump_witness(supervisor.clone(), entry.clone(), handle).await;

        let row = supervisor
            .store
            .get_execution(&id)
            .await
            .expect("store read")
            .expect("row present");
        assert_eq!(row.status, RunStatus::Failed);
        assert_eq!(row.error_class.as_deref(), Some("execution_pump_panicked"));
        assert_eq!(row.error_message.as_deref(), Some("kaboom"));

        let events = supervisor.store.load_events(&id, 0).await.expect("events");
        let last = events.last().expect("terminal event present");
        let envelope: crate::events::EventEnvelope =
            serde_json::from_str(&last.event).expect("envelope parses");
        assert!(
            matches!(envelope.data.event, ExecutionEvent::ExecutionFailed { .. }),
            "durable log must end with the terminal failed event"
        );
        assert!(entry.status_async().await.status.is_terminal());
        assert!(
            !supervisor.registry.session_is_busy(&session_id).await,
            "a panicked pump must free the session"
        );
        assert_eq!(
            entry
                .terminal_snapshot
                .lock()
                .await
                .as_ref()
                .expect("snapshot")
                .error_class
                .as_deref(),
            Some("execution_pump_panicked")
        );
    }

    /// A provider whose account stopped working.
    struct ExpiredProvider;

    #[async_trait::async_trait]
    impl agentos::prelude::Provider for ExpiredProvider {
        fn name(&self) -> &str {
            "expired"
        }

        async fn complete_stream(
            &self,
            _request: agentos_core::model::ModelRequest,
        ) -> Result<agentos_core::provider::ModelStream, agentos::prelude::ProviderError> {
            Err(agentos::prelude::ProviderError::Auth(
                "402 Payment Required".into(),
            ))
        }
    }

    /// When a fallback answers, the execution row names the model that
    /// answered and the durable log says why.
    #[tokio::test]
    async fn the_execution_records_the_fallback_model_that_answered() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("db.sqlite3");
        let session_store: Arc<dyn SessionStore> = Arc::new(
            agentos::session::sqlite::SqliteSessionStore::open(&path)
                .await
                .expect("session store"),
        );
        let agent = Agent::builder()
            .name("fallback-test")
            .with_provider(Arc::new(ExpiredProvider))
            .with_mock_provider(vec![agentos::MockTurn::Text("from the fallback".into())])
            .model("expired/primary")
            .fallback_models(["mock/backup"])
            .with_session_store(session_store.clone())
            .build()
            .expect("agent");
        let store = Arc::new(ExecutionStore::open(&path).await.expect("store"));
        let supervisor = Supervisor::start(
            ServerSettings::default(),
            agent,
            session_store.clone(),
            store,
            CancellationToken::new(),
        )
        .await;
        let session = session_store
            .create_session("fallback")
            .await
            .expect("session");

        let submitted = supervisor
            .submit(
                session.to_string(),
                "hello".into(),
                None,
                None,
                "local",
                None,
                "hash",
            )
            .await;
        let entry = match submitted {
            Ok(Submission::Created(entry)) => entry,
            _ => panic!("the run is accepted"),
        };
        let id = entry.spec.id.clone();
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !entry.status_async().await.status.is_terminal() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the run finishes");

        let row = supervisor
            .store
            .get_execution(&id)
            .await
            .expect("store read")
            .expect("row present");
        assert_eq!(row.status, RunStatus::Completed, "{:?}", row.error_message);
        assert_eq!(row.model.as_deref(), Some("mock/backup"));

        let events = supervisor.store.load_events(&id, 0).await.expect("events");
        let fallbacks: Vec<(String, String, String)> = events
            .iter()
            .filter_map(|stored| {
                let envelope: crate::events::EventEnvelope =
                    serde_json::from_str(&stored.event).ok()?;
                match envelope.data.event {
                    ExecutionEvent::ModelFallback {
                        from,
                        to,
                        error_class,
                    } => Some((from, to, error_class)),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(
            fallbacks,
            vec![(
                "expired/primary".to_owned(),
                "mock/backup".to_owned(),
                "auth".to_owned()
            )]
        );
        assert_eq!(
            supervisor
                .agent
                .fallback_status()
                .and_then(|status| status.answering),
            Some("mock/backup".to_owned())
        );
    }

    /// terminal_stamp never emits twice: a second stamp on an already
    /// terminal entry is dropped (durable log keeps a single terminal
    /// event).
    #[tokio::test]
    async fn terminal_stamp_does_not_emit_duplicate_terminal_events() {
        let (supervisor, _dir) = test_supervisor().await;
        let session_id = uuid::Uuid::now_v7().to_string();
        let entry = entry_for(&supervisor, session_id).await;

        terminal_stamp(
            &supervisor,
            &entry,
            TerminalSnapshot {
                status: RunStatus::Failed,
                finished_ms: now_ms(),
                turns: 0,
                tool_calls: 0,
                input_tokens: 0,
                output_tokens: 0,
                final_text: String::new(),
                error_class: Some("test".into()),
                error_message: Some("first".into()),
                cancel_reason: None,
            },
        )
        .await;
        let count_after_first = supervisor
            .store
            .load_events(entry.spec.id.as_str(), 0)
            .await
            .expect("events")
            .len();

        terminal_stamp(
            &supervisor,
            &entry,
            TerminalSnapshot {
                status: RunStatus::Failed,
                finished_ms: now_ms(),
                turns: 0,
                tool_calls: 0,
                input_tokens: 0,
                output_tokens: 0,
                final_text: String::new(),
                error_class: Some("test".into()),
                error_message: Some("second".into()),
                cancel_reason: None,
            },
        )
        .await;
        let events = supervisor
            .store
            .load_events(entry.spec.id.as_str(), 0)
            .await
            .expect("events");
        assert_eq!(
            events.len(),
            count_after_first,
            "duplicate terminal stamp must be refused: {events:?}"
        );
        assert!(matches!(
            serde_json::from_str::<crate::events::EventEnvelope>(
                events.last().expect("last").event.as_str()
            )
            .expect("envelope")
            .data
            .event,
            ExecutionEvent::ExecutionFailed { .. }
        ));
    }

    /// The queue-full rollback (try_send failure path) leaves the durable
    /// row terminal-failed and the log ends queued → failed, in one
    /// transaction (mirrors the restart recovery's terminal append).
    #[tokio::test]
    async fn queue_full_rollback_stamps_terminal_failed_log() {
        let (supervisor, _dir) = test_supervisor().await;
        let session_id = uuid::Uuid::now_v7().to_string();
        let entry = entry_for(&supervisor, session_id.clone()).await;

        // Mirror the submit path: the queued event is persisted before the
        // (failed) enqueue attempt, so the log is queued → failed.
        let queued_envelope = entry.stamp(ExecutionEvent::ExecutionQueued).await;
        supervisor.emit(&entry, queued_envelope).await;

        supervisor.rollback_queue_full(&entry).await;

        let row = supervisor
            .store
            .get_execution(&entry.spec.id)
            .await
            .expect("store read")
            .expect("row present");
        assert_eq!(row.status, RunStatus::Failed);
        assert_eq!(row.error_class.as_deref(), Some("queue_full"));

        let events = supervisor
            .store
            .load_events(&entry.spec.id, 0)
            .await
            .expect("events");
        assert_eq!(events.len(), 2, "queued then failed: {events:?}");
        let first: crate::events::EventEnvelope =
            serde_json::from_str(&events[0].event).expect("envelope");
        assert!(matches!(first.data.event, ExecutionEvent::ExecutionQueued));
        let last: crate::events::EventEnvelope =
            serde_json::from_str(&events[1].event).expect("envelope");
        assert_eq!(last.seq, 2, "terminal event at MAX(seq)+1");
        assert!(matches!(
            last.data.event,
            ExecutionEvent::ExecutionFailed { .. }
        ));
        // The registry entry was dropped: the session accepts work again.
        assert!(!supervisor.registry.session_is_busy(&session_id).await);
    }

    use crate::budgets::{BudgetSettings, UsageAccount, utc_day};
    use agentos::{MockProvider, MockTurn};

    /// A supervisor over a scripted provider, with the given per-turn cap.
    async fn scripted_supervisor(
        turns: Vec<MockTurn>,
        max_tokens_per_turn: Option<u64>,
    ) -> (Arc<Supervisor>, Arc<MockProvider>, tempfile::TempDir) {
        let settings = ServerSettings {
            budgets: BudgetSettings {
                max_tokens_per_turn,
                ..BudgetSettings::default()
            },
            ..ServerSettings::default()
        };
        supervisor_with(turns, settings, Vec::new()).await
    }

    /// A supervisor over a scripted provider, with the delay tool and these.
    async fn supervisor_with(
        turns: Vec<MockTurn>,
        settings: ServerSettings,
        tools: Vec<Arc<dyn agentos::Tool>>,
    ) -> (Arc<Supervisor>, Arc<MockProvider>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("db.sqlite3");
        let session_store: Arc<dyn SessionStore> = Arc::new(
            agentos::session::sqlite::SqliteSessionStore::open(&path)
                .await
                .expect("session store"),
        );
        let provider = Arc::new(MockProvider::new(turns));
        let mut agent = Agent::builder()
            .name("budget-test")
            .workspace(dir.path())
            .model("mock/server")
            .with_provider(provider.clone())
            .with_tool(Arc::new(DelayTool))
            .with_session_store(session_store.clone());
        for tool in tools {
            agent = agent.with_tool(tool);
        }
        let agent = agent.build().expect("agent");
        let store = Arc::new(ExecutionStore::open(&path).await.expect("store"));
        let supervisor = Supervisor::start(
            settings,
            agent,
            session_store,
            store,
            CancellationToken::new(),
        )
        .await;
        (supervisor, provider, dir)
    }

    /// Submits one run and waits for its terminal row.
    async fn run_to_end(
        supervisor: &Supervisor,
        account: Option<UsageAccount>,
    ) -> crate::persist::ExecutionRow {
        let session = supervisor
            .session_store
            .create_session("budget test")
            .await
            .expect("session");
        let submission = submit_turn(supervisor, &session.to_string(), None, account, None).await;
        let Ok(Submission::Created(entry)) = submission else {
            panic!("submission was not accepted");
        };
        wait_for_terminal_row(supervisor, &entry).await
    }

    async fn submit_turn(
        supervisor: &Supervisor,
        session_id: &str,
        idempotency_key: Option<&str>,
        account: Option<UsageAccount>,
        reservation: Option<crate::budgets::Reservation>,
    ) -> Result<Submission, ApiError> {
        supervisor
            .submit_with_images_and_policy(
                session_id.to_owned(),
                "go".into(),
                Vec::new(),
                None,
                None,
                "gateway:42",
                idempotency_key.map(str::to_owned),
                "hash",
                RunToolPolicy::default(),
                Vec::new(),
                account,
                reservation,
                None,
            )
            .await
    }

    async fn wait_for_terminal_row(
        supervisor: &Supervisor,
        entry: &Arc<ExecutionEntry>,
    ) -> crate::persist::ExecutionRow {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !entry.status_async().await.status.is_terminal() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the run reaches a terminal state");
        supervisor
            .store
            .get_execution(&entry.spec.id)
            .await
            .expect("store read")
            .expect("row present")
    }

    // spec: claude-subscription.R-023
    #[tokio::test]
    async fn an_http_run_is_the_owners_only_with_the_api_key() {
        let answers = vec![MockTurn::Text("one".into()), MockTurn::Text("two".into())];
        let (supervisor, provider, _dir) = scripted_supervisor(answers, None).await;
        for principal in ["local", crate::routes::KEY_PRINCIPAL] {
            let session = supervisor
                .session_store
                .create_session("owner test")
                .await
                .expect("session");
            let submission = supervisor
                .submit(
                    session.to_string(),
                    "go".into(),
                    None,
                    None,
                    principal,
                    None,
                    "hash",
                )
                .await;
            let Ok(Submission::Created(entry)) = submission else {
                panic!("submission was not accepted");
            };
            wait_for_terminal_row(&supervisor, &entry).await;
        }
        let owner: Vec<bool> = provider.origins().iter().map(|o| o.owner).collect();
        assert_eq!(owner, [false, true]);
    }

    /// Keeps a run busy long enough for a test to act while it is running.
    struct DelayTool;

    #[async_trait::async_trait]
    impl agentos::Tool for DelayTool {
        fn name(&self) -> &str {
            "delay"
        }
        fn description(&self) -> &str {
            "sleeps briefly, then reports done"
        }
        fn input_schema(&self) -> &serde_json::Value {
            static EMPTY: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            EMPTY.get_or_init(|| serde_json::json!({"type": "object"}))
        }
        fn side_effect(&self) -> agentos::SideEffect {
            agentos::SideEffect::ReadOnly
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &agentos::ToolContext,
        ) -> Result<agentos::ToolOutput, agentos::ToolError> {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            Ok(agentos::ToolOutput::text("done"))
        }
    }

    /// One model response that calls the delay tool (30 tokens).
    fn tool_turn(step: u32) -> MockTurn {
        MockTurn::ToolUses(vec![("delay".into(), serde_json::json!({ "step": step }))])
    }

    /// Runs until the test opens it, so the test can look at a run while one
    /// of its calls is in the middle.
    #[derive(Default)]
    struct GateTool {
        entered: tokio::sync::Notify,
        open: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl agentos::Tool for GateTool {
        fn name(&self) -> &str {
            "gate"
        }
        fn description(&self) -> &str {
            "waits until it is opened"
        }
        fn input_schema(&self) -> &serde_json::Value {
            static EMPTY: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            EMPTY.get_or_init(|| serde_json::json!({"type": "object"}))
        }
        fn side_effect(&self) -> agentos::SideEffect {
            agentos::SideEffect::ReadOnly
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &agentos::ToolContext,
        ) -> Result<agentos::ToolOutput, agentos::ToolError> {
            self.entered.notify_one();
            self.open.notified().await;
            Ok(agentos::ToolOutput::text("opened"))
        }
    }

    /// Starts a run that calls `delay` and `gate` in one response and
    /// returns once the gate call is in the middle.
    async fn run_up_to_the_gate(
        resume_after_restart: bool,
    ) -> (
        Arc<Supervisor>,
        Arc<ExecutionEntry>,
        Arc<GateTool>,
        tempfile::TempDir,
    ) {
        let mut settings = ServerSettings::default();
        settings.execution.resume_after_restart = resume_after_restart;
        let gate = Arc::new(GateTool::default());
        let calls = MockTurn::ToolUses(vec![
            ("delay".into(), serde_json::json!({})),
            ("gate".into(), serde_json::json!({})),
        ]);
        let (supervisor, _provider, dir) = supervisor_with(
            vec![calls, MockTurn::Text("done".into())],
            settings,
            vec![gate.clone()],
        )
        .await;
        let session = supervisor
            .session_store
            .create_session("saved run")
            .await
            .expect("session");
        let submission = submit_turn(&supervisor, &session.to_string(), None, None, None).await;
        let Ok(Submission::Created(entry)) = submission else {
            panic!("submission was not accepted");
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), gate.entered.notified())
            .await
            .expect("the gate call starts");
        (supervisor, entry, gate, dir)
    }

    /// Whether anything is saved for a run: its record, and its calls.
    async fn saved(
        supervisor: &Supervisor,
        id: &str,
    ) -> (Option<String>, Vec<crate::run_record::SavedStep>) {
        (
            supervisor.store.run_record(id).await.expect("record"),
            supervisor.store.run_steps(id).await.expect("steps"),
        )
    }

    // spec: durable-execution.R-004
    // spec: durable-execution.R-005
    // spec: durable-execution.R-006
    #[tokio::test]
    async fn each_call_is_saved_by_itself_and_the_end_of_the_run_deletes_it() {
        let (supervisor, entry, gate, _dir) = run_up_to_the_gate(true).await;
        let id = &entry.spec.id;

        // The delay call ends while the gate call still runs.
        let steps = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let (_, steps) = saved(&supervisor, id).await;
                if steps.iter().any(|step| step.result.is_some()) {
                    return steps;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the finished call is saved while the other one runs");
        let mut calls: Vec<_> = steps
            .iter()
            .map(|step| (step.tool.as_str(), step.result.clone()))
            .collect();
        calls.sort();
        assert_eq!(
            calls,
            [("delay", Some(("done".into(), false))), ("gate", None)]
        );
        let record = saved(&supervisor, id).await.0.expect("a saved run");
        assert!(!SavedRun::from_json(&record).expect("record").policy().owner);

        gate.open.notify_one();
        let row = wait_for_terminal_row(&supervisor, &entry).await;
        assert_eq!(row.status, RunStatus::Completed);
        assert_eq!(saved(&supervisor, id).await, (None, Vec::new()));
    }

    // spec: durable-execution.R-006
    #[tokio::test]
    async fn a_cancelled_or_failed_run_leaves_nothing_saved() {
        let (supervisor, entry, _gate, _dir) = run_up_to_the_gate(true).await;
        assert!(saved(&supervisor, &entry.spec.id).await.0.is_some());
        entry.cancel.cancel();
        let row = wait_for_terminal_row(&supervisor, &entry).await;
        assert_eq!(row.status, RunStatus::Cancelled);
        assert_eq!(saved(&supervisor, &row.id).await, (None, Vec::new()));

        let mut settings = ServerSettings::default();
        settings.execution.resume_after_restart = true;
        // One tool turn, then the script has run out and the provider fails.
        let (supervisor, _provider, _dir) =
            supervisor_with(vec![tool_turn(1)], settings, Vec::new()).await;
        let row = run_to_end(&supervisor, None).await;
        assert_eq!(row.status, RunStatus::Failed);
        assert_eq!(saved(&supervisor, &row.id).await, (None, Vec::new()));
    }

    // spec: durable-execution.R-001
    #[tokio::test]
    async fn nothing_is_saved_unless_it_is_switched_on() {
        let default = ServerSettings::default().execution.resume_after_restart;
        assert!(!default);
        let (supervisor, entry, gate, _dir) = run_up_to_the_gate(default).await;
        assert_eq!(saved(&supervisor, &entry.spec.id).await, (None, Vec::new()));
        gate.open.notify_one();
        let row = wait_for_terminal_row(&supervisor, &entry).await;
        assert_eq!(row.status, RunStatus::Completed);
    }

    async fn ledger(supervisor: &Supervisor) -> Vec<crate::persist::UsageRow> {
        supervisor
            .store
            .usage_rows(&utc_day(now_ms()))
            .await
            .expect("usage rows")
    }

    /// Completed and failed runs are both charged to their account, each
    /// once; a run without an account is charged to nobody.
    #[tokio::test]
    async fn a_finished_run_is_charged_to_its_account_whatever_its_outcome() {
        let (supervisor, _provider, _dir) = scripted_supervisor(
            // Run 1 answers; run 2 uses a tool and then the provider fails;
            // run 3 has no account.
            vec![MockTurn::Text("done".into()), tool_turn(1)],
            None,
        )
        .await;
        let account = UsageAccount::for_caller("orbi", "42", "member");

        let completed = run_to_end(&supervisor, Some(account.clone())).await;
        assert_eq!(completed.status, RunStatus::Completed);
        let rows = ledger(&supervisor).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].input_tokens, rows[0].output_tokens, rows[0].turns),
            (10, 5, 1)
        );

        let failed = run_to_end(&supervisor, Some(account.clone())).await;
        assert_eq!(failed.status, RunStatus::Failed, "{failed:?}");
        assert_eq!(
            (failed.input_tokens, failed.output_tokens),
            (Some(10), Some(20)),
            "the tokens of the turn before the failure are kept"
        );
        let rows = ledger(&supervisor).await;
        assert_eq!(
            (rows[0].input_tokens, rows[0].output_tokens, rows[0].turns),
            (20, 25, 2)
        );

        // A second terminal stamp for the same execution adds nothing.
        supervisor
            .store
            .finish_and_emit(
                &failed.id,
                &crate::persist::TerminalOutcome {
                    status: RunStatus::Failed,
                    finished_ms: now_ms(),
                    turns: 0,
                    tool_calls: 0,
                    input_tokens: 999,
                    output_tokens: 999,
                    error_class: None,
                    error_message: None,
                    cancel_reason: None,
                    usage_account: Some(account.clone()),
                },
                &ExecutionEvent::ExecutionFailed {
                    error_class: "test".into(),
                    error: "again".into(),
                },
            )
            .await
            .expect("second stamp");
        // The provider has no turns left: this run fails before any model
        // response, spends nothing and is not counted as a turn.
        let unpaid = run_to_end(&supervisor, Some(account)).await;
        assert_eq!(unpaid.status, RunStatus::Failed);
        let unaccounted = run_to_end(&supervisor, None).await;
        assert_eq!(unaccounted.status, RunStatus::Failed);
        let rows = ledger(&supervisor).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].input_tokens, rows[0].output_tokens, rows[0].turns),
            (20, 25, 2)
        );
    }

    /// The per-turn cap ends the run once a finished step puts it at the cap
    /// and records why; the tokens it used are still charged. The executor
    /// applies the cap before each model request, so the request that would
    /// follow the step is never sent.
    #[tokio::test]
    async fn the_token_cap_stops_a_run_and_the_tokens_are_still_charged() {
        let script = || {
            vec![
                tool_turn(1),
                tool_turn(2),
                tool_turn(3),
                MockTurn::Text("done".into()),
            ]
        };
        let account = UsageAccount::for_caller("orbi", "42", "member");

        // Each tool turn is 30 tokens: the second reaches a cap of 50.
        let (supervisor, provider, _dir) = scripted_supervisor(script(), Some(50)).await;
        let row = run_to_end(&supervisor, Some(account.clone())).await;
        assert_eq!(row.status, RunStatus::Cancelled, "{row:?}");
        assert_eq!(
            row.cancel_reason.as_deref(),
            Some(crate::budgets::TOKEN_CAP_REASON)
        );
        assert_eq!(
            provider.request_count(),
            2,
            "the third model request was never sent"
        );
        let rows = ledger(&supervisor).await;
        assert_eq!(
            (rows[0].input_tokens, rows[0].output_tokens, rows[0].turns),
            (20, 40, 1),
            "both model responses the run got are charged"
        );

        // A final answer that crosses the cap is kept: its cost is known
        // only once it arrived. One tool turn (30) and the answer (15).
        let (supervisor, provider, _dir) =
            scripted_supervisor(vec![tool_turn(1), MockTurn::Text("done".into())], Some(40)).await;
        let row = run_to_end(&supervisor, Some(account.clone())).await;
        assert_eq!(row.status, RunStatus::Completed, "{row:?}");
        assert_eq!((row.input_tokens, row.output_tokens), (Some(20), Some(25)));
        assert_eq!(provider.request_count(), 2);

        // A cap the run stays under changes nothing, and so does no cap.
        for cap in [Some(106), None] {
            let (supervisor, provider, _dir) = scripted_supervisor(script(), cap).await;
            let row = run_to_end(&supervisor, Some(account.clone())).await;
            assert_eq!(row.status, RunStatus::Completed, "cap {cap:?}: {row:?}");
            assert_eq!(provider.request_count(), 4);
            assert_eq!(
                (row.input_tokens, row.output_tokens),
                (Some(40), Some(65)),
                "three tool turns and the answer"
            );
        }
    }

    /// A run waiting on a person gives its slot back, so other runs start;
    /// it takes one again (waiting for it like a queued run) before it goes
    /// on, and a wait that is dropped early takes a free one at once.
    #[tokio::test]
    async fn a_run_waiting_on_a_person_gives_its_slot_back() {
        let permits = Arc::new(Semaphore::new(1));
        let first = permits.clone().acquire_owned().await.expect("slot");
        let slot = RunSlot::new(permits.clone(), first);
        assert_eq!(permits.available_permits(), 0);

        let lease = slot.lease();
        assert_eq!(permits.available_permits(), 1, "another run can start");
        let other = permits.clone().try_acquire_owned().expect("free slot");
        let restoring = tokio::spawn(async move {
            lease.restore(&CancellationToken::new()).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!restoring.is_finished(), "it waits for a slot to free");
        drop(other);
        restoring.await.expect("restored");
        assert!(slot.is_held());
        assert_eq!(permits.available_permits(), 0);

        drop(slot.lease());
        assert!(slot.is_held(), "a dropped wait takes the free slot at once");
        drop(slot);
        assert_eq!(permits.available_permits(), 1, "the run's end frees it");
    }

    /// A run that ends without an answer leaves a note after the request,
    /// so the next turn does not take the request up again as new; an
    /// answered run leaves none.
    #[tokio::test]
    async fn a_run_that_ends_without_an_answer_leaves_a_note_in_the_history() {
        // One tool turn, then the provider has nothing left and fails.
        let (supervisor, _provider, _dir) = scripted_supervisor(vec![tool_turn(1)], None).await;
        let row = run_to_end(&supervisor, None).await;
        assert_eq!(row.status, RunStatus::Failed, "{row:?}");
        let history = supervisor
            .session_store
            .load_messages(parse_session_id(&row.session_id))
            .await
            .expect("history");
        let last = history.last().expect("a message");
        assert_eq!(last.role, agentos_core::message::Role::Assistant);
        assert!(last.text().contains("Stopped before answering"), "{last:?}");

        let (supervisor, _provider, _dir) =
            scripted_supervisor(vec![MockTurn::Text("done".into())], None).await;
        let row = run_to_end(&supervisor, None).await;
        assert_eq!(row.status, RunStatus::Completed);
        let history = supervisor
            .session_store
            .load_messages(parse_session_id(&row.session_id))
            .await
            .expect("history");
        assert_eq!(history.last().expect("a message").text(), "done");
    }

    /// A reservation is released by every way a submission can end: the
    /// execution reaching a terminal state (completed or failed), and a
    /// submission that creates no execution (busy session, replay).
    #[tokio::test]
    async fn a_reservation_is_released_however_the_submission_ends() {
        let (supervisor, _provider, _dir) =
            scripted_supervisor(vec![tool_turn(1), MockTurn::Text("done".into())], None).await;
        let budgets = crate::budgets::Budgets::new(
            BudgetSettings {
                daily_tokens_global: Some(1_000_000),
                max_tokens_per_turn: Some(500),
                ..BudgetSettings::default()
            },
            supervisor.store.clone(),
        );
        let account = UsageAccount::for_caller("orbi", "42", "member");
        let reserve = || async {
            match budgets.admit(&account, "member").await {
                crate::budgets::Admission::Admitted(reservation) => Some(reservation),
                refused => panic!("{refused:?}"),
            }
        };
        let session = supervisor
            .session_store
            .create_session("reservations")
            .await
            .expect("session")
            .to_string();

        // The run holds its reservation while it works (the delay tool
        // keeps it busy) and gives it back at its terminal stamp.
        let first = reserve().await;
        let Ok(Submission::Created(entry)) = submit_turn(
            &supervisor,
            &session,
            Some("key"),
            Some(account.clone()),
            first,
        )
        .await
        else {
            panic!("submission was not accepted");
        };
        assert_eq!(budgets.reserved_tokens(), 500);

        // The session is busy: nothing is created, the reservation goes.
        let busy = reserve().await;
        assert_eq!(budgets.reserved_tokens(), 1000);
        let refused = submit_turn(&supervisor, &session, None, Some(account.clone()), busy).await;
        assert!(refused.is_err());
        assert_eq!(budgets.reserved_tokens(), 500);

        // A redelivered message replays the first execution.
        let replay = reserve().await;
        let replayed = submit_turn(
            &supervisor,
            &session,
            Some("key"),
            Some(account.clone()),
            replay,
        )
        .await;
        assert!(matches!(replayed, Ok(Submission::Replayed(_))));
        assert_eq!(budgets.reserved_tokens(), 500);

        let row = wait_for_terminal_row(&supervisor, &entry).await;
        assert_eq!(row.status, RunStatus::Completed);
        assert_eq!(budgets.reserved_tokens(), 0, "released at completion");
        assert_eq!(budgets.used_today().await.expect("used"), 45);

        // The script is used up: this run fails, and still releases.
        let failing = reserve().await;
        let Ok(Submission::Created(entry)) =
            submit_turn(&supervisor, &session, None, Some(account), failing).await
        else {
            panic!("submission was not accepted");
        };
        let row = wait_for_terminal_row(&supervisor, &entry).await;
        assert_eq!(row.status, RunStatus::Failed);
        assert_eq!(budgets.reserved_tokens(), 0, "released at failure");
    }
}
