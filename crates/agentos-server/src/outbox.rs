//! Durable outbound queue for gateway notifications (ADR 0038).
//!
//! Attention cards, permission cards and MCP sign-in notices are queued
//! in `gateway_outbox` (execution store) instead of being sent inline.
//! One worker task drains due rows through the [`MessageAdapter`]:
//! success marks the row `delivered`; a transient failure reschedules it
//! with exponential backoff (or exactly the platform's `retry_after` on a
//! rate limit); a permanent rejection, or the last allowed attempt, marks
//! it `dead`. Dead rows stay until an operator retries or deletes them
//! through the delivery endpoints below. Delivery is at least once: a
//! crash between the platform accepting a send and the row being marked
//! delivered posts that message again after restart.
//!
//! Quiet hours (see [`crate::quiet_hours`]): while the configured window
//! is open, messages that [`routing`] classifies as `Hold` are stored as
//! `held` rows instead of `pending`. Once the window is closed (checked
//! on every worker pass, so a server that was down at the end of the
//! window sends on its next start), the worker folds held rows into one
//! digest per channel, queued as a normal `pending` row (retries and
//! dead letters apply), and marks them `digested`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use agentos_gateway::adapter::MessageAdapter;
use agentos_gateway::domain::{OutboundMessage, Severity};
use agentos_gateway::error::GatewayError;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::api::ApiError;
use crate::persist::{ExecutionStore, NewOutboxRow, OutboxChange, OutboxRow, now_ms};
use crate::quiet_hours::{Clock, HeldItem, QuietHours, Routing, SystemClock, routing};
use crate::state::ServerState;

/// Outbox row states, in dashboard order.
pub const OUTBOX_STATES: [&str; 6] = [
    "pending",
    "sending",
    "held",
    "delivered",
    "digested",
    "dead",
];

/// Retry schedule. Defaults: base 2 s, factor 2, cap 5 min, 6 attempts.
/// Tests shrink `base` and `poll` to keep wall time small.
#[derive(Debug, Clone)]
pub struct OutboxPolicy {
    pub base: Duration,
    pub factor: u32,
    pub cap: Duration,
    /// Attempts allowed before a row goes `dead`.
    pub max_attempts: u32,
    /// Longest idle sleep between checks for due rows.
    pub poll: Duration,
}

impl Default for OutboxPolicy {
    fn default() -> Self {
        Self {
            base: Duration::from_secs(2),
            factor: 2,
            cap: Duration::from_secs(300),
            max_attempts: 6,
            poll: Duration::from_secs(15),
        }
    }
}

impl OutboxPolicy {
    /// Wait after the `attempts`-th failed attempt: `base * factor^(n-1)`
    /// capped, plus up to 10% jitter (still capped) so rows that failed
    /// together do not retry in lockstep.
    pub fn backoff(&self, attempts: u32) -> Duration {
        let exponent = attempts.saturating_sub(1).min(30);
        let scaled = self
            .base
            .saturating_mul(self.factor.max(1).saturating_pow(exponent))
            .min(self.cap);
        let spread = (scaled.as_millis() / 10) as u64;
        let jitter = if spread == 0 {
            0
        } else {
            // The low 62 bits of a v7 UUID are random.
            let random = uuid::Uuid::now_v7().as_u128() & ((1u128 << 62) - 1);
            (random % (spread as u128 + 1)) as u64
        };
        (scaled + Duration::from_millis(jitter)).min(self.cap)
    }
}

/// The queue handle shared by every enqueuing path and the worker.
pub struct Outbox {
    store: Arc<ExecutionStore>,
    wake: Notify,
    policy: OutboxPolicy,
    quiet: Option<QuietHours>,
    clock: Arc<dyn Clock>,
    /// Digest wording (ADR 0039); English unless the gateway sets one.
    catalog: Arc<agentos_gateway::Catalog>,
    /// Run once if the row with this id goes `dead` (see
    /// [`Outbox::enqueue_watched`]); dropped when it is delivered.
    dead_hooks: std::sync::Mutex<std::collections::HashMap<i64, DeadHook>>,
}

/// What a watched row does when it can no longer be delivered.
pub type DeadHook = Box<dyn FnOnce() + Send>;

pub(crate) fn severity_name(severity: Severity) -> &'static str {
    match severity {
        Severity::Information => "information",
        Severity::Attention => "attention",
        Severity::Failure => "failure",
    }
}

impl Outbox {
    pub fn new(store: Arc<ExecutionStore>, policy: OutboxPolicy) -> Self {
        Self {
            store,
            wake: Notify::new(),
            policy,
            quiet: None,
            clock: Arc::new(SystemClock),
            catalog: Arc::default(),
            dead_hooks: Default::default(),
        }
    }

