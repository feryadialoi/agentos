//! Property tests for context compaction (`compaction.rs`, ADR 0010).
//!
//! Transcripts are generated valid: a first user request, then user
//! texts, assistant texts, and assistant turns with one to three
//! `tool_use` blocks (some of them `load_skill`) whose `tool_result`
//! blocks all arrive in the next message. "Valid" below means exactly
//! that shape: every `tool_use` id is unique and answered in the very next
//! message, and every `tool_result` answers a `tool_use` of the message
//! right before it.
//!
//! Invariants:
//! - Every strategy (none, sliding window, summarizing with a working and
//!   with a failing summarizer), followed by `retain_loaded_skills` as the
//!   executor runs it, returns a valid transcript; it starts with the
//!   original first request (so never with a dangling `tool_result`);
//!   keeps the last `keep_last` messages; keeps `tool_use` blocks in their
//!   original order; and compacting the output again is still valid.
//! - `resume_safe_tail` on any prefix of a valid transcript (a crash can
//!   stop the log anywhere, including between a `tool_use` and its result)
//!   returns the longest prefix that is a valid transcript.

use std::collections::HashSet;
use std::sync::Arc;

use agentos_core::Usage;
use agentos_core::message::{ContentBlock, Message, Role};
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, StopReason};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_runtime::compaction::{
    ContextCompactor, LOAD_SKILL_TOOL, NoCompaction, SlidingWindowCompactor, SummarizingCompactor,
    pairing_is_intact, resume_safe_tail, retain_loaded_skills,
};
use proptest::prelude::*;

/// Summarizer stand-in: answers every request with a fixed summary, or
/// fails every request.
struct Summarizer {
    fails: bool,
}

#[async_trait::async_trait]
impl Provider for Summarizer {
    fn name(&self) -> &str {
        "summarizer"
    }

    async fn complete_stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
        if self.fails {
            return Err(ProviderError::Protocol("summarizer is down".into()));
        }
        let response = ModelResponse {
            content: vec![ContentBlock::Text {
                text: "- the user asked for things".into(),
            }],
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
                ..Usage::default()
            },
        };
        Ok(Box::pin(futures::stream::iter(vec![Ok(
            ProviderEvent::Completed(Box::new(response)),
        )])))
    }
}

/// One step of a generated conversation.
#[derive(Debug, Clone)]
enum Step {
    UserText,
    AssistantText,
    /// Tool calls: (is `load_skill`, skill name index, result is an error,
    /// result size in bytes).
    Tools(Vec<(bool, usize, bool, usize)>),
}

fn step() -> impl Strategy<Value = Step> {
    let call = (
        prop::bool::weighted(0.4),
        0usize..3,
        prop::bool::weighted(0.2),
        prop_oneof![9 => 1usize..200, 1 => 10_000usize..20_000],
    );
    prop_oneof![
        2 => Just(Step::UserText),
        1 => Just(Step::AssistantText),
        4 => prop::collection::vec(call, 1..4).prop_map(Step::Tools),
    ]
}

fn transcript(steps: &[Step]) -> Vec<Message> {
    let mut messages = vec![Message::user_text("the first request")];
    let mut next = 0;
    for (index, step) in steps.iter().enumerate() {
        match step {
            Step::UserText => messages.push(Message::user_text(format!("user {index}"))),
            Step::AssistantText => messages.push(Message::assistant(vec![ContentBlock::Text {
                text: format!("assistant {index}"),
            }])),
            Step::Tools(calls) => {
                let mut uses = vec![ContentBlock::Text {
                    text: format!("calling tools {index}"),
                }];
                let mut results = Vec::new();
                for (skill, name, is_error, size) in calls {
                    let id = format!("t{next}");
                    next += 1;
                    let (tool, input) = if *skill {
                        (
                            LOAD_SKILL_TOOL.to_owned(),
                            serde_json::json!({ "name": format!("skill-{name}") }),
                        )
                    } else {
                        ("read".to_owned(), serde_json::json!({ "path": "a" }))
                    };
                    uses.push(ContentBlock::ToolUse {
                        id: id.clone(),
                        name: tool,
                        input,
                    });
                    results.push(ContentBlock::ToolResult {
                        tool_use_id: id,
                        content: "x".repeat(*size),
                        is_error: *is_error,
                    });
                }
                messages.push(Message::assistant(uses));
                messages.push(Message::tool_results(results));
            }
        }
    }
    messages
}

fn uses(message: &Message) -> Vec<&str> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect()
}

fn results(message: &Message) -> Vec<&str> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect()
}

