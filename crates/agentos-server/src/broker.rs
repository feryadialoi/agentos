//! Server-side permission broker (brief §13).
//!
//! Headless operation has no interactive terminal: the runtime's
//! `ApprovalHandler` contract is satisfied by this broker, which turns
//! `Decision::Ask` into a durable, addressable permission request:
//!
//! ```text
//! tool needs approval → runtime calls ScopedApproval (per run)
//!   → broker mints a permission id, persists `pending`
//!   → execution.status = waiting_permission, permission.requested emitted
//!   → an authorized client POSTs a decision (allow_once/allow_session/deny)
//!   → the runtime resumes or the tool is rejected
//! ```
//!
//! Default behavior is **deny** on timeout and on run cancellation. There
//! is no implicit auto-approval when no client is connected. Policy
//! evaluation stays in the runtime; the broker only resolves `ask`.
//!
//! Asks arrive from the executor's approval pass and, for Code Mode, from the
//! sandbox router mid-execution, so several can be pending at once; each one
//! gets its own id, event and card. Sequence numbers come from the entry's
//! locked counter, so they stay unique whichever task stamps.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use agentos::auto_mode::{AutoRun, CardAnswer, CardNote};
use agentos_core::permission::{ApprovalHandler, ApprovalOutcome, PermissionRequest};
use agentos_core::tool::SideEffect;

use crate::api::{ApiError, RunStatus};
use crate::config::PermissionSettings;
use crate::events::{ExecutionEvent, PermissionOutcome};
use crate::persist::{ExecutionStore, now_ms};
use crate::registry::{ExecutionEntry, ExecutionRegistry};

/// Which client decision the API carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    AllowOnce,
    AllowSession,
    Deny,
}

impl Decision {
    /// Parses the API wire form (`allow_once` | `allow_session` | `deny`).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "allow_once" => Some(Self::AllowOnce),
            "allow_session" => Some(Self::AllowSession),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }

    pub fn as_text(&self) -> &'static str {
        match self {
            Self::AllowOnce => "allow_once",
            Self::AllowSession => "allow_session",
            Self::Deny => "deny",
        }
    }

    /// Stored state column text ("allowed_session" is the persistent hint).
    fn state_text(self) -> &'static str {
        match self {
            Self::AllowOnce => "allowed_once",
            Self::AllowSession => "allowed_session",
            Self::Deny => "denied",
        }
    }
}

/// Outcome of a decided or auto-resolved permission request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Allowed(Option<Decision>),
    Denied(Option<Decision>),
    Timeout,
    Cancelled,
}

/// The broker: pending bookkeeping, durable records, audit and events.
pub struct PermissionBroker {
    store: Arc<ExecutionStore>,
    registry: Arc<ExecutionRegistry>,
    settings: PermissionSettings,
    /// Pending requests keyed by permission id; a resolved channel is
    /// removed by the resolving task, so clients can never decide twice.
    pending: tokio::sync::Mutex<HashMap<String, Arc<PendingGrip>>>,
    /// Session-scoped approvals serving `allow_session` (see [`grant_keys`]);
    /// consulted before a request becomes pending. A cache over the
    /// `permission_grants` table: a grant survives a restart and is read
    /// back the first time its session asks again.
    session_cache: tokio::sync::Mutex<HashMap<String, ()>>,
    /// Cancelled when the server stops.
    stopping: CancellationToken,
    /// Whether runs go on after a restart, with the cards they wait for.
    cards_outlive: bool,
    /// Requests of the previous process whose run has not asked again yet.
    carried: tokio::sync::Mutex<Vec<Carried>>,
}

/// A request the previous process raised, waiting for its run to ask again.
struct Carried {
    call_id: String,
    permission_id: String,
    input_json: String,
    created_ms: u64,
    grip: Arc<PendingGrip>,
    /// Holds the answer when there is one already.
    answer: oneshot::Receiver<PermissionOutcome>,
}

struct PendingGrip {
    execution_id: String,
    session_id: String,
    tool: String,
    grant_keys: Vec<String>,
    /// A root or dangerous shell command: "always allow" on it is taken as
    /// "allow once", and no grant is ever written for it.
    no_grant: bool,
    /// Why auto mode did not run the call by itself, for the card.
    note: Option<CardNote>,
    /// Its card never reached anyone, so its denial is nobody's.
    undeliverable: std::sync::atomic::AtomicBool,
    response: StdMutex<Option<oneshot::Sender<PermissionOutcome>>>,
}

impl PendingGrip {
    /// Takes the single-use decision channel; only the taker may decide.
    fn claim(&self) -> Option<oneshot::Sender<PermissionOutcome>> {
        self.response.lock().expect("pending channel lock").take()
    }
}

impl PermissionBroker {
    pub fn new(
        store: Arc<ExecutionStore>,
        registry: Arc<ExecutionRegistry>,
        settings: PermissionSettings,
    ) -> Self {
        Self {
            store,
            registry,
            settings,
            pending: tokio::sync::Mutex::new(HashMap::new()),
            session_cache: tokio::sync::Mutex::new(HashMap::new()),
            stopping: CancellationToken::new(),
            cards_outlive: false,
            carried: tokio::sync::Mutex::new(Vec::new()),
        }
    }