    /// Turns quiet hours on (`Some`) or off.
    pub fn with_quiet_hours(mut self, quiet: Option<QuietHours>) -> Self {
        self.quiet = quiet;
        self
    }

    /// The message catalog digests render through.
    pub fn with_catalog(mut self, catalog: Arc<agentos_gateway::Catalog>) -> Self {
        self.catalog = catalog;
        self
    }

    /// Replaces the clock the quiet-hours window is judged by.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn policy(&self) -> &OutboxPolicy {
        &self.policy
    }

    /// The configured quiet window and "now" by this outbox's clock.
    pub fn quiet_hours(&self) -> (Option<QuietHours>, u64) {
        (self.quiet, self.clock.now_ms())
    }

    /// Whether the quiet window is open now.
    fn quiet_now(&self) -> bool {
        self.quiet
            .is_some_and(|quiet| quiet.contains(self.clock.now_ms()))
    }

    /// Wakes the worker (a stored permit when it is busy).
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Queues `message` for delivery and wakes the worker, or, while
    /// quiet hours are open and [`routing`] says `Hold`, stores it as
    /// `held` for the next digest. `kind` names the source
    /// (`attention`, `permission`, `mcp_auth`).
    pub async fn enqueue(&self, kind: &str, message: &OutboundMessage) -> Result<i64, String> {
        let payload = serde_json::to_string(message).map_err(|error| error.to_string())?;
        let row = NewOutboxRow {
            kind,
            severity: severity_name(message.severity),
            channel_id: &message.conversation.channel_id,
            thread_id: message.conversation.thread_id.as_deref(),
            payload_json: &payload,
        };
        if routing(kind, message) == Routing::Hold && self.quiet_now() {
            let id = self.store.hold_outbox(&row).await?;
            tracing::debug!(id, kind, "gateway notice held for the quiet-hours digest");
            return Ok(id);
        }
        let id = self.store.enqueue_outbox(&row).await?;
        self.wake();
        Ok(id)
    }

    /// [`Outbox::enqueue`], plus `on_dead` runs once if the row goes
    /// `dead`. Hooks live in memory: whatever waits on them (a pending
    /// permission request) does not outlive the process either.
    pub async fn enqueue_watched(
        &self,
        kind: &str,
        message: &OutboundMessage,
        on_dead: DeadHook,
    ) -> Result<i64, String> {
        let id = self.enqueue(kind, message).await?;
        self.dead_hooks
            .lock()
            .expect("dead hooks")
            .insert(id, on_dead);
        // The worker may already have given up on the row before the hook
        // was registered.
        if let Ok(Some(row)) = self.store.get_outbox(id).await {
            match row.state.as_str() {
                "dead" => self.settle_hook(id, true),
                "delivered" => self.settle_hook(id, false),
                _ => {}
            }
        }
        Ok(id)
    }

    /// Runs (`dead`) or drops a row's hook, at most once.
    fn settle_hook(&self, id: i64, dead: bool) {
        let hook = self.dead_hooks.lock().expect("dead hooks").remove(&id);
        if let Some(hook) = hook.filter(|_| dead) {
            hook();
        }
    }

    /// Outside quiet hours, folds every `held` row into digest messages
    /// (one per channel, split at Discord's limits), queues them as
    /// `pending` and marks the held rows `digested`. Returns how many
    /// digest messages were queued; nothing is queued when nothing is
    /// held. With quiet hours turned off, rows held under an earlier
    /// configuration are released the same way.
    pub async fn release_held(&self) -> Result<usize, String> {
        if self.quiet_now() {
            return Ok(0);
        }
        let held = self.store.held_outbox().await?;
        if held.is_empty() {
            return Ok(0);
        }
        let mut channels: BTreeMap<(String, Option<String>), Vec<HeldItem>> = BTreeMap::new();
        let mut addresses = BTreeMap::new();
        for row in held {
            let message: Option<OutboundMessage> = serde_json::from_str(&row.payload_json).ok();
            let key = (row.channel_id.clone(), row.thread_id.clone());
            if let Some(message) = &message {
                addresses
                    .entry(key.clone())
                    .or_insert_with(|| message.conversation.clone());
            }
            channels.entry(key).or_default().push(HeldItem {
                id: row.id,
                created_ms: row.created_ms,
                message,
            });
        }
        let mut payloads = Vec::new();
        for (key, items) in &channels {
            let conversation = addresses.get(key).cloned().unwrap_or_else(|| {
                agentos_gateway::domain::ConversationAddress {
                    provider: agentos_gateway::domain::MessageProvider::Discord,
                    installation_id: String::new(),
                    scope_id: None,
                    channel_id: key.0.clone(),
                    thread_id: key.1.clone(),
                }
            });
            for (message, ids) in crate::quiet_hours::build_digests(
                &self.catalog,
                self.quiet.as_ref(),
                &conversation,
                items,
            ) {
                let payload = serde_json::to_string(&message).map_err(|error| error.to_string())?;
                payloads.push((key, payload, ids));
            }
        }
        let digests: Vec<(NewOutboxRow<'_>, Vec<i64>)> = payloads
            .iter()
            .map(|(key, payload, ids)| {
                (
                    NewOutboxRow {
                        kind: "digest",
                        severity: severity_name(Severity::Information),
                        channel_id: &key.0,
                        thread_id: key.1.as_deref(),
                        payload_json: payload,
                    },
                    ids.clone(),
                )
            })
            .collect();
        let queued = self.store.digest_outbox(&digests).await?.len();
        tracing::info!(digests = queued, "quiet hours over; gateway digest queued");
        self.wake();
        Ok(queued)
    }

    /// Records a message that failed outside the queue as `dead` so it
    /// shows on the delivery dashboard and can be retried from there.
    pub async fn record_dead(
        &self,
        kind: &str,
        message: &OutboundMessage,
        attempts: u32,
        error: &str,
    ) -> Result<i64, String> {
        let payload = serde_json::to_string(message).map_err(|error| error.to_string())?;
        self.store
            .record_dead_outbox(
                &NewOutboxRow {
                    kind,
                    severity: severity_name(message.severity),
                    channel_id: &message.conversation.channel_id,
                    thread_id: message.conversation.thread_id.as_deref(),
                    payload_json: &payload,
                },
                attempts,
                error,
            )
            .await
    }

    /// Sends every row that is due now, one at a time in due order.
    /// Returns how many rows were attempted.
    pub async fn drain(&self, adapter: &dyn MessageAdapter) -> usize {
        let mut attempted = 0;
        loop {
            match self
                .store
                .claim_outbox_within(now_ms(), self.policy.max_attempts)
                .await
            {
                Ok(Some(crate::persist::OutboxClaim::Send(row))) => {
                    self.deliver(adapter, *row).await;
                    attempted += 1;
                }
                // Every send of this row ended with the process stopping.
                Ok(Some(crate::persist::OutboxClaim::GivenUp(id))) => {
                    tracing::error!(id, "gateway outbox row given up after repeated crashes");
                    self.settle_hook(id, true);
                }
                Ok(None) => return attempted,
                Err(error) => {
                    tracing::error!(%error, "gateway outbox claim failed");
                    return attempted;
                }
            }
        }
    }

    async fn deliver(&self, adapter: &dyn MessageAdapter, row: OutboxRow) {
        let message: OutboundMessage = match serde_json::from_str(&row.payload_json) {
            Ok(message) => message,
            Err(error) => {
                let reason = format!("stored message unreadable: {error}");
                if let Err(error) = self.store.fail_outbox(row.id, &reason, None).await {
                    tracing::error!(%error, id = row.id, "gateway outbox state write failed");
                }
                self.settle_hook(row.id, true);
                return;
            }
        };
        let result = adapter.send(message).await;
        // The row's final word for its hook: `Some(false)` delivered,
        // `Some(true)` dead, `None` rescheduled.
        let mut settled = Some(false);
        let write = match result {
            Ok(receipt) => {
                let message_id = Some(receipt.message_id.as_str()).filter(|id| !id.is_empty());
                self.store.mark_outbox_delivered(row.id, message_id).await
            }
            Err(error) => {
                let next = self.next_attempt(&error, row.attempts);
                settled = next.is_none().then_some(true);
                match next {
                    Some(_) => tracing::debug!(
                        %error,
                        id = row.id,
                        attempts = row.attempts,
                        "gateway outbox send failed; rescheduled"
                    ),
                    None => tracing::warn!(
                        %error,
                        id = row.id,
                        attempts = row.attempts,
                        kind = %row.kind,
                        "gateway outbox send failed; message is dead"
                    ),
                }
                self.store
                    .fail_outbox(row.id, &error.to_string(), next)
                    .await
            }
        };
        // After the state write, so a hook registered meanwhile is either
        // taken here or sees the final state in `enqueue_watched`.
        if let Some(dead) = settled {
            self.settle_hook(row.id, dead);
        }
        if let Err(error) = write {
            tracing::error!(%error, id = row.id, "gateway outbox state write failed");
        }
    }

    /// When the row is due again, or `None` for dead.
    fn next_attempt(&self, error: &GatewayError, attempts: u32) -> Option<u64> {
        if error.is_permanent() || attempts >= self.policy.max_attempts {
            return None;
        }
        let wait = match error {
            GatewayError::RateLimited { retry_after } => *retry_after,
            _ => self.policy.backoff(attempts),
        };
        Some(now_ms() + wait.as_millis() as u64)
    }

    /// How long the worker may sleep before something is due, waking
    /// no later than the end of an open quiet window.
    async fn idle_wait(&self) -> Duration {
        let wait = self.due_wait().await;
        let now = self.clock.now_ms();
        match self.quiet.and_then(|quiet| quiet.ends_at(now)) {
            Some(end) => wait.min(Duration::from_millis(end.saturating_sub(now)).max(
                // Never spin: the window check is minute-grained.
                Duration::from_millis(10),
            )),
            None => wait,
        }
    }

    async fn due_wait(&self) -> Duration {
        match self.store.next_outbox_due_ms().await {
            Ok(Some(due)) => Duration::from_millis(due.saturating_sub(now_ms()))
                .clamp(Duration::from_millis(10), self.policy.poll),
            Ok(None) => self.policy.poll,
            Err(error) => {
                tracing::error!(%error, "gateway outbox due check failed");
                self.policy.poll
            }
        }
    }
}