/// The validity described in the module docs, with the reason it fails.
fn validity(messages: &[Message]) -> Result<(), String> {
    if !pairing_is_intact(messages) {
        return Err("pairing_is_intact is false".into());
    }
    let mut seen = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        let used = uses(message);
        for id in &used {
            if !seen.insert(id.to_string()) {
                return Err(format!("tool_use {id} appears twice"));
            }
        }
        if !used.is_empty() {
            if message.role != Role::Assistant {
                return Err(format!("message {index} has tool_use but is not assistant"));
            }
            let answered: HashSet<&str> = messages
                .get(index + 1)
                .map(|next| results(next).into_iter().collect())
                .unwrap_or_default();
            if let Some(id) = used.iter().find(|id| !answered.contains(**id)) {
                return Err(format!("tool_use {id} at {index} is not answered next"));
            }
        }
        let answers = results(message);
        if !answers.is_empty() {
            let asked: HashSet<&str> = index
                .checked_sub(1)
                .map(|previous| uses(&messages[previous]).into_iter().collect())
                .unwrap_or_default();
            if let Some(id) = answers.iter().find(|id| !asked.contains(**id)) {
                return Err(format!(
                    "tool_result {id} at {index} does not answer the previous message"
                ));
            }
        }
    }
    Ok(())
}

fn use_order(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .flat_map(|message| uses(message).into_iter().map(str::to_owned))
        .collect()
}

fn is_subsequence(part: &[String], whole: &[String]) -> bool {
    let mut whole = whole.iter();
    part.iter()
        .all(|item| whole.any(|candidate| candidate == item))
}

fn check_compacted(before: &[Message], after: &[Message], keep_last: usize) -> Result<(), String> {
    validity(after)?;
    let first = after.first().ok_or("empty output")?;
    if first.id != before[0].id {
        return Err("output does not start with the first request".into());
    }
    let keep = keep_last.max(1).min(before.len());
    let tail_before: Vec<_> = before[before.len() - keep..].iter().map(|m| m.id).collect();
    if after.len() < keep {
        return Err(format!(
            "output has {} messages, keep_last {keep}",
            after.len()
        ));
    }
    let tail_after: Vec<_> = after[after.len() - keep..].iter().map(|m| m.id).collect();
    if tail_before != tail_after {
        return Err(format!("the last {keep} messages were not kept"));
    }
    if !is_subsequence(&use_order(after), &use_order(before)) {
        return Err("tool_use blocks are out of their original order".into());
    }
    Ok(())
}

async fn compact_all(messages: &[Message], keep_last: usize) -> Result<(), String> {
    let strategies: Vec<(&str, Arc<dyn ContextCompactor>)> = vec![
        ("none", Arc::new(NoCompaction)),
        ("sliding", Arc::new(SlidingWindowCompactor)),
        (
            "summarizing",
            Arc::new(SummarizingCompactor::new(
                Arc::new(Summarizer { fails: false }),
                "m".into(),
            )),
        ),
        (
            "summarizing-failed",
            Arc::new(SummarizingCompactor::new(
                Arc::new(Summarizer { fails: true }),
                "m".into(),
            )),
        ),
    ];
    for (name, strategy) in strategies {
        let compacted = strategy
            .compact(messages, keep_last)
            .await
            .map_err(|error| format!("{name}: {error}"))?;
        let retained = retain_loaded_skills(messages, compacted);
        check_compacted(messages, &retained, keep_last)
            .map_err(|error| format!("{name}: {error}"))?;
        // A later turn compacts the already compacted history again.
        let again = strategy
            .compact(&retained, keep_last)
            .await
            .map_err(|error| format!("{name} again: {error}"))?;
        let again = retain_loaded_skills(&retained, again);
        check_compacted(&retained, &again, keep_last)
            .map_err(|error| format!("{name} again: {error}"))?;
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Every compaction strategy keeps a valid transcript valid.
    #[test]
    fn compaction_keeps_tool_pairs_whole_and_ordered(
        steps in prop::collection::vec(step(), 0..24),
        keep_last in 0usize..12,
    ) {
        let messages = transcript(&steps);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        if let Err(error) = runtime.block_on(compact_all(&messages, keep_last)) {
            return Err(TestCaseError::fail(error));
        }
    }

    /// `resume_safe_tail` on a log cut anywhere returns its longest valid
    /// prefix.
    #[test]
    fn resume_safe_tail_returns_the_longest_valid_prefix(
        steps in prop::collection::vec(step(), 0..24),
        cut in any::<prop::sample::Index>(),
    ) {
        let full = transcript(&steps);
        let cut = cut.index(full.len() + 1);
        let mut log: Vec<Message> = full[..cut].to_vec();
        let dropped = resume_safe_tail(&mut log);
        prop_assert_eq!(dropped, cut - log.len());
        let ids: Vec<_> = log.iter().map(|m| m.id).collect();
        let prefix: Vec<_> = full[..log.len()].iter().map(|m| m.id).collect();
        prop_assert_eq!(ids, prefix, "not a prefix of the log");
        if let Err(error) = validity(&log) {
            return Err(TestCaseError::fail(format!("tail is not valid: {error}")));
        }
        for longer in log.len() + 1..=cut {
            prop_assert!(
                validity(&full[..longer]).is_err(),
                "a longer prefix of {} messages is valid",
                longer
            );
        }
    }
}