    /// Tells the broker when the server stops, and whether waiting cards
    /// stay open then.
    pub fn with_stopping(mut self, stopping: CancellationToken, cards_outlive: bool) -> Self {
        self.stopping = stopping;
        self.cards_outlive = cards_outlive;
        self
    }

    /// Where the buttons of a card are saved; `None` when no card outlives
    /// the process.
    pub(crate) fn card_store(&self) -> Option<&ExecutionStore> {
        self.cards_outlive.then_some(&*self.store)
    }

    /// Takes over the requests of a run that goes on after a restart. An
    /// open one can be answered from now on, also before the run asks again.
    pub async fn carry(&self, execution_id: &str) -> Result<(), String> {
        for saved in self.store.carried_permissions(execution_id).await? {
            let row = saved.row;
            let input = serde_json::from_str(&row.input_json).unwrap_or_default();
            let note: Option<serde_json::Value> = saved
                .note_json
                .and_then(|note| serde_json::from_str(&note).ok());
            let note = note.map(|note| CardNote {
                reason: note["reason"].as_str().unwrap_or_default().to_owned(),
                once_only: note["once_only"].as_bool().unwrap_or(true),
            });
            let (tx, answer) = oneshot::channel();
            let open = match row.state.as_str() {
                "pending" => Some(tx),
                state => {
                    let _ = tx.send(if state == "denied" {
                        PermissionOutcome::Denied
                    } else {
                        PermissionOutcome::Allowed
                    });
                    None
                }
            };
            let waits = open.is_some();
            let grip = Arc::new(PendingGrip {
                execution_id: row.execution_id.clone(),
                session_id: row.session_id.clone(),
                grant_keys: grant_keys(&row.session_id, &row.tool, &row.input_json),
                no_grant: note.as_ref().is_some_and(|note| note.once_only)
                    || agentos_tools::command_risk::needs_fresh_approval(&row.tool, &input),
                tool: row.tool,
                note,
                undeliverable: Default::default(),
                response: StdMutex::new(open),
            });
            if waits {
                let mut pending = self.pending.lock().await;
                pending.insert(row.id.clone(), grip.clone());
            }
            self.carried.lock().await.push(Carried {
                call_id: saved.call_id,
                permission_id: row.id,
                input_json: row.input_json,
                created_ms: row.created_ms,
                grip,
                answer,
            });
        }
        Ok(())
    }

    async fn has_carried(&self, execution_id: &str, call_id: Option<&str>) -> bool {
        let carried = self.carried.lock().await;
        carried.iter().any(|held| {
            held.grip.execution_id == execution_id && Some(held.call_id.as_str()) == call_id
        })
    }

    /// The request of the previous process for exactly this call.
    async fn take_carried(
        &self,
        execution_id: &str,
        request: &PermissionRequest,
        input_json: &str,
    ) -> Option<Carried> {
        let call_id = request.call_id.as_deref()?;
        let mut carried = self.carried.lock().await;
        let index = carried.iter().position(|held| {
            held.grip.execution_id == execution_id
                && held.call_id == call_id
                && held.grip.tool == request.tool
                && held.input_json == input_json
        })?;
        Some(carried.swap_remove(index))
    }

    /// Closes the requests of the previous process that the run did not ask
    /// for again, such as one that a rule denies now. While the server stops
    /// they stay open for the next process.
    pub async fn drop_carried(&self, execution_id: &str) {
        let left: Vec<Carried> = {
            let mut carried = self.carried.lock().await;
            let (left, others) = std::mem::take(&mut *carried)
                .into_iter()
                .partition(|held| held.grip.execution_id == execution_id);
            *carried = others;
            left
        };
        for held in left {
            self.pending.lock().await.remove(&held.permission_id);
            // Nobody claimed the channel, so nobody has decided.
            if held.grip.claim().is_some() && !self.stopping.is_cancelled() {
                let id = &held.permission_id;
                let _ = self
                    .store
                    .resolve_permission_request(id, "cancelled", now_ms(), None)
                    .await;
            }
        }
    }

    /// Builds the per-run handler; every ask carries the run identity.
    pub fn scoped(
        self: &Arc<Self>,
        execution_id: String,
        session_id: String,
        cancel: CancellationToken,
    ) -> Arc<dyn ApprovalHandler> {
        self.scoped_with_slot(execution_id, session_id, cancel, None, None)
    }

    /// Like [`PermissionBroker::scoped`], for a run holding `slot`: the run
    /// gives the slot back while a card waits for a person. With `auto`,
    /// auto mode decides first which calls need a card.
    pub fn scoped_with_slot(
        self: &Arc<Self>,
        execution_id: String,
        session_id: String,
        cancel: CancellationToken,
        slot: Option<Arc<crate::supervisor::RunSlot>>,
        auto: Option<Arc<AutoRun>>,
    ) -> Arc<dyn ApprovalHandler> {
        Arc::new(ScopedApproval {
            broker: self.clone(),
            execution_id,
            session_id,
            cancel,
            slot,
            auto,
        })
    }