/// Starts the delivery worker: releases held rows as a digest once quiet
/// hours are over, drains due rows, then sleeps until the next row is
/// due, the quiet window ends, an enqueue wakes it, or the poll interval
/// passes.
pub fn spawn_worker(
    outbox: Arc<Outbox>,
    adapter: Arc<dyn MessageAdapter>,
    shutdown: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            if let Err(error) = outbox.release_held().await {
                tracing::error!(%error, "gateway quiet-hours digest failed");
            }
            outbox.drain(adapter.as_ref()).await;
            let wait = outbox.idle_wait().await;
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = outbox.wake.notified() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    });
}

// ------------------------------------------------------------------ HTTP

#[derive(Debug, serde::Deserialize)]
pub struct DeliveriesQuery {
    pub state: Option<String>,
    pub limit: Option<u32>,
    pub before: Option<i64>,
}

/// One-line description of the stored message for the dashboard.
fn summary(row: &OutboxRow) -> Option<String> {
    let message: OutboundMessage = serde_json::from_str(&row.payload_json).ok()?;
    let text = message
        .title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(message.body);
    let line = text.lines().next().unwrap_or_default().trim().to_owned();
    if line.chars().count() > 160 {
        Some(format!("{}...", line.chars().take(157).collect::<String>()))
    } else {
        Some(line)
    }
}

