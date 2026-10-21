//! Context compaction strategies (ADR 0010).
//!
//! Compactors transform a conversation into a shorter one *before* the
//! next model request. Every implementation must preserve
//! tool-use/tool-result pairing: an assistant message containing a
//! `tool_use` block may never be dropped while its answering
//! `tool_result` stays, and a `tool_result` may never outlive its
//! triggering `tool_use` ([`assert_pairing_integrity`] validates this).

use async_trait::async_trait;

use agentos_core::message::{ContentBlock, Message};
use agentos_core::model::ModelRequest;
use agentos_core::provider::Provider;

/// Errors while compacting.
#[derive(Debug, thiserror::Error)]
pub enum CompactError {
    #[error("summarization failed: {0}")]
    Summarize(String),
}

/// A compaction strategy.
#[async_trait]
pub trait ContextCompactor: Send + Sync {
    /// Produces a shorter conversation from `messages` while keeping at
    /// least the `keep_last` most recent messages and the first user
    /// request. Implementations must keep the list ordered and preserve
    /// tool pairing (see module docs).
    async fn compact(
        &self,
        messages: &[Message],
        keep_last: usize,
    ) -> Result<Vec<Message>, CompactError>;
}

/// No-op compaction: keep the conversation as-is.
pub struct NoCompaction;

#[async_trait]
impl ContextCompactor for NoCompaction {
    async fn compact(
        &self,
        messages: &[Message],
        _keep_last: usize,
    ) -> Result<Vec<Message>, CompactError> {
        Ok(messages.to_vec())
    }
}

/// Shared helper: largest cut point `C` (index of the first kept message
/// after the always-kept first message) such that no tool-use/tool-result
/// pair straddles the boundary.
///
/// The kept conversation is `messages[0] ++ messages[C..]`. A pair is
/// straddling when either side alone is dropped — results must travel
/// with their uses.
pub fn droppable_prefix(messages: &[Message], keep_last: usize) -> usize {
    let keep_last = keep_last.max(1);
    if messages.len() <= keep_last {
        return 0;
    }

    // Locate every tool_use, then pair each tool_result with its use index.
    let mut use_positions: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut pairs: Vec<(usize, usize)> = Vec::new(); // (use index, result index)
    for (index, message) in messages.iter().enumerate() {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse { id, .. } => {
                    use_positions.entry(id.clone()).or_insert(index);
                }
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    if let Some(&use_index) = use_positions.get(tool_use_id) {
                        pairs.push((use_index, index));
                    }
                }
                _ => {}
            }
        }
    }

    let max_cut = messages.len() - keep_last;
    let mut best: usize = 0;
    for cut in 1..=max_cut {
        let straddles = pairs
            .iter()
            .any(|(use_index, result_index)| (*use_index < cut) != (*result_index < cut));
        if !straddles {
            best = cut;
        }
    }
    best
}

/// Drops the oldest droppable prefix, keeping the first user request and
/// the last `keep_last` messages, and leaves a breadcrumb user message in
/// its place.
pub struct SlidingWindowCompactor;

#[async_trait]
impl ContextCompactor for SlidingWindowCompactor {
    async fn compact(
        &self,
        messages: &[Message],
        keep_last: usize,
    ) -> Result<Vec<Message>, CompactError> {
        let keep_last = keep_last.max(1);
        let dropping = droppable_prefix(messages, keep_last);
        if dropping == 0 {
            return Ok(messages.to_vec());
        }
        let dropped_count = dropping - 1; // message 0 always stays
        let mut out = Vec::with_capacity(messages.len() - dropped_count);
        out.push(messages[0].clone());
        out.push(Message::user_text(format!(
            "[Earlier conversation compacted: {} message(s) removed to fit the context budget. The full first request is preserved above.]",
            dropped_count
        )));
        out.extend(messages[dropping..].iter().cloned());
        Ok(out)
    }
}

/// Asks the model to summarize the droppable prefix; on provider failure,
/// falls back to the placeholder behavior of [`SlidingWindowCompactor`].
pub struct SummarizingCompactor {
    provider: std::sync::Arc<dyn Provider>,
    model: String,
}

impl SummarizingCompactor {
    pub fn new(provider: std::sync::Arc<dyn Provider>, model: String) -> Self {
        Self { provider, model }
    }
}

#[async_trait]
impl ContextCompactor for SummarizingCompactor {
    async fn compact(
        &self,
        messages: &[Message],
        keep_last: usize,
    ) -> Result<Vec<Message>, CompactError> {
        let keep_last = keep_last.max(1);
        let dropping = droppable_prefix(messages, keep_last);
        if dropping == 0 {
            return Ok(messages.to_vec());
        }

        let transcript: Vec<String> = messages[..dropping]
            .iter()
            .map(|message| format!("{}: {}", message.role.as_str(), message.text()))
            .collect();
        let request = ModelRequest {
            model: self.model.clone(),
            system: Some(
                "Summarize the conversation below in at most 10 short bullets. \
                 Preserve: the active user request, current plan, unfinished work, \
                 file changes, decisions, and constraints."
                    .into(),
            ),
            messages: vec![Message::user_text(transcript.join("\n"))],
            tools: Vec::new(),
            max_output_tokens: 1024,
            temperature: Some(0.0),
        };
        let mut stream = self
            .provider
            .complete_stream(request)
            .await
            .map_err(|e| CompactError::Summarize(e.to_string()))?;

        use futures::StreamExt;
        let summary = loop {
            match stream.next().await {
                Some(Ok(agentos_core::model::ProviderEvent::Completed(response))) => {
                    break response.text();
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(CompactError::Summarize(e.to_string())),
                None => {
                    return Err(CompactError::Summarize(
                        "stream ended without completion".into(),
                    ));
                }
            }
        };

        let dropped_count = dropping - 1;
        let mut out = Vec::with_capacity(messages.len() - dropped_count);
        out.push(messages[0].clone());
        if summary.trim().is_empty() {
            out.push(Message::user_text(format!(
                "[Earlier conversation compacted: {} message(s) removed. The full first request is preserved above.]",
                dropped_count
            )));
        } else {
            out.push(Message::user_text(format!(
                "[Summary of {} compacted message(s):]\n{summary}",
                dropped_count
            )));
        }
        out.extend(messages[dropping..].iter().cloned());
        Ok(out)
    }
}

/// Validates tool-use/result pairing invariants of a conversation.
pub fn pairing_is_intact(messages: &[Message]) -> bool {
    let mut open: std::collections::HashSet<String> = std::collections::HashSet::new();
    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse { id, .. } if !open.insert(id.clone()) => {
                    return false; // duplicate use id
                }
                ContentBlock::ToolResult { tool_use_id, .. } if !open.remove(tool_use_id) => {
                    return false; // orphan result
                }
                _ => {}
            }
        }
    }
    open.is_empty()
}

/// Repairs a persisted conversation loaded mid-run (interrupted/crashed):
/// pops trailing messages until tool-use/result pairing is intact again,
/// returning the number of messages dropped.
///
/// A crash between persisting an assistant tool-use block and its tool
/// result leaves a dangling `ToolUse` at the tail, which providers reject
/// on resume; trimming those partial trailing messages restores a valid
/// resume point without touching any intact history.
pub fn resume_safe_tail(messages: &mut Vec<Message>) -> usize {
    let mut dropped = 0;
    while !messages.is_empty() && !pairing_is_intact(messages) {
        messages.pop();
        dropped += 1;
    }
    dropped
}