    /// What auto mode wants the card of a pending request to say.
    pub async fn card_note(&self, permission_id: &str) -> Option<CardNote> {
        let pending = self.pending.lock().await;
        pending.get(permission_id)?.note.clone()
    }

    /// Records durably a grant that is already in the session cache.
    async fn persist_grant(&self, session_id: &str, key: &str) {
        if let Err(message) = self.store.insert_permission_grant(session_id, key).await {
            tracing::error!(%message, "persisting session permission grant");
        }
    }

    /// Whether the session holds this grant: the cache first, then the
    /// store (a grant given before a restart).
    async fn has_grant(&self, session_id: &str, key: &str) -> bool {
        if self.session_cache.lock().await.contains_key(key) {
            return true;
        }
        match self.store.has_permission_grant(session_id, key).await {
            Ok(true) => {
                self.session_cache.lock().await.insert(key.to_owned(), ());
                true
            }
            Ok(false) => false,
            Err(message) => {
                tracing::error!(%message, "reading session permission grant");
                false
            }
        }
    }

    /// Clears a session's approvals (session deletion and `/reset`).
    pub async fn clear_session(&self, session_id: &str) {
        let prefix = format!("{session_id}|");
        self.session_cache
            .lock()
            .await
            .retain(|key, _| !key.starts_with(&prefix));
        if let Err(message) = self.store.delete_permission_grants(session_id, None).await {
            tracing::error!(%message, "clearing session permission grants");
        }
    }

