//! WebSocket transport (brief §12): secondary to SSE, for interactive
//! bidirectional workflows (permission decisions, subscriptions with
//! replay cursors, future control messages).
//!
//! Same event source as SSE: the per-execution hub plus the durable log.
//! Protocol (schema-versioned via `WS_PROTOCOL_VERSION`):
//!
//! ```json
//! {"type":"hello","payload":{"protocolVersion":1}}
//! {"type":"execution.subscribe","requestId":"req_1","payload":{"executionId":"…","lastSeq":0}}
//! {"type":"subscribed","requestId":"req_1","payload":{"executionId":"…","fromSeq":42}}
//! {"type":"execution.event","payload":{ …durable envelope… }}
//! {"type":"execution.ended","payload":{"executionId":"…"}}
//! {"type":"permission.decide","requestId":"req_2","payload":{"executionId":"…","permissionId":"…","decision":"allow_once"}}
//! {"type":"permission.decided", … } | {"type":"error","code":…}
//! {"type":"ping"} → {"type":"pong"}
//! ```
//!
//! Bounded outbound queue: a saturated connection is closed with an
//! explicit error frame; the client reconnects and replays from its own
//! cursor. Bounded server memory is preferred over unbounded growth.
//!
//! Liveness: protocol-level pings run on the configured heartbeat
//! interval; a peer that sends nothing for twice that interval (no
//! frames at all — an RFC-compliant client answers pings with pongs) is
//! closed, releasing its tasks and queues.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::broker::{Decision, PermissionBroker};
use crate::events::{EventEnvelope, ExecutionEvent};

/// WebSocket protocol version.
pub const WS_PROTOCOL_VERSION: u32 = 1;

/// Outbound queue capacity (bounded per connection).
const OUTBOUND_CAPACITY: usize = 256;

/// Maximum concurrently open live subscriptions per connection; further
/// subscribes are refused with an error frame (bounded per-connection
/// task and memory footprint; the client reconnects or uses fewer scopes).
const MAX_SCOPES_PER_CONNECTION: usize = 64;

/// Client messages; unknown types receive an error frame.
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum ClientMessage {
    #[serde(rename = "ping")]
    Ping {
        #[serde(rename = "requestId")]
        request_id: Option<Value>,
    },
    #[serde(rename = "execution.subscribe")]
    ExecutionSubscribe {
        #[serde(rename = "requestId")]
        request_id: Option<Value>,
        payload: SubscribePayload,
    },
    #[serde(rename = "permission.decide")]
    PermissionDecide {
        #[serde(rename = "requestId")]
        request_id: Option<Value>,
        payload: DecidePayload,
    },
}

#[derive(Debug, Deserialize)]
struct SubscribePayload {
    #[serde(rename = "executionId")]
    execution_id: String,
    #[serde(default, rename = "lastSeq")]
    last_seq: u64,
}

#[derive(Debug, Deserialize)]
struct DecidePayload {
    #[serde(rename = "executionId")]
    execution_id: String,
    #[serde(rename = "permissionId")]
    permission_id: String,
    decision: String,
}

/// Serves one connection until it closes or goes quiet.
///
/// `ping_interval` also drives the dead-peer policy: the reader closes
/// the connection when nothing arrives from the client for
/// `2 * ping_interval` (an alive client either sends frames or pongs).
pub async fn serve_socket(
    socket: WebSocket,
    registry: Arc<crate::registry::ExecutionRegistry>,
    store: Arc<crate::persist::ExecutionStore>,
    broker: Arc<PermissionBroker>,
    ping_interval: Duration,
) {
    let idle_window = ping_interval.saturating_mul(2);
    let scopes = Arc::new(AtomicUsize::new(0));
    let (mut sink, mut source) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(OUTBOUND_CAPACITY);

    // Writer: forwards queued frames plus periodic protocol-level pings.
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(ping_interval);
        ping.reset();
        loop {
            tokio::select! {
                _ = ping.tick() => {
                    if sink.send(Message::Ping(axum::body::Bytes::new())).await.is_err() {
                        break;
                    }
                }
                message = out_rx.recv() => match message {
                    Some(message) => {
                        if sink.send(message).await.is_err() {
                            break;
                        }
                    }
                    None => break, // sender dropped (reader side gone)
                }
            }
        }
    });

    let _ = out_tx
        .send(text_frame(serde_json::json!({
            "type": "hello",
            "payload": { "protocolVersion": WS_PROTOCOL_VERSION },
        })))
        .await;

    // Reader: handle subscription and decision messages until the client
    // closes or goes quiet. Every inbound frame (including pongs) refreshes the
    // idle timer; a silent peer is closed to release its tasks.
    while let Some(frame) = tokio::time::timeout(idle_window, source.next())
        .await
        .ok()
        .flatten()
    {
        let payload = match frame {
            Ok(Message::Text(text)) => text.to_string(),
            Ok(Message::Binary(bytes)) => {
                if String::from_utf8(bytes.to_vec()).is_err() {
                    let _ = out_tx
                        .send(text_frame(
                            serde_json::json!({"type":"error","code":"bad_frame"}),
                        ))
                        .await;
                    continue;
                } else {
                    String::from_utf8_lossy(&bytes).into_owned()
                }
            }
            Ok(Message::Close(_)) | Err(_) => break,
            // Pong and other control frames count as inbound liveness.
            _ => continue,
        };

        let client: ClientMessage = match serde_json::from_str(&payload) {
            Ok(client) => client,
            Err(_) => {
                let _ = out_tx
                    .send(text_frame(
                        serde_json::json!({"type":"error","code":"bad_message"}),
                    ))
                    .await;
                continue;
            }
        };

        match client {
            ClientMessage::Ping { request_id } => {
                let _ = out_tx
                    .send(text_frame(serde_json::json!({
                        "type": "pong",
                        "requestId": request_id,
                    })))
                    .await;
            }
            ClientMessage::ExecutionSubscribe {
                request_id,
                payload,
            } => {
                handle_subscribe(&registry, &store, &out_tx, &scopes, request_id, payload).await;
            }
            ClientMessage::PermissionDecide {
                request_id,
                payload,
            } => {
                handle_decide(&broker, &out_tx, request_id, payload).await;
            }
        }
    }

    drop(out_tx); // terminates the writer task
    let _ = writer.await;
}

