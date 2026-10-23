//! SSE delivery (brief §11): the last-event-id reconnection story.
//!
//! Both transports consume the same pipeline; the stream is built as:
//!
//! 1. subscribe to the live hub (never miss events after this point),
//! 2. bootstrap from the durable log where `seq > cursor`,
//! 3. dedupe + tail live events (subscribe-before-snapshot ordering),
//! 4. finish after the terminal event (the durable log always contains
//!    terminal events, so post-restart replay closes cleanly).
//!
//! Slow subscribers never block the agent loop: the hub is a saturated
//! broadcast channel; a lagged receiver re-bootstraps from the durable
//! log. Heartbeats are wall-clock comments.

use std::convert::Infallible;
use std::sync::Arc;

use axum::response::sse::{Event, KeepAlive, Sse};
use futures::Stream;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::events::{EventEnvelope, ExecutionEvent};
use crate::persist::{ExecutionRow, ExecutionStore};
use crate::registry::ExecutionEntry;

/// Builds an SSE stream for an execution.
pub struct SseSource {
    pub store: Arc<ExecutionStore>,
    pub entry: Option<Arc<ExecutionEntry>>,
    pub record: ExecutionRow,
    pub after_seq: u64,
    pub new_api: bool,
}

impl SseSource {
    /// Wires the stream task and returns the Axum SSE response body.
    pub fn into_sse(
        self,
        heartbeat: std::time::Duration,
    ) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
        let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(256);
        tokio::spawn(async move {
            if stream_loop(&self, &tx).await {
                // The terminal event precedes closure; send the sentinel so
                // clients can rely on a final frame.
                if self.new_api {
                    let _ = tx.send(Ok(Event::default().event("closed"))).await;
                } else {
                    let _ = tx
                        .send(Ok(Event::default().event("closed").data("{}")))
                        .await;
                }
            }
            // Otherwise the client went away; the channel closes.
        });
        Sse::new(ReceiverStream::new(rx)).keep_alive(KeepAlive::new().interval(heartbeat).text(""))
    }
}

/// Drives replay + live tail. Returns `true` when the stream closes.
async fn stream_loop(source: &SseSource, tx: &mpsc::Sender<Result<Event, Infallible>>) -> bool {
    let mut last_sent = source.after_seq;

    // Live channel first: nothing after this point can be missed; the
    // durable log replays whatever came before with sequence dedupe.
    let live = source.entry.as_ref().map(|entry| entry.subscribe());

    // Bootstrap: durable rows after the cursor, ordered by sequence.
    let mut terminal_seen = false;
    loop {
        let batch = match source.store.load_events(&source.record.id, last_sent).await {
            Ok(batch) => batch,
            Err(message) => {
                tracing::error!(%message, execution = %source.record.id, "event replay failed");
                break;
            }
        };
        if batch.is_empty() {
            break;
        }
        let filled = batch.len();
        for persisted in batch {
            if persisted.seq <= last_sent {
                continue;
            }
            last_sent = persisted.seq;
            match serde_json::from_str::<EventEnvelope>(&persisted.event) {
                Ok(envelope) => {
                    if is_terminal(&envelope) {
                        terminal_seen = true;
                    }
                    if tx.send(frame(&envelope, source)).await.is_err() {
                        return false; // client went away
                    }
                }
                Err(message) => {
                    tracing::error!(%message, execution = %source.record.id, "bad stored event");
                }
            }
        }
        if filled < 1000 {
            break; // bootstrap done
        }
    }

    // The replay delivers the terminal event last; no live tail follows a
    // finished execution (event without an open hub would hang forever).
    if terminal_seen {
        return true;
    }

    // No live channel means the execution is finished (or evicted): the
    // bootstrap replay above already delivered everything durably stored.
    let Some(receiver) = live else {
        return true;
    };
    let mut receiver = receiver;

    loop {
        let envelope: Arc<EventEnvelope> = match receiver.recv().await {
            Ok(envelope) => envelope,
            Err(broadcast::error::RecvError::Lagged(_skipped)) => {
                // Slow subscriber: re-bootstrap from the durable log so no
                // required event is lost, then continue tailing.
                agentos_core::metrics::global().event_delivery_failure();
                let batch = source
                    .store
                    .load_events(&source.record.id, last_sent)
                    .await
                    .unwrap_or_default();
                for persisted in batch {
                    if persisted.seq <= last_sent {
                        continue;
                    }
                    last_sent = persisted.seq;
                    if let Ok(replayed) = serde_json::from_str::<EventEnvelope>(&persisted.event) {
                        if tx.send(frame(&replayed, source)).await.is_err() {
                            return false;
                        }
                    }
                }
                continue;
            }
            Err(_closed) => return true, // hub channel closed (evicted entry)
        };

        if envelope.seq <= last_sent {
            continue;
        }
        last_sent = envelope.seq;
        if tx.send(frame(&envelope, source)).await.is_err() {
            agentos_core::metrics::global().event_delivery_failure();
            return false; // subscriber gone; delivery failure recorded
        }
        // Terminal event is the last execution frame of every stream.
        if matches!(
            envelope.data.event,
            ExecutionEvent::ExecutionCompleted { .. }
                | ExecutionEvent::ExecutionFailed { .. }
                | ExecutionEvent::ExecutionCancelled { .. }
        ) {
            return true;
        }
    }
}

/// Formats one SSE frame (`new_api` uses the spec names; legacy uses the
/// old ones — same underlying envelope either way).
/// Whether this envelope closes the execution's stream.
fn is_terminal(envelope: &EventEnvelope) -> bool {
    matches!(
        envelope.data.event,
        ExecutionEvent::ExecutionCompleted { .. }
            | ExecutionEvent::ExecutionFailed { .. }
            | ExecutionEvent::ExecutionCancelled { .. }
    )
}

fn frame(envelope: &EventEnvelope, source: &SseSource) -> Result<Event, Infallible> {
    let id = envelope.seq.to_string();
    if source.new_api {
        let name = crate::events::event_name(&envelope.data.event);
        Ok(Event::default()
            .event(name)
            .id(id)
            .data(serde_json::to_string(envelope).unwrap_or_else(|_| "{}".into())))
    } else {
        let Some(old_name) = crate::events::legacy_event_name(&envelope.data.event) else {
            // The old surface did not emit these event kinds; skipping
            // them keeps the old stream shape without misrepresenting.
            return Ok(Event::default().id(id));
        };
        let payload = serde_json::json!({
            "seq": envelope.seq,
            "event": envelope.data.event,
        });
        Ok(Event::default()
            .event(old_name)
            .id(id)
            .data(serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into())))
    }
}