    /// Cleanup on terminal stamping (defensive: anything still pending for
    /// a finished run was cancelled via its own await already).
    pub async fn finish_execution(&self, execution_id: &str) {
        self.drop_carried(execution_id).await;
        let mut pending = self.pending.lock().await;
        let doomed: Vec<String> = pending
            .iter()
            .filter(|(_, grip)| grip.execution_id == execution_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in doomed {
            if let Some(sender) = pending.remove(&id).and_then(|grip| grip.claim()) {
                let _ = sender.send(PermissionOutcome::Cancelled);
            }
        }
    }

    /// Denies a pending request whose card could never be shown, so nobody
    /// can answer it: the run stops waiting now instead of holding its run
    /// slot until the timeout. Recorded as `undeliverable`, so a late click
    /// is refused as expired. `false` when it was no longer pending.
    pub async fn deny_undeliverable(&self, execution_id: &str, permission_id: &str) -> bool {
        let grip = self.pending.lock().await.get(permission_id).cloned();
        let Some(grip) = grip.filter(|grip| grip.execution_id == execution_id) else {
            return false;
        };
        let Some(sender) = grip.claim() else {
            return false;
        };
        grip.undeliverable
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if sender.send(PermissionOutcome::Denied).is_err() {
            return false;
        }
        let _ = self
            .store
            .resolve_permission_request(permission_id, "undeliverable", now_ms(), Some("outbox"))
            .await;
        self.pending.lock().await.remove(permission_id);
        true
    }

    /// Applies a client decision (API).
    ///
    /// Atomic and idempotent: the first decision wins; a repeating caller
    /// that sends the *same* decision gets the recorded outcome; a
    /// conflicting or expired request cannot be approved.
    pub async fn decide(
        self: &Arc<Self>,
        execution_id: &str,
        permission_id: &str,
        decision: Decision,
    ) -> Result<PermissionOutcome, ApiError> {
        // Registration order: pending entries are inserted before the
        // event is even broadcast, so lookup cannot race the runtime.
        let grip = {
            let pending = self.pending.lock().await;
            pending.get(permission_id).cloned()
        };
        let Some(grip) = grip else {
            // Not pending: resolve idempotency from the durable record.
            return self
                .replay_decision(execution_id, permission_id, decision)
                .await;
        };
        if grip.execution_id != execution_id {
            return Err(ApiError::permission_unknown(permission_id));
        }
        let decision = if grip.no_grant && decision == Decision::AllowSession {
            Decision::AllowOnce
        } else {
            decision
        };

        let outcome = match decision {
            Decision::AllowOnce | Decision::AllowSession => PermissionOutcome::Allowed,
            Decision::Deny => PermissionOutcome::Denied,
        };
        let Some(sender) = grip.claim() else {
            // Lost the single-use channel: someone decided (or the run
            // resolved) meanwhile; fall back to the durable record.
            return self
                .replay_decision(execution_id, permission_id, decision)
                .await;
        };
        // The waiter already gave up (timeout or cancel): nothing can be
        // decided any more, so no grant is written at all. Without this
        // check an "Always allow" on an expired request stayed granted
        // while the grant was stored and withdrawn, long enough for the
        // session's next request to run on it.
        if sender.is_closed() {
            return self
                .replay_decision(execution_id, permission_id, decision)
                .await;
        }
        let landed = if decision == Decision::AllowSession {
            // One critical section over the grant cache: the grant goes in,
            // the decision is sent, and the grant comes back out if the
            // waiter had given up. `has_grant` reads under the same lock,
            // so no other request can see a grant whose decision did not
            // land. The run's very next call to this tool finds the grant
            // instead of raising a second card: it is in the cache before
            // the send wakes the run.
            let mut cache = self.session_cache.lock().await;
            // Only the keys this decision adds come back out: a command name
            // granted earlier stays granted.
            let added: Vec<&String> = grip
                .grant_keys
                .iter()
                .filter(|key| cache.insert((*key).clone(), ()).is_none())
                .collect();
            let landed = sender.send(outcome).is_ok();
            if !landed {
                for key in added {
                    cache.remove(key);
                }
            }
            landed
        } else {
            sender.send(outcome).is_ok()
        };
        if !landed {
            // The waiter resolved (timeout) as we claimed: nothing was decided.
            return self
                .replay_decision(execution_id, permission_id, decision)
                .await;
        }
        if decision == Decision::AllowSession {
            // Durable only once the decision landed, so a restart cannot
            // bring back a grant that was never given.
            for key in &grip.grant_keys {
                self.persist_grant(&grip.session_id, key).await;
            }
        }
        let _ = self
            .store
            .resolve_permission_request(permission_id, decision.state_text(), now_ms(), Some("api"))
            .await;
        self.pending.lock().await.remove(permission_id);
        self.audit_decision(
            execution_id,
            &grip.session_id,
            permission_id,
            &grip.tool,
            outcome,
        )
        .await;
        Ok(outcome)
    }

    /// Idempotent replay against the durable record: same decision → its
    /// recorded outcome; a different decision or an approved-after-expiry
    /// attempt → conflict.
    async fn replay_decision(
        self: &Arc<Self>,
        execution_id: &str,
        permission_id: &str,
        decision: Decision,
    ) -> Result<PermissionOutcome, ApiError> {
        match self.store.get_permission(execution_id, permission_id).await {
            Ok(Some(row)) => match (row.state.as_str(), decision) {
                // A once-approval replayed as "always" minted no grant, so
                // it must not report one: that falls through to conflict.
                ("allowed_once", Decision::AllowOnce)
                | ("allowed_session", Decision::AllowOnce | Decision::AllowSession) => {
                    Ok(PermissionOutcome::Allowed)
                }
                ("denied", Decision::Deny) => Ok(PermissionOutcome::Denied),
                ("allowed_once" | "allowed_session" | "denied", _) => {
                    Err(ApiError::decision_conflict(permission_id))
                }
                // timeout/cancelled/pending rows are decided history.
                (state, _) => Err(ApiError::permission_expired(permission_id, state)),
            },
            Ok(None) => Err(ApiError::permission_unknown(permission_id)),
            Err(message) => Err(ApiError::internal(message)),
        }
    }

    /// Logs a security-relevant decision (audit trail, brief §13).
    async fn audit_decision(
        self: &Arc<Self>,
        execution_id: &str,
        session_id: &str,
        permission_id: &str,
        tool: &str,
        outcome: PermissionOutcome,
    ) {
        self.store
            .audit(
                "permission",
                "client",
                Some(execution_id),
                Some(session_id),
                outcome.as_text(),
                Some(&serde_json::json!({
                    "permissionId": permission_id,
                    "tool": tool,
                })),
            )
            .await
            .ok();
    }

    /// The runtime path: persist a pending request, notify subscribers,
    /// wait for decision/timeout/cancellation and resolve. Also returns what
    /// a person decided, if one did.
    async fn request(
        self: &Arc<Self>,
        execution_id: &str,
        session_id: &str,
        request: &PermissionRequest,
        note: Option<CardNote>,
        cancel: CancellationToken,
    ) -> (PermissionOutcome, Option<bool>) {
        let reason = note.as_ref().map(|note| note.reason.clone());
        let input_json = serde_json::to_string(&request.input).unwrap_or_else(|_| "{}".into());
        let carried = self.take_carried(execution_id, request, &input_json).await;
        let is_new = carried.is_none();
        let (permission_id, created_ms, grip, rx) = match carried {
            Some(held) => (
                held.permission_id,
                held.created_ms,
                held.grip,
                held.answer,
            ),
            None => {
                let permission_id = uuid::Uuid::now_v7().to_string();
                let note_json = note.as_ref().map(|note| {
                    serde_json::json!({ "reason": note.reason, "once_only": note.once_only })
                        .to_string()
                });
                // Order matters: the decision grip is registered BEFORE
                // anything (row, event) tells the world this request exists,
                // so a fast client's decision can never race the
                // registration.
                let (tx, rx) = oneshot::channel();
                let grip = Arc::new(PendingGrip {
                    execution_id: execution_id.to_owned(),
                    session_id: session_id.to_owned(),
                    tool: request.tool.clone(),
                    grant_keys: grant_keys(session_id, &request.tool, &input_json),
                    no_grant: note.as_ref().is_some_and(|note| note.once_only)
                        || agentos_tools::command_risk::needs_fresh_approval(
                            &request.tool,
                            &request.input,
                        ),
                    note,
                    undeliverable: Default::default(),
                    response: StdMutex::new(Some(tx)),
                });
                self.pending
                    .lock()
                    .await
                    .insert(permission_id.clone(), grip.clone());

                let row = crate::persist::PermissionRow {
                    id: permission_id.clone(),
                    execution_id: execution_id.to_owned(),
                    session_id: session_id.to_owned(),
                    tool: request.tool.clone(),
                    input_json,
                    side_effect: side_effect_text(request.side_effect).to_owned(),
                    state: "pending".into(),
                    created_ms: now_ms(),
                    decided_ms: None,
                };
                let call_id = request.call_id.as_deref();
                let saved = self
                    .store
                    .insert_permission_request(&row, call_id, note_json.as_deref())
                    .await;
                if let Err(message) = saved {
                    tracing::error!(%message, %permission_id, "persisting permission request");
                }
                (permission_id, row.created_ms, grip, rx)
            }
        };

        let entry = self.registry.get(execution_id).await;
        // Overlay the execution status and broadcast the request event.
        if let Some(entry) = &entry {
            if entry
                .transition_to(RunStatus::WaitingPermission)
                .await
                .is_ok()
            {
                let _ = self.store.mark_waiting_permission(execution_id).await;
            }
            if is_new {
                let envelope = entry
                    .stamp(ExecutionEvent::PermissionRequested {
                        permission_id: permission_id.clone(),
                        tool: request.tool.clone(),
                        input: request.input.clone(),
                        side_effect: side_effect_text(request.side_effect).to_owned(),
                        // 0: no limit, it waits for an answer.
                        timeout_seconds: self.settings.timeout.map_or(0, |limit| limit.as_secs()),
                        reason,
                    })
                    .await;
                self.emit(entry, envelope).await;
            }
        }

        if is_new {
            agentos_core::metrics::global().approval_requested();
            self.store
                .audit(
                    "permission",
                    "runtime",
                    Some(execution_id),
                    Some(session_id),
                    "requested",
                    Some(&serde_json::json!({
                        "permissionId": permission_id,
                        "tool": request.tool,
                    })),
                )
                .await
                .ok();
        }

        // Sample starts before the resolve points: client decisions,
        // timeouts and cancellations each contribute one sample with the
        // full pending wait, whatever path resolved them.
        let wait_started = std::time::Instant::now();
        // The limit counts from when the card was raised.
        let waited = std::time::Duration::from_millis(now_ms().saturating_sub(created_ms));
        let timeout = self
            .settings
            .timeout
            .map(|limit| limit.saturating_sub(waited));
        let expired = async {
            match timeout {
                Some(limit) => tokio::time::sleep(limit).await,
                None => std::future::pending().await,
            }
        };
        let outcome = tokio::select! {
            // An answer that is there counts, also past the limit.
            biased;
            resolved = rx => resolved.unwrap_or(PermissionOutcome::Cancelled),
            _ = expired => PermissionOutcome::Timeout,
            _ = cancel.cancelled() => PermissionOutcome::Cancelled,
        };
        agentos_core::metrics::global().permission_decision_millis(
            u64::try_from(wait_started.elapsed().as_millis()).unwrap_or(u64::MAX),
        );

        // The card stays open: the next process goes on waiting for it. When
        // the run ends after all, the next start closes it.
        if outcome == PermissionOutcome::Cancelled
            && self.cards_outlive
            && self.stopping.is_cancelled()
            && request.call_id.is_some()
        {
            self.pending.lock().await.remove(&permission_id);
            return (outcome, None);
        }

        self.finish_request(
            &permission_id,
            execution_id,
            session_id,
            &request.tool,
            outcome,
        )
        .await;
        let nobody = grip.undeliverable.load(std::sync::atomic::Ordering::SeqCst);
        let person = match outcome {
            _ if nobody => None,
            PermissionOutcome::Allowed => Some(true),
            PermissionOutcome::Denied => Some(false),
            PermissionOutcome::Timeout | PermissionOutcome::Cancelled => None,
        };
        (outcome, person)
    }

    /// Resolves one request: durable state, audit, overlay restore, event.
    async fn finish_request(
        self: &Arc<Self>,
        permission_id: &str,
        execution_id: &str,
        session_id: &str,
        tool: &str,
        outcome: PermissionOutcome,
    ) {
        // `decide` records client decisions itself, with the exact state
        // (`allowed_session` included); writing here could race it to the row.
        let auto_resolved = match outcome {
            PermissionOutcome::Allowed | PermissionOutcome::Denied => None,
            PermissionOutcome::Timeout => Some("timeout"),
            PermissionOutcome::Cancelled => Some("cancelled"),
        };
        if let Some(state_text) = auto_resolved {
            let _ = self
                .store
                .resolve_permission_request(permission_id, state_text, now_ms(), None)
                .await;
        }
        let others_pending = {
            let mut pending = self.pending.lock().await;
            pending.remove(permission_id);
            pending
                .values()
                .any(|grip| grip.execution_id == execution_id)
        };
        if outcome != PermissionOutcome::Cancelled {
            self.store
                .audit(
                    "permission",
                    "system",
                    Some(execution_id),
                    Some(session_id),
                    outcome.as_text(),
                    Some(&serde_json::json!({ "tool": tool, "permissionId": permission_id })),
                )
                .await
                .ok();
            if matches!(
                outcome,
                PermissionOutcome::Denied | PermissionOutcome::Timeout
            ) {
                agentos_core::metrics::global().approval_denied();
            }
        }
        if let Some(entry) = self.registry.get(execution_id).await {
            let live = entry.status_async().await;
            // A card that ends because the server stops still waits for its
            // answer: such a run goes on after any time.
            let stopped = outcome == PermissionOutcome::Cancelled && self.stopping.is_cancelled();
            if live.status == RunStatus::WaitingPermission
                && !others_pending
                && !stopped
                && entry.transition_to(RunStatus::Running).await.is_ok()
            {
                let _ = self.store.mark_running_again(execution_id).await;
            }
            let envelope = entry
                .stamp(ExecutionEvent::PermissionDecided {
                    permission_id: permission_id.to_owned(),
                    outcome,
                })
                .await;
            self.emit(&entry, envelope).await;
        }
    }

    /// Persist + fan out (broker-time events ride the same pipeline).
    async fn emit(&self, entry: &Arc<ExecutionEntry>, envelope: crate::events::EventEnvelope) {
        let json = serde_json::to_string(&envelope).unwrap_or_else(|_| "{}".into());
        if let Err(message) = self
            .store
            .append_event(&entry.spec.id, envelope.seq, envelope.ts_ms, &json)
            .await
        {
            tracing::error!(%message, "persisting permission event");
        }
        entry.broadcast(Arc::new(envelope));
    }

    /// Live pending requests of one execution (API listing supplement).
    pub async fn pending_permission_ids(&self, execution_id: &str) -> Vec<String> {
        let pending = self.pending.lock().await;
        pending
            .iter()
            .filter(|(_, grip)| grip.execution_id == execution_id)
            .map(|(id, _)| id.clone())
            .collect()
    }
}

/// One per-run approval handler; the runtime only sees `ApprovalHandler`.
struct ScopedApproval {
    broker: Arc<PermissionBroker>,
    execution_id: String,
    session_id: String,
    cancel: CancellationToken,
    slot: Option<Arc<crate::supervisor::RunSlot>>,
    auto: Option<Arc<AutoRun>>,
}

#[async_trait::async_trait]
impl ApprovalHandler for ScopedApproval {
    async fn request_approval(&self, request: &PermissionRequest) -> bool {
        self.request_approval_outcome(request).await == ApprovalOutcome::Approved
    }

