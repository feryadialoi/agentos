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
use crate::state::ServerState;

/// Outbox row states, in dashboard order.
pub const OUTBOX_STATES: [&str; 4] = ["pending", "sending", "delivered", "dead"];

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
}

fn severity_name(severity: Severity) -> &'static str {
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
        }
    }

    pub fn policy(&self) -> &OutboxPolicy {
        &self.policy
    }

    /// Wakes the worker (a stored permit when it is busy).
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Queues `message` for delivery and wakes the worker. `kind` names
    /// the source (`attention`, `permission`, `mcp_auth`).
    pub async fn enqueue(&self, kind: &str, message: &OutboundMessage) -> Result<i64, String> {
        let payload = serde_json::to_string(message).map_err(|error| error.to_string())?;
        let id = self
            .store
            .enqueue_outbox(&NewOutboxRow {
                kind,
                severity: severity_name(message.severity),
                channel_id: &message.conversation.channel_id,
                thread_id: message.conversation.thread_id.as_deref(),
                payload_json: &payload,
            })
            .await?;
        self.wake();
        Ok(id)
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
            match self.store.claim_due_outbox(now_ms()).await {
                Ok(Some(row)) => {
                    self.deliver(adapter, row).await;
                    attempted += 1;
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
                return;
            }
        };
        let result = adapter.send(message).await;
        let write = match result {
            Ok(receipt) => {
                let message_id = Some(receipt.message_id.as_str()).filter(|id| !id.is_empty());
                self.store.mark_outbox_delivered(row.id, message_id).await
            }
            Err(error) => {
                let next = self.next_attempt(&error, row.attempts);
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

    /// How long the worker may sleep before something is due.
    async fn idle_wait(&self) -> Duration {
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

/// Starts the delivery worker: drains due rows, then sleeps until the
/// next row is due, an enqueue wakes it, or the poll interval passes.
pub fn spawn_worker(
    outbox: Arc<Outbox>,
    adapter: Arc<dyn MessageAdapter>,
    shutdown: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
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
    let counts = match state.executions.outbox_counts().await {
        Ok(counts) => counts,
        Err(error) => return ApiError::internal(error).into_response(),
    };
    let mut by_state = serde_json::Map::new();
    for name in OUTBOX_STATES {
        let count = counts
            .iter()
            .find(|(state, _)| state == name)
            .map_or(0, |(_, count)| *count);
        by_state.insert(name.to_owned(), json!(count));
    }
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
            if let Some(app) = state.gateway.get() {
                app.outbox.wake();
            }
            match state.executions.get_outbox(id).await {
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
        let (outbox, _dir) = outbox(fast_policy()).await;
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
}
