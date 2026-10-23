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

use std::sync::Arc;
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

/// Serves one connection until it closes.
pub async fn serve_socket(
    socket: WebSocket,
    registry: Arc<crate::registry::ExecutionRegistry>,
    store: Arc<crate::persist::ExecutionStore>,
    broker: Arc<PermissionBroker>,
) {
    let (mut sink, mut source) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(OUTBOUND_CAPACITY);

    // Writer: forwards queued frames plus periodic protocol-level pings.
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(Duration::from_secs(30));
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

    // Reader: handle subscription and decision messages until close.
    while let Some(frame) = source.next().await {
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
            // Pong and other control frames are transport-level noise.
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
                handle_subscribe(&registry, &store, &out_tx, request_id, payload).await;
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
async fn handle_subscribe(
    registry: &Arc<crate::registry::ExecutionRegistry>,
    store: &Arc<crate::persist::ExecutionStore>,
    out_tx: &mpsc::Sender<Message>,
    request_id: Option<Value>,
    payload: SubscribePayload,
) {
    let SubscribePayload {
        execution_id,
        last_seq,
    } = payload;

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

    // Bootstrap replay from the durable log (ordered, cursor-respecting).
    let mut cursor = last_seq;
    loop {
        let batch = store
            .load_events(&execution_id, cursor)
            .await
            .unwrap_or_default();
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

    let Some(entry) = entry else {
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

    let mut receiver = entry.subscribe();
    let out_tx = out_tx.clone();
    tokio::spawn(async move {
        let mut cursor = cursor;
        loop {
            match receiver.recv().await {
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
                        return;
                    }
                    if is_terminal(&envelope) {
                        let _ = out_tx
                            .send(text_frame(serde_json::json!({
                                "type": "execution.ended",
                                "payload": { "executionId": envelope.execution_id },
                            })))
                            .await;
                        return;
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
                    return;
                }
                Err(_) => return, // hub closed (evicted or finished)
            }
        }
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