    async fn request_approval_outcome(&self, request: &PermissionRequest) -> ApprovalOutcome {
        // A person was asked about exactly this call before the restart, so
        // their answer decides, not a grant or a mode.
        if self
            .broker
            .has_carried(&self.execution_id, request.call_id.as_deref())
            .await
        {
            return self.card(request, None).await.outcome;
        }
        // Only a person can accept that an action may happen twice, so no
        // grant and no mode decides this one.
        if request.after_interruption {
            let note = CardNote {
                reason: "The server restarted while this call ran, so it may have happened \
                         already."
                    .into(),
                once_only: true,
            };
            return self.card(request, Some(note)).await.outcome;
        }
        // Session-scoped approvals apply before a request becomes pending.
        let input_json = serde_json::to_string(&request.input).unwrap_or_else(|_| "{}".into());
        let keys = grant_keys(&self.session_id, &request.tool, &input_json);
        // A root or dangerous command never matches a grant, even one given
        // for the very same text before the rules got stricter.
        let mut granted =
            !agentos_tools::command_risk::needs_fresh_approval(&request.tool, &request.input);
        for key in &keys {
            granted = granted && self.broker.has_grant(&self.session_id, key).await;
        }
        if let Some(auto) = &self.auto {
            return auto
                .resolve(request, granted, |note| self.card(request, note))
                .await;
        }
        if granted {
            self.broker
                .store
                .audit(
                    "permission",
                    "session_cache",
                    Some(&self.execution_id),
                    Some(&self.session_id),
                    "allowed_session",
                    Some(&serde_json::json!({ "tool": request.tool })),
                )
                .await
                .ok();
            return ApprovalOutcome::Approved;
        }
        self.card(request, None).await.outcome
    }
}

impl ScopedApproval {
    /// Raises a card and waits for its end.
    async fn card(&self, request: &PermissionRequest, note: Option<CardNote>) -> CardAnswer {
        // The ask runs on its own task: when a waiter is dropped (run
        // cancelled, tool timed out), the guard cancels the ask, which still
        // records its row and event and restores the status overlay.
        let ask_token = self.cancel.child_token();
        let _cancel_ask_on_drop = ask_token.clone().drop_guard();
        let broker = self.broker.clone();
        let execution_id = self.execution_id.clone();
        let session_id = self.session_id.clone();
        let request = request.clone();
        // Waiting on a person is not work: the slot goes back meanwhile so
        // other conversations keep answering.
        let lease = self.slot.as_ref().map(|slot| slot.lease());
        let (outcome, owner) = tokio::spawn(async move {
            broker
                .request(&execution_id, &session_id, &request, note, ask_token)
                .await
        })
        .await
        .unwrap_or((PermissionOutcome::Cancelled, None));
        if let Some(lease) = lease {
            lease.restore(&self.cancel).await;
        }
        let outcome = match outcome {
            PermissionOutcome::Allowed => ApprovalOutcome::Approved,
            PermissionOutcome::Timeout => ApprovalOutcome::NoAnswer,
            PermissionOutcome::Denied | PermissionOutcome::Cancelled => ApprovalOutcome::Denied,
        };
        CardAnswer { outcome, owner }
    }
}

/// Stable side-effect text (matches the tools' classification vocabulary).
pub fn side_effect_text(side_effect: SideEffect) -> &'static str {
    match side_effect {
        SideEffect::ReadOnly => "read_only",
        SideEffect::MutatesWorkspace => "mutates_workspace",
        SideEffect::ExternalProcess => "external_process",
        SideEffect::Network => "network",
    }
}