fn row_json(row: &OutboxRow) -> Value {
    let mut value = serde_json::to_value(row).unwrap_or(Value::Null);
    value["summary"] = json!(summary(row));
    value
}

fn parse_id(raw: &str) -> Result<i64, ApiError> {
    raw.parse::<i64>()
        .map_err(|_| ApiError::bad_request(format!("{raw:?} is not a delivery id")))
}

fn not_dead(id: i64) -> Response {
    ApiError {
        status: StatusCode::CONFLICT,
        code: "delivery_not_dead",
        message: format!(
            "delivery {id} is not dead; only dead deliveries can be retried or deleted"
        ),
        retry_after: None,
    }
    .into_response()
}

/// Row count for every outbox state (zero included), in dashboard order.
pub(crate) async fn counts_by_state(
    store: &ExecutionStore,
) -> Result<serde_json::Map<String, Value>, String> {
    let counts = store.outbox_counts().await?;
    let mut by_state = serde_json::Map::new();
    for name in OUTBOX_STATES {
        let count = counts
            .iter()
            .find(|(state, _)| state == name)
            .map_or(0, |(_, count)| *count);
        by_state.insert(name.to_owned(), json!(count));
    }
    Ok(by_state)
}

/// `GET /api/v1/gateway/deliveries?state=&limit=&before=`: newest first,
/// with row counts per state.
pub async fn list_deliveries(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<DeliveriesQuery>,
) -> Response {
    let filter = query.state.as_deref().filter(|value| !value.is_empty());
    if let Some(value) = filter {
        if !OUTBOX_STATES.contains(&value) {
            return ApiError::bad_request(format!(
                "state must be one of {}",
                OUTBOX_STATES.join(", ")
            ))
            .into_response();
        }
    }
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let rows = match state
        .executions
        .list_outbox(filter, limit, query.before)
        .await
    {
        Ok(rows) => rows,
        Err(error) => return ApiError::internal(error).into_response(),
    };
    let by_state = match counts_by_state(&state.executions).await {
        Ok(counts) => counts,
        Err(error) => return ApiError::internal(error).into_response(),
    };
    Json(json!({
        "items": rows.iter().map(row_json).collect::<Vec<_>>(),
        "counts": by_state,
    }))
    .into_response()
}

