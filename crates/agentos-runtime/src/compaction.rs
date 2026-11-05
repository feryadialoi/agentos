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

/// Tool whose whole-skill loads survive compaction (see
/// [`retain_loaded_skills`]).
pub const LOAD_SKILL_TOOL: &str = "load_skill";

/// Bytes of skill bodies kept across compaction, about a third of the
/// server's chat-sized window, so loaded skills cannot crowd out the
/// recent turns the window exists to protect.
const MAX_RETAINED_SKILL_BYTES: usize = 32 * 1024;

/// Successful `load_skill` calls in `messages`, oldest first, as
/// `(tool use block, tool result block, input)`.
pub fn successful_skill_loads(
    messages: &[Message],
) -> Vec<(&ContentBlock, &ContentBlock, &serde_json::Value)> {
    let results: std::collections::HashMap<&str, &ContentBlock> = messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error: false,
                ..
            } => Some((tool_use_id.as_str(), block)),
            _ => None,
        })
        .collect();
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, input } if name == LOAD_SKILL_TOOL => results
                .get(id.as_str())
                .map(|result| (block, *result, input)),
            _ => None,
        })
        .collect()
}

/// Keeps loaded skills in force across compaction.
///
/// A skill body lives in history as a tool result, so a compactor dropping
/// that exchange would silently end the skill mid-task. This runs after any
/// compactor and re-attaches the most recently loaded skills it removed as
/// their original tool-use/tool-result pair, right after the first request.
/// Keeping the pair means skill text stays tool output rather than becoming
/// a user message (ADR 0011) and pairing stays intact (ADR 0010). It needs
/// no per-session state: compaction rewrites only the in-memory request, so
/// each run recovers the loads from its durable history.
///
/// Skills over the byte budget get a one-line reminder to load them again.
/// Bundled-file reads are not retained; the model repeats them on demand.
pub fn retain_loaded_skills(before: &[Message], mut compacted: Vec<Message>) -> Vec<Message> {
    if compacted.is_empty() || before.len() == compacted.len() {
        return compacted;
    }
    let is_present = |wanted: &str| {
        compacted
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::ToolUse { id, .. } if id.as_str() == wanted))
    };
    let mut seen = std::collections::HashSet::new();
    let mut budget = MAX_RETAINED_SKILL_BYTES;
    let mut retained = Vec::new();
    let mut reminders = Vec::new();
    for (tool_use, result, input) in successful_skill_loads(before).into_iter().rev() {
        let (ContentBlock::ToolUse { id, .. }, ContentBlock::ToolResult { content, .. }) =
            (tool_use, result)
        else {
            continue;
        };
        let Some(name) = input.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if input.get("resource").is_some_and(|v| !v.is_null()) || !seen.insert(name) {
            continue;
        }
        if is_present(id.as_str()) {
            budget = budget.saturating_sub(content.len());
        } else if content.len() <= budget {
            budget -= content.len();
            retained.push((tool_use.clone(), result.clone()));
        } else {
            reminders.push(name);
        }
    }
    let mut restored = Vec::with_capacity(retained.len() * 2 + 1);
    for (tool_use, result) in retained.into_iter().rev() {
        restored.push(Message::assistant(vec![tool_use]));
        restored.push(Message::tool_results(vec![result]));
    }
    if !reminders.is_empty() {
        restored.push(Message::user_text(format!(
            "[Loaded skills removed from context to fit the budget: {}. Call load_skill again if the task still needs them.]",
            reminders.join(", ")
        )));
    }
    compacted.splice(1..1, restored);
    compacted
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

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(id: &str, input: serde_json::Value, body: &str, is_error: bool) -> Vec<Message> {
        vec![
            Message::assistant(vec![ContentBlock::ToolUse {
                id: id.into(),
                name: LOAD_SKILL_TOOL.into(),
                input,
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: body.into(),
                is_error,
            }]),
        ]
    }

    fn conversation(loads: Vec<Vec<Message>>, filler: usize) -> Vec<Message> {
        let mut messages = vec![Message::user_text("first request")];
        messages.extend(loads.into_iter().flatten());
        for index in 0..filler {
            messages.push(Message::user_text(format!("filler {index}")));
        }
        messages
    }

    async fn compact(messages: &[Message]) -> Vec<Message> {
        let compacted = SlidingWindowCompactor
            .compact(messages, 4)
            .await
            .expect("compact");
        retain_loaded_skills(messages, compacted)
    }

    #[tokio::test]
    async fn a_loaded_skill_survives_repeated_compaction_without_duplicates() {
        let mut messages = conversation(
            vec![exchange(
                "a",
                serde_json::json!({"name":"alpha"}),
                "ALPHA BODY",
                false,
            )],
            10,
        );
        for round in 0..3 {
            messages = compact(&messages).await;
            assert!(pairing_is_intact(&messages), "round {round}");
            assert_eq!(successful_skill_loads(&messages).len(), 1, "round {round}");
            messages.push(Message::user_text("more"));
            messages.push(Message::user_text("more"));
        }
        assert!(matches!(
            messages[1].content.as_slice(),
            [ContentBlock::ToolUse { .. }]
        ));
    }

    #[tokio::test]
    async fn only_the_latest_successful_whole_skill_loads_are_retained() {
        let messages = conversation(
            vec![
                exchange("old", serde_json::json!({"name":"alpha"}), "OLD", false),
                exchange("new", serde_json::json!({"name":"alpha"}), "NEW", false),
                exchange("bad", serde_json::json!({"name":"broken"}), "nope", true),
                exchange(
                    "file",
                    serde_json::json!({"name":"alpha","resource":"references/a.md"}),
                    "FILE",
                    false,
                ),
                exchange("find", serde_json::json!({"query":"alpha"}), "HITS", false),
            ],
            10,
        );
        let compacted = compact(&messages).await;
        let retained = format!("{compacted:?}");
        assert!(retained.contains("NEW"));
        for gone in ["OLD", "nope", "FILE", "HITS"] {
            assert!(!retained.contains(gone), "{gone} in {retained}");
        }
        assert!(pairing_is_intact(&compacted));
    }

    #[tokio::test]
    async fn skills_over_budget_leave_a_reminder_and_recent_ones_win() {
        let big = "x".repeat(MAX_RETAINED_SKILL_BYTES - 10);
        let messages = conversation(
            vec![
                exchange("a", serde_json::json!({"name":"older"}), &big, false),
                exchange("b", serde_json::json!({"name":"newer"}), &big, false),
            ],
            10,
        );
        let compacted = compact(&messages).await;
        let loads = successful_skill_loads(&compacted);
        assert_eq!(loads.len(), 1);
        assert_eq!(loads[0].2["name"], "newer");
        let reminder = compacted
            .iter()
            .map(Message::text)
            .find(|text| text.contains("Call load_skill again"))
            .expect("reminder");
        assert!(reminder.contains("older") && !reminder.contains("newer"));
    }

    #[tokio::test]
    async fn nothing_changes_when_compaction_dropped_nothing() {
        let messages = conversation(
            vec![exchange(
                "a",
                serde_json::json!({"name":"alpha"}),
                "BODY",
                false,
            )],
            0,
        );
        let compacted = retain_loaded_skills(&messages, messages.clone());
        assert_eq!(compacted.len(), messages.len());
    }
}