/// Whether "Always allow" covers the whole tool. MCP ids (`server.tool`, the
/// only names with a dot) grant the id with any arguments, since their rules
/// are per id too. A `shell` grant covers the commands the card showed by
/// name ([`shell_grant_names`]); any other built-in stays on the exact
/// request.
pub fn grant_covers_whole_tool(tool: &str) -> bool {
    tool.contains('.')
}

/// The command names a `shell` "always allow" covers, like a terminal
/// agent's `du:*` rule: `du -xhd1 / | sort -rh | head` gives `du`, `head`,
/// `sort`, so a later `du`, alone or piped into those, runs without a card. Empty for
/// other tools, and for a command that cannot be read plainly (that one is
/// granted only as its exact text).
pub fn shell_grant_names(tool: &str, input: &serde_json::Value) -> Vec<String> {
    if tool != "shell" {
        return Vec::new();
    }
    input
        .get("command")
        .or_else(|| input.get("cmd"))
        .and_then(serde_json::Value::as_str)
        .map(agentos_tools::command_risk::command_names)
        .unwrap_or_default()
}

/// Session grant keys, per [`grant_covers_whole_tool`] and
/// [`shell_grant_names`]: one per shell command name, so a grant given on
/// `du | sort | head` also covers a later `du` alone. A request is covered
/// when the session holds every one of its keys.
fn grant_keys(session_id: &str, tool: &str, input_json: &str) -> Vec<String> {
    if grant_covers_whole_tool(tool) {
        return vec![format!("{session_id}|{tool}")];
    }
    let input = serde_json::from_str(input_json).unwrap_or(serde_json::Value::Null);
    let names = shell_grant_names(tool, &input);
    if names.is_empty() {
        vec![format!("{session_id}|{tool}|{input_json}")]
    } else {
        names
            .iter()
            .map(|name| format!("{session_id}|{tool}:{name}"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn broker(store: &Arc<ExecutionStore>) -> Arc<PermissionBroker> {
        Arc::new(PermissionBroker::new(
            store.clone(),
            Arc::new(ExecutionRegistry::default()),
            PermissionSettings {
                timeout: Some(std::time::Duration::from_millis(300)),
                ..Default::default()
            },
        ))
    }

    fn shell(command: &str) -> PermissionRequest {
        PermissionRequest {
            tool: "shell".into(),
            input: serde_json::json!({ "command": command }),
            side_effect: SideEffect::ExternalProcess,
            workspace: None,
            after_interruption: false,
            call_id: None,
        }
    }

    /// Asks through a fresh run handler; `false` means the ask was not
    /// covered by a grant and nobody answered it before the timeout.
    async fn covered(broker: &Arc<PermissionBroker>, request: &PermissionRequest) -> bool {
        broker
            .scoped(
                "exec-2".into(),
                "session-1".into(),
                CancellationToken::new(),
            )
            .request_approval(request)
            .await
    }

    #[tokio::test]
    async fn always_allow_outlives_a_restart_until_the_session_is_cleared() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(
            ExecutionStore::open(&dir.path().join("db.sqlite3"))
                .await
                .expect("store"),
        );
        let first = broker(&store);
        let handler = first.scoped(
            "exec-1".into(),
            "session-1".into(),
            CancellationToken::new(),
        );
        let ask = tokio::spawn(async move { handler.request_approval(&shell("ls")).await });
        let permission_id = loop {
            if let Some(id) = first.pending_permission_ids("exec-1").await.pop() {
                break id;
            }
            tokio::task::yield_now().await;
        };
        first
            .decide("exec-1", &permission_id, Decision::AllowSession)
            .await
            .expect("decided");
        assert!(ask.await.expect("ask"));

        // A new process over the same database: the grant still covers the
        // exact request it was given for, and nothing wider.
        let restarted = broker(&store);
        assert!(covered(&restarted, &shell("ls")).await);
        assert!(!covered(&restarted, &shell("rm -rf /")).await);

        restarted.clear_session("session-1").await;
        assert!(!covered(&broker(&store), &shell("ls")).await);
    }

    #[tokio::test]
    async fn an_unanswered_card_reports_no_answer_not_a_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(
            ExecutionStore::open(&dir.path().join("db.sqlite3"))
                .await
                .expect("store"),
        );
        let first = broker(&store);
        let handler = first.scoped(
            "exec-1".into(),
            "session-1".into(),
            CancellationToken::new(),
        );
        let asked = tokio::spawn(async move {
            let outcome = handler.request_approval_outcome(&shell("ls")).await;
            (outcome, handler)
        });
        let permission_id = loop {
            if let Some(id) = first.pending_permission_ids("exec-1").await.pop() {
                break id;
            }
            tokio::task::yield_now().await;
        };
        let (outcome, handler) = asked.await.expect("ask");
        assert_eq!(
            outcome,
            ApprovalOutcome::NoAnswer,
            "nobody answered in 300 ms"
        );

        // A refusal is still reported as one.
        let refused =
            tokio::spawn(async move { handler.request_approval_outcome(&shell("pwd")).await });
        let refused_id = loop {
            if let Some(id) = first.pending_permission_ids("exec-1").await.pop() {
                if id != permission_id {
                    break id;
                }
            }
            tokio::task::yield_now().await;
        };
        first
            .decide("exec-1", &refused_id, Decision::Deny)
            .await
            .expect("decided");
        assert_eq!(refused.await.expect("ask"), ApprovalOutcome::Denied);
    }

    #[tokio::test]
    async fn a_root_command_is_never_covered_by_a_grant() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(
            ExecutionStore::open(&dir.path().join("db.sqlite3"))
                .await
                .expect("store"),
        );
        let first = broker(&store);
        let handler = first.scoped(
            "exec-1".into(),
            "session-1".into(),
            CancellationToken::new(),
        );
        let request = shell("sudo systemctl reload nginx");
        let asked = request.clone();
        let ask = tokio::spawn(async move { handler.request_approval(&asked).await });
        let permission_id = loop {
            if let Some(id) = first.pending_permission_ids("exec-1").await.pop() {
                break id;
            }
            tokio::task::yield_now().await;
        };
        // "Always allow" runs this one command and writes no grant.
        first
            .decide("exec-1", &permission_id, Decision::AllowSession)
            .await
            .expect("decided");
        assert!(ask.await.expect("ask"));
        let row = store
            .get_permission("exec-1", &permission_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.state, "allowed_once");
        assert!(!covered(&first, &request).await);
        assert!(!covered(&broker(&store), &request).await);

        // A grant stored for the same text (from before the rule) does not match either.
        let input_json = serde_json::to_string(&request.input).expect("json");
        for key in grant_keys("session-1", "shell", &input_json) {
            store
                .insert_permission_grant("session-1", &key)
                .await
                .expect("grant");
        }
        assert!(!covered(&broker(&store), &request).await);
        // An ordinary command with the same kind of grant is still covered.
        let plain = shell("ls");
        for key in grant_keys(
            "session-1",
            "shell",
            &serde_json::to_string(&plain.input).expect("json"),
        ) {
            store
                .insert_permission_grant("session-1", &key)
                .await
                .expect("grant");
        }
        assert!(covered(&broker(&store), &plain).await);
    }

    #[tokio::test]
    async fn a_shell_grant_covers_the_same_commands_with_any_arguments() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(
            ExecutionStore::open(&dir.path().join("db.sqlite3"))
                .await
                .expect("store"),
        );
        let granted = shell("du -xhd1 /srv 2>/dev/null | sort -rh | head -12");
        for key in grant_keys(
            "session-1",
            "shell",
            &serde_json::to_string(&granted.input).expect("json"),
        ) {
            store
                .insert_permission_grant("session-1", &key)
                .await
                .expect("grant");
        }
        let broker = broker(&store);
        assert!(covered(&broker, &shell("du -sh /home | sort -h | head -3")).await);
        // Each name stands on its own, like a `du:*` rule.
        assert!(covered(&broker, &shell("du -sh /home")).await);
        // A command not granted, or with sudo, still asks.
        assert!(!covered(&broker, &shell("du -sh /home | wc -l")).await);
        assert!(!covered(&broker, &shell("rm -r /srv/cache")).await);
        assert!(!covered(&broker, &shell("sudo du -sh / | sort -h | head")).await);
    }

    #[tokio::test]
    async fn a_request_whose_card_went_dead_is_denied_without_waiting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(
            ExecutionStore::open(&dir.path().join("db.sqlite3"))
                .await
                .expect("store"),
        );
        let broker = Arc::new(PermissionBroker::new(
            store.clone(),
            Arc::new(ExecutionRegistry::default()),
            PermissionSettings {
                timeout: Some(std::time::Duration::from_secs(3600)),
                ..Default::default()
            },
        ));
        let handler = broker.scoped(
            "exec-1".into(),
            "session-1".into(),
            CancellationToken::new(),
        );
        let ask = tokio::spawn(async move { handler.request_approval(&shell("ls")).await });
        let permission_id = loop {
            if let Some(id) = broker.pending_permission_ids("exec-1").await.pop() {
                break id;
            }
            tokio::task::yield_now().await;
        };
        assert!(
            !broker
                .deny_undeliverable("exec-other", &permission_id)
                .await
        );
        assert!(broker.deny_undeliverable("exec-1", &permission_id).await);
        let approved = tokio::time::timeout(std::time::Duration::from_secs(5), ask)
            .await
            .expect("resolved long before the timeout")
            .expect("ask");
        assert!(!approved);
        let row = store
            .get_permission("exec-1", &permission_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.state, "undeliverable");
        // A click that arrives later finds it expired.
        let late = broker
            .decide("exec-1", &permission_id, Decision::AllowOnce)
            .await;
        assert_eq!(late.expect_err("refused").code, "permission_expired");
    }
}