/// `POST /api/v1/gateway/deliveries/{id}/retry`: dead -> pending.
pub async fn retry_delivery(
    State(state): State<Arc<ServerState>>,
    Path(raw): Path<String>,
) -> Response {
    let id = match parse_id(&raw) {
        Ok(id) => id,
        Err(error) => return error.into_response(),
    };
    match state.executions.retry_outbox(id).await {
        Ok(OutboxChange::Done) => {
            // Read before the worker wakes: the answer shows the revived row,
            // not one that is being sent already.
            let row = state.executions.get_outbox(id).await;
            if let Some(app) = state.gateway.get() {
                app.outbox.wake();
            }
            match row {
                Ok(Some(row)) => Json(row_json(&row)).into_response(),
                Ok(None) => ApiError::not_found("delivery", id).into_response(),
                Err(error) => ApiError::internal(error).into_response(),
            }
        }
        Ok(OutboxChange::NotDead) => not_dead(id),
        Ok(OutboxChange::NotFound) => ApiError::not_found("delivery", id).into_response(),
        Err(error) => ApiError::internal(error).into_response(),
    }
}

/// `DELETE /api/v1/gateway/deliveries/{id}`: removes a dead row.
pub async fn delete_delivery(
    State(state): State<Arc<ServerState>>,
    Path(raw): Path<String>,
) -> Response {
    let id = match parse_id(&raw) {
        Ok(id) => id,
        Err(error) => return error.into_response(),
    };
    match state.executions.delete_outbox(id).await {
        Ok(OutboxChange::Done) => Json(json!({ "deleted": true, "id": id })).into_response(),
        Ok(OutboxChange::NotDead) => not_dead(id),
        Ok(OutboxChange::NotFound) => ApiError::not_found("delivery", id).into_response(),
        Err(error) => ApiError::internal(error).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Outbox, OutboxPolicy};
    use crate::persist::{ExecutionStore, now_ms};
    use agentos_gateway::adapter::MessageAdapter;
    use agentos_gateway::domain::{
        ConversationAddress, DeliveryReceipt, InteractionId, MessageKind, MessageProvider,
        OutboundMessage, Severity,
    };
    use agentos_gateway::error::GatewayError;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Adapter answering each send with the next scripted outcome
    /// (success once the script is empty) and recording what it sent.
    #[derive(Default)]
    struct ScriptedAdapter {
        script: Mutex<VecDeque<GatewayError>>,
        sent: Mutex<Vec<OutboundMessage>>,
    }

    impl ScriptedAdapter {
        fn failing(errors: Vec<GatewayError>) -> Self {
            Self {
                script: Mutex::new(errors.into()),
                sent: Mutex::default(),
            }
        }

        fn sent(&self) -> usize {
            self.sent.lock().expect("sent").len()
        }
    }

    #[async_trait::async_trait]
    impl MessageAdapter for ScriptedAdapter {
        async fn acknowledge(&self, _interaction: &InteractionId) -> Result<(), GatewayError> {
            Ok(())
        }

        async fn send(&self, message: OutboundMessage) -> Result<DeliveryReceipt, GatewayError> {
            self.sent.lock().expect("sent").push(message);
            if let Some(error) = self.script.lock().expect("script").pop_front() {
                return Err(error);
            }
            Ok(DeliveryReceipt {
                provider: MessageProvider::Discord,
                message_id: "m-1".into(),
                updated: false,
            })
        }

        async fn update(&self, message: OutboundMessage) -> Result<DeliveryReceipt, GatewayError> {
            self.send(message).await
        }
    }

    fn message() -> OutboundMessage {
        OutboundMessage {
            conversation: ConversationAddress {
                provider: MessageProvider::Discord,
                installation_id: "app".into(),
                scope_id: None,
                channel_id: "c-1".into(),
                thread_id: None,
            },
            kind: MessageKind::Notice,
            severity: Severity::Failure,
            title: Some("Workflow failed".into()),
            body: "detail".into(),
            fields: Vec::new(),
            actions: Vec::new(),
            link: None,
            replaces: None,
            reply_to: None,
        }
    }

    fn fast_policy() -> OutboxPolicy {
        OutboxPolicy {
            base: Duration::from_millis(20),
            poll: Duration::from_millis(20),
            ..OutboxPolicy::default()
        }
    }

    async fn outbox(policy: OutboxPolicy) -> (Outbox, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("outbox.sqlite3"))
            .await
            .expect("store");
        (Outbox::new(Arc::new(store), policy), dir)
    }

    fn server_error() -> GatewayError {
        GatewayError::Delivery("discord rest status 502 Bad Gateway".into())
    }

    /// Drains until the row leaves `pending`/`sending` (bounded).
    async fn settle(
        outbox: &Outbox,
        adapter: &ScriptedAdapter,
        id: i64,
    ) -> crate::persist::OutboxRow {
        for _ in 0..200 {
            outbox.drain(adapter).await;
            let row = outbox
                .store
                .get_outbox(id)
                .await
                .expect("get")
                .expect("row");
            if row.state == "delivered" || row.state == "dead" {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("outbox row {id} never settled");
    }

    #[test]
    fn backoff_doubles_from_the_base_and_caps() {
        let policy = OutboxPolicy::default();
        for (attempts, base_ms) in [(1, 2_000), (2, 4_000), (3, 8_000), (6, 64_000)] {
            let wait = policy.backoff(attempts).as_millis() as u64;
            assert!(
                (base_ms..=base_ms + base_ms / 10).contains(&wait),
                "attempt {attempts}: {wait} ms"
            );
        }
        assert_eq!(policy.backoff(20), Duration::from_secs(300), "capped");
    }

    #[tokio::test]
    async fn transient_failure_then_success_is_delivered_on_attempt_two() {
        // `drain` claims every due row, so a retry that comes due before the
        // drain ends is attempted in the same drain. A 20 ms backoff did on a
        // slow CI runner; 500 ms keeps the retry for the next drain.
        let policy = OutboxPolicy {
            base: Duration::from_millis(500),
            ..fast_policy()
        };
        let (outbox, _dir) = outbox(policy).await;
        let adapter = ScriptedAdapter::failing(vec![server_error()]);
        let id = outbox
            .enqueue("attention", &message())
            .await
            .expect("enqueue");

        assert_eq!(outbox.drain(&adapter).await, 1);
        let rescheduled = outbox
            .store
            .get_outbox(id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(rescheduled.state, "pending");
        assert_eq!(
            rescheduled.last_error.as_deref(),
            Some("delivery failed: discord rest status 502 Bad Gateway")
        );

        let row = settle(&outbox, &adapter, id).await;
        assert_eq!(row.state, "delivered");
        assert_eq!(row.attempts, 2);
        assert_eq!(row.provider_message_id.as_deref(), Some("m-1"));
        assert!(row.last_error.is_none(), "a delivered row carries no error");
        assert_eq!(adapter.sent(), 2);
    }

    #[tokio::test]
    async fn rate_limit_waits_exactly_the_retry_after() {
        let (outbox, _dir) = outbox(fast_policy()).await;
        let adapter = ScriptedAdapter::failing(vec![GatewayError::RateLimited {
            retry_after: Duration::from_millis(1_500),
        }]);
        let id = outbox
            .enqueue("attention", &message())
            .await
            .expect("enqueue");
        let before = now_ms();
        outbox.drain(&adapter).await;
        let after = now_ms();
        let row = outbox
            .store
            .get_outbox(id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(row.state, "pending");
        assert!(
            (before + 1_500..=after + 1_500).contains(&row.next_attempt_ms),
            "next attempt follows retry_after, not the 20 ms backoff"
        );
        assert_eq!(
            outbox.drain(&adapter).await,
            0,
            "not due before retry_after"
        );
    }

    #[tokio::test]
    async fn permanent_rejection_goes_dead_on_the_first_attempt() {
        let (outbox, _dir) = outbox(fast_policy()).await;
        let adapter = ScriptedAdapter::failing(vec![GatewayError::Rejected {
            status: 403,
            detail: "discord rest status 403 Forbidden".into(),
        }]);
        let id = outbox
            .enqueue("attention", &message())
            .await
            .expect("enqueue");
        outbox.drain(&adapter).await;
        let row = outbox
            .store
            .get_outbox(id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!((row.state.as_str(), row.attempts), ("dead", 1));
        assert!(row.last_error.expect("error").contains("403"));
    }

    #[tokio::test]
    async fn a_watched_row_runs_its_hook_only_when_it_goes_dead() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let (outbox, _dir) = outbox(fast_policy()).await;
        let fired = Arc::new(AtomicU32::new(0));
        let hook = |fired: &Arc<AtomicU32>, value: u32| -> super::DeadHook {
            let fired = fired.clone();
            Box::new(move || {
                fired.fetch_add(value, Ordering::SeqCst);
            })
        };

        let delivered = outbox
            .enqueue_watched("permission", &message(), hook(&fired, 10))
            .await
            .expect("enqueue");
        settle(&outbox, &ScriptedAdapter::failing(Vec::new()), delivered).await;
        assert_eq!(
            fired.load(Ordering::SeqCst),
            0,
            "a delivered card is answerable"
        );

        let rejected = ScriptedAdapter::failing(vec![GatewayError::Rejected {
            status: 400,
            detail: "discord rest status 400 Bad Request".into(),
        }]);
        let dead = outbox
            .enqueue_watched("permission", &message(), hook(&fired, 1))
            .await
            .expect("enqueue");
        assert_eq!(settle(&outbox, &rejected, dead).await.state, "dead");
        assert_eq!(
            fired.load(Ordering::SeqCst),
            1,
            "the dead card's hook ran once"
        );
        assert!(outbox.dead_hooks.lock().expect("hooks").is_empty());
    }

    #[tokio::test]
    async fn sixth_failed_attempt_goes_dead() {
        let (outbox, _dir) = outbox(OutboxPolicy {
            base: Duration::from_millis(1),
            ..fast_policy()
        })
        .await;
        let adapter = ScriptedAdapter::failing((0..10).map(|_| server_error()).collect());
        let id = outbox
            .enqueue("attention", &message())
            .await
            .expect("enqueue");
        let row = settle(&outbox, &adapter, id).await;
        assert_eq!((row.state.as_str(), row.attempts), ("dead", 6));
        assert_eq!(adapter.sent(), 6);
    }

    #[tokio::test]
    async fn the_worker_wakes_on_enqueue() {
        let (outbox, _dir) = outbox(OutboxPolicy {
            poll: Duration::from_secs(60),
            ..fast_policy()
        })
        .await;
        let outbox = Arc::new(outbox);
        let adapter = Arc::new(ScriptedAdapter::default());
        let shutdown = tokio_util::sync::CancellationToken::new();
        super::spawn_worker(outbox.clone(), adapter.clone(), shutdown.clone());
        // Let the worker reach its (60 s) idle sleep first.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let id = outbox
            .enqueue("attention", &message())
            .await
            .expect("enqueue");
        let mut delivered = false;
        for _ in 0..100 {
            let row = outbox
                .store
                .get_outbox(id)
                .await
                .expect("get")
                .expect("row");
            if row.state == "delivered" {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        shutdown.cancel();
        assert!(delivered, "enqueue wakes the idle worker");
    }

    // ------------------------------------------------------ quiet hours

    /// 2026-11-08 00:00:00 UTC.
    const MIDNIGHT_UTC: u64 = 1_794_096_000_000;
    const HOUR: u64 = 3_600_000;

    /// A clock the test moves by hand.
    struct FakeClock(std::sync::atomic::AtomicU64);

    impl FakeClock {
        fn at(ms: u64) -> Arc<Self> {
            Arc::new(Self(std::sync::atomic::AtomicU64::new(ms)))
        }

        fn set(&self, ms: u64) {
            self.0.store(ms, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl crate::quiet_hours::Clock for FakeClock {
        fn now_ms(&self) -> u64 {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// 22:00 to 07:00 UTC.
    fn night() -> crate::quiet_hours::QuietHours {
        crate::quiet_hours::QuietHours::new(22 * 60, 7 * 60, 0)
    }

    fn notice(kind: MessageKind, severity: Severity, title: &str) -> OutboundMessage {
        OutboundMessage {
            kind,
            severity,
            title: Some(title.into()),
            body: format!("{title} detail"),
            conversation: ConversationAddress {
                channel_id: "chan-notify".into(),
                ..message().conversation
            },
            ..message()
        }
    }

    async fn state_of(outbox: &Outbox, id: i64) -> String {
        outbox
            .store
            .get_outbox(id)
            .await
            .expect("get")
            .expect("row")
            .state
    }

    #[tokio::test]
    async fn held_notices_go_out_as_one_digest_when_quiet_hours_end() {
        let clock = FakeClock::at(MIDNIGHT_UTC + 23 * HOUR);
        let (outbox, _dir) = outbox(fast_policy()).await;
        let outbox = outbox
            .with_quiet_hours(Some(night()))
            .with_clock(clock.clone());
        let adapter = ScriptedAdapter::default();

        let completed = outbox
            .enqueue(
                "attention",
                &notice(
                    MessageKind::Notice,
                    Severity::Information,
                    "Workflow completed: wf-1",
                ),
            )
            .await
            .expect("enqueue");
        let gate = outbox
            .enqueue(
                "attention",
                &notice(
                    MessageKind::Notice,
                    Severity::Attention,
                    "Gate failed: wf-2 (tests)",
                ),
            )
            .await
            .expect("enqueue");
        let approval = outbox
            .enqueue(
                "attention",
                &notice(
                    MessageKind::ApprovalNotice,
                    Severity::Attention,
                    "Approval requested",
                ),
            )
            .await
            .expect("enqueue");
        let failed = outbox
            .enqueue(
                "attention",
                &notice(
                    MessageKind::Notice,
                    Severity::Failure,
                    "Workflow failed: wf-3",
                ),
            )
            .await
            .expect("enqueue");
        let permission = outbox
            .enqueue(
                "permission",
                &notice(
                    MessageKind::Notice,
                    Severity::Information,
                    "Permission needed",
                ),
            )
            .await
            .expect("enqueue");

        assert_eq!(state_of(&outbox, completed).await, "held");
        assert_eq!(state_of(&outbox, gate).await, "held");
        assert_eq!(
            outbox.drain(&adapter).await,
            3,
            "bypassing notices send now"
        );
        for id in [approval, failed, permission] {
            assert_eq!(state_of(&outbox, id).await, "delivered");
        }
        assert_eq!(
            outbox.release_held().await.expect("release"),
            0,
            "nothing is released while the window is open"
        );
        assert_eq!(outbox.drain(&adapter).await, 0);

        // 06:59 is still quiet; 07:00 closes the window.
        clock.set(MIDNIGHT_UTC + 30 * HOUR + 59 * 60_000);
        assert_eq!(outbox.release_held().await.expect("release"), 0);
        clock.set(MIDNIGHT_UTC + 31 * HOUR);
        assert_eq!(outbox.release_held().await.expect("release"), 1);
        assert_eq!(
            outbox.release_held().await.expect("release"),
            0,
            "no digest when nothing is held"
        );
        assert_eq!(outbox.drain(&adapter).await, 1);

        {
            let sent = adapter.sent.lock().expect("sent");
            assert_eq!(sent.len(), 4);
            let digest = &sent[3];
            assert_eq!(digest.title.as_deref(), Some("Overnight digest"));
            assert_eq!(digest.conversation.channel_id, "chan-notify");
            let labels: Vec<&str> = digest.fields.iter().map(|f| f.label.as_str()).collect();
            assert_eq!(
                labels,
                ["Workflow completed: wf-1", "Gate failed: wf-2 (tests)"]
            );
        }
        let completed_row = outbox
            .store
            .get_outbox(completed)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(completed_row.state, "digested");
        let digest_id = completed_row.digest_id.expect("linked to the digest");
        let digest_row = outbox
            .store
            .get_outbox(digest_id)
            .await
            .expect("get")
            .expect("digest row");
        assert_eq!(
            (digest_row.kind.as_str(), digest_row.state.as_str()),
            ("digest", "delivered")
        );
    }

    #[tokio::test]
    async fn held_rows_are_digested_on_the_first_start_after_the_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outbox-quiet-restart.sqlite3");
        let held = {
            let store = ExecutionStore::open(&path).await.expect("store");
            let outbox = Outbox::new(Arc::new(store), fast_policy())
                .with_quiet_hours(Some(night()))
                .with_clock(FakeClock::at(MIDNIGHT_UTC + 23 * HOUR));
            outbox
                .enqueue(
                    "attention",
                    &notice(
                        MessageKind::Notice,
                        Severity::Information,
                        "Workflow completed: wf-9",
                    ),
                )
                .await
                .expect("enqueue")
        };
        // The process was down at 07:00; it starts again at 08:00.
        let store = ExecutionStore::open(&path).await.expect("reopen");
        let outbox = Arc::new(
            Outbox::new(Arc::new(store), fast_policy())
                .with_quiet_hours(Some(night()))
                .with_clock(FakeClock::at(MIDNIGHT_UTC + 32 * HOUR)),
        );
        assert_eq!(
            state_of(&outbox, held).await,
            "held",
            "survived the restart"
        );
        let adapter = Arc::new(ScriptedAdapter::default());
        let shutdown = tokio_util::sync::CancellationToken::new();
        super::spawn_worker(outbox.clone(), adapter.clone(), shutdown.clone());
        let mut digested = false;
        for _ in 0..100 {
            if state_of(&outbox, held).await == "digested" && adapter.sent() == 1 {
                digested = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        shutdown.cancel();
        assert!(digested, "the worker's first pass sends the digest");
        let sent = adapter.sent.lock().expect("sent");
        assert_eq!(sent[0].title.as_deref(), Some("Overnight digest"));
        assert_eq!(sent[0].fields[0].label, "Workflow completed: wf-9");
    }
}