/// Replays from the durable log then hands live tailing to a per-scope
/// task; frames multiplex by execution id.
///
/// The live hub subscription is taken BEFORE the bootstrap replay: events
/// the hub receives during the replay window land in the (bounded)
/// receiver and are deduped against the replay cursor by the tail loop,
/// so the client told `fromSeq: cursor` never misses events between
/// replay completion and the live handoff.
async fn handle_subscribe(
    registry: &Arc<crate::registry::ExecutionRegistry>,
    store: &Arc<crate::persist::ExecutionStore>,
    out_tx: &mpsc::Sender<Message>,
    scopes: &Arc<AtomicUsize>,
    request_id: Option<Value>,
    payload: SubscribePayload,
) {
    let SubscribePayload {
        execution_id,
        last_seq,
    } = payload;

    // Reader loop is serialized, so check-then-increment here is atomic
    // in practice; the increment happens when the scope task is spawned.
    if scopes.load(Ordering::Relaxed) >= MAX_SCOPES_PER_CONNECTION {
        let _ = out_tx
            .send(text_frame(serde_json::json!({
                "type": "error",
                "code": "subscription_limit",
                "requestId": request_id,
            })))
            .await;
        return;
    }

    let entry = match registry.get(&execution_id).await {
        Some(entry) => Some(entry),
        None => {
            // Not live: only finished history may be replayed.
            match store.get_execution(&execution_id).await {
                Ok(Some(record)) if record.status.is_terminal() => None,
                _ => {
                    let _ = out_tx
                        .send(text_frame(serde_json::json!({
                            "type": "error",
                            "code": "not_found",
                            "requestId": request_id.clone(),
                        })))
                        .await;
                    return;
                }
            }
        }
    };

    // Live hub BEFORE replay (no subscribe-window event loss).
    let receiver = match &entry {
        Some(entry) => Some(entry.subscribe_after_history().await),
        None => None,
    };

    // Bootstrap replay from the durable log (ordered, cursor-respecting).
    let mut cursor = last_seq;
    loop {
        let batch = match store.load_events(&execution_id, cursor).await {
            Ok(batch) => batch,
            Err(message) => {
                // A failed durable read must never masquerade as "no
                // history"; the client retries with a new subscribe.
                tracing::error!(%message, execution = %execution_id, "event replay failed");
                let _ = out_tx
                    .send(text_frame(serde_json::json!({
                        "type": "error",
                        "code": "event_store_error",
                        "requestId": request_id,
                    })))
                    .await;
                return;
            }
        };
        if batch.is_empty() {
            break;
        }
        let filled = batch.len();
        for persisted in batch {
            if persisted.seq <= cursor {
                continue;
            }
            cursor = persisted.seq;
            let Ok(envelope) = serde_json::from_str::<EventEnvelope>(&persisted.event) else {
                continue;
            };
            if out_tx
                .send(text_frame(serde_json::json!({
                    "type": "execution.event",
                    "payload": envelope,
                })))
                .await
                .is_err()
            {
                return;
            }
        }
        if filled < 1000 {
            break;
        }
    }

    if out_tx
        .send(text_frame(serde_json::json!({
            "type": "subscribed",
            "requestId": request_id,
            "payload": { "executionId": execution_id, "fromSeq": cursor },
        })))
        .await
        .is_err()
    {
        return;
    }

    let Some(paused) = entry.map(|entry| entry.paused.clone()) else {
        // Terminal record fully replayed; end the scope.
        let _ = out_tx
            .send(text_frame(serde_json::json!({
                "type": "execution.ended",
                "payload": { "executionId": execution_id },
            })))
            .await;
        return;
    };

    let Some(record) = store.get_execution(&execution_id).await.ok().flatten() else {
        // Should never happen for a tracked entry; end the scope.
        let _ = out_tx
            .send(text_frame(serde_json::json!({
                "type": "error",
                "code": "internal",
            })))
            .await;
        return;
    };
    if record.status.is_terminal() {
        // Nothing live to tail (raced an eviction or finished instantly);
        // the terminal event was in the replay — close the scope.
        let _ = out_tx
            .send(text_frame(serde_json::json!({
                "type": "execution.ended",
                "payload": { "executionId": execution_id },
            })))
            .await;
        return;
    }

    let mut receiver = match receiver {
        Some(receiver) => receiver,
        // Unreachable: a receiver was taken exactly when `entry` existed.
        None => return,
    };

    let out_tx = out_tx.clone();
    let scopes = scopes.clone();
    scopes.fetch_add(1, Ordering::Relaxed);
    tokio::spawn(async move {
        let mut cursor = cursor;
        loop {
            let received = tokio::select! {
                biased;
                received = receiver.recv() => received,
                _ = paused.cancelled() => {
                    // The run goes on after the restart; the client finds it
                    // with a new subscribe and its last cursor.
                    let _ = out_tx
                        .send(text_frame(serde_json::json!({
                            "type": "error",
                            "code": "server_restarting",
                        })))
                        .await;
                    break;
                }
            };
            match received {
                Ok(envelope) => {
                    if envelope.seq <= cursor {
                        continue;
                    }
                    cursor = envelope.seq;
                    let frame = text_frame(serde_json::json!({
                        "type": "execution.event",
                        "payload": envelope.as_ref(),
                    }));
                    if out_tx.try_send(frame).is_err() {
                        // Outbound queue saturated: the server closes the
                        // connection; the client reconnects with its own
                        // cursor (bounded memory policy).
                        let _ = out_tx
                            .send(text_frame(serde_json::json!({
                                "type": "error",
                                "code": "outbound_saturated",
                            })))
                            .await;
                        break;
                    }
                    if is_terminal(&envelope) {
                        let _ = out_tx
                            .send(text_frame(serde_json::json!({
                                "type": "execution.ended",
                                "payload": { "executionId": envelope.execution_id },
                            })))
                            .await;
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    // Content dropped while paused; the client replays via
                    // a new subscribe with its last cursor (same semantics
                    // as SSE reconnection).
                    let _ = out_tx
                        .send(text_frame(serde_json::json!({
                            "type": "error",
                            "code": "client_lagged",
                        })))
                        .await;
                    break;
                }
                Err(_) => break, // hub closed (evicted or finished)
            }
        }
        scopes.fetch_sub(1, Ordering::Relaxed);
    });
}

async fn handle_decide(
    broker: &Arc<PermissionBroker>,
    out_tx: &mpsc::Sender<Message>,
    request_id: Option<Value>,
    payload: DecidePayload,
) {
    let Some(decision) = parse_decision(&payload.decision) else {
        let _ = out_tx
            .send(text_frame(serde_json::json!({
                "type": "error",
                "code": "bad_request",
                "requestId": request_id,
            })))
            .await;
        return;
    };
    match broker
        .decide(&payload.execution_id, &payload.permission_id, decision)
        .await
    {
        Ok(outcome) => {
            let _ = out_tx
                .send(text_frame(serde_json::json!({
                    "type": "permission.decided",
                    "requestId": request_id,
                    "payload": {
                        "executionId": payload.execution_id,
                        "permissionId": payload.permission_id,
                        "outcome": outcome.as_text(),
                    },
                })))
                .await;
        }
        Err(_) => {
            // decide() already validated against pending/durable state; the
            // error shape keeps the protocol closed (no partial results).
            let _ = out_tx
                .send(text_frame(serde_json::json!({
                    "type": "error",
                    "code": "permission_unresolved",
                    "requestId": request_id,
                })))
                .await;
        }
    }
}

fn parse_decision(text: &str) -> Option<Decision> {
    match text {
        "allow_once" => Some(Decision::AllowOnce),
        "allow_session" => Some(Decision::AllowSession),
        "deny" => Some(Decision::Deny),
        _ => None,
    }
}

fn is_terminal(envelope: &EventEnvelope) -> bool {
    matches!(
        envelope.data.event,
        ExecutionEvent::ExecutionCompleted { .. }
            | ExecutionEvent::ExecutionFailed { .. }
            | ExecutionEvent::ExecutionCancelled { .. }
    )
}

fn text_frame(value: serde_json::Value) -> Message {
    Message::Text(value.to_string().into())
}
