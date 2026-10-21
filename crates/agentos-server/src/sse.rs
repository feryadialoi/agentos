//! Server-Sent Events streaming for runs: replay of missed events plus
//! live tail, terminated by a `closed` event.
//!
//! Late-subscriber correctness: the stream subscribes to the broadcast
//! channel *first*, then snapshots the replay buffer. Both sides are
//! stamped with sequence numbers, so any event delivered twice (once in
//! the snapshot, once live) is skipped; no event can be missed or doubled.

use std::convert::Infallible;
use std::sync::Arc;

use axum::response::sse::{Event, KeepAlive, Sse};
use futures::Stream;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::state::{BroadcastItem, SequencedEvent};

/// Builds an SSE stream for a run, replaying everything after `after_seq`
/// (use the `Last-Event-ID` header on resume) and tailing live events.
pub fn stream_events(
    record: Arc<super::state::RunRecord>,
    after_seq: u64,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(256);

    tokio::spawn(async move {
        if stream_loop(&record, after_seq, &tx).await {
            let _ = tx.send(Ok(closed_event())).await;
        }
        // Channel closes when sender drops.
    });

    Sse::new(ReceiverStream::new(rx)).keep_alive(KeepAlive::default())
}

/// Drives replay + live tail. Returns `true` when the run closed normally.
async fn stream_loop(
    record: &Arc<super::state::RunRecord>,
    mut last_sent: u64,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
) -> bool {
    // Subscribe before snapshotting so nothing after the subscribe point
    // can be missed; sequence numbers de-duplicate overlap.
    let mut live = record.subscribe();

    // Replay the current buffer.
    for sequenced in record.replay(u64::MAX).await {
        if sequenced.seq <= last_sent {
            continue;
        }
        last_sent = sequenced.seq;
        if tx.send(Ok(event_line(&sequenced))).await.is_err() {
            return false; // client went away
        }
    }

    // If the run is already terminal, close without a stale tail.
    if record.status().await != crate::api::RunStatus::Running {
        // Drain any events arrived after the snapshot (no-op typically).
        while let Ok(sequenced) = live.try_recv() {
            if let BroadcastItem::Event(sequenced) = sequenced {
                if sequenced.seq > last_sent {
                    last_sent = sequenced.seq;
                    if tx.send(Ok(event_line(&sequenced))).await.is_err() {
                        return false;
                    }
                }
            }
        }
        return true;
    }

    // Live tail.
    loop {
        match live.recv().await {
            Ok(BroadcastItem::Event(sequenced)) => {
                if sequenced.seq <= last_sent {
                    continue;
                }
                last_sent = sequenced.seq;
                if tx.send(Ok(event_line(&sequenced))).await.is_err() {
                    return false;
                }
            }
            Ok(BroadcastItem::Closed) => return true,
            // The client fell behind the live channel; re-snapshot and
            // resume the tail from the last sequence we delivered.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                for sequenced in record.replay(u64::MAX).await {
                    if sequenced.seq > last_sent {
                        last_sent = sequenced.seq;
                        if tx.send(Ok(event_line(&sequenced))).await.is_err() {
                            return false;
                        }
                    }
                }
            }
            Err(_) => return false, // closed
        }
    }
}

fn event_line(sequenced: &SequencedEvent) -> Event {
    let name = event_name(&sequenced.event);
    Event::default()
        .event(name)
        .id(sequenced.seq.to_string())
        .data(serde_json::to_string(sequenced).unwrap_or_default())
}

fn closed_event() -> Event {
    Event::default().event("closed").data("{}")
}

/// Stable SSE event names derived from the event tag.
fn event_name(event: &agentos::AgentEvent) -> &'static str {
    use agentos::AgentEvent as E;
    match event {
        E::RunStarted { .. } => "run_started",
        E::RunStateEntered { .. } => "run_state_entered",
        E::TurnStarted { .. } => "turn_started",
        E::ModelRequestStarted { .. } => "model_request_started",
        E::ModelResponseChunk { .. } => "model_response_chunk",
        E::ToolCallRequested { .. } => "tool_call_requested",
        E::ToolApprovalRequested { .. } => "tool_approval_requested",
        E::ToolCallResolved { .. } => "tool_call_resolved",
        E::ToolExecutionStarted { .. } => "tool_execution_started",
        E::ToolExecutionCompleted { .. } => "tool_execution_completed",
        E::ToolExecutionFailed { .. } => "tool_execution_failed",
        E::TurnCompleted { .. } => "turn_completed",
        E::ContextCompacted { .. } => "context_compacted",
        E::RunCompleted { .. } => "run_completed",
        E::RunFailed { .. } => "run_failed",
        E::RunCancelled { .. } => "run_cancelled",
    }
}
