//! Transcript data model: the typed items of a conversation.
//!
//! This is presentation-oriented state derived from runtime events — the
//! source of truth for conversation history stays in the session store.

use agentos_core::tool::SideEffect;

/// Tool visual family, derived from tool name for icon + styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Read,
    Search,
    Write,
    Shell,
    Git,
    Model,
    Other,
}

impl ToolKind {
    pub fn from_name(name: &str) -> ToolKind {
        match name {
            "read_file" | "load_skill" => ToolKind::Read,
            "list_files" | "grep" | "glob" => ToolKind::Search,
            "write_file" | "edit_file" => ToolKind::Write,
            "shell" => ToolKind::Shell,
            "git_status" | "git_diff" | "git_commit" => ToolKind::Git,
            "delegate" | "delegate_status" | "send_message" | "read_inbox" => ToolKind::Model,
            _ => ToolKind::Other,
        }
    }

    /// Present-tense verb for the activity line.
    pub fn verb(&self) -> &'static str {
        match self {
            ToolKind::Read => "Read",
            ToolKind::Search => "Search",
            ToolKind::Write => "Edit",
            ToolKind::Shell => "Run",
            ToolKind::Git => "Git",
            ToolKind::Model => "Agent",
            ToolKind::Other => "Tool",
        }
    }

    /// Short glyph (redundant with color for accessibility).
    pub fn glyph(&self) -> &'static str {
        match self {
            ToolKind::Read => "▤",
            ToolKind::Search => "⌕",
            ToolKind::Write => "✎",
            ToolKind::Shell => "$",
            ToolKind::Git => "⑂",
            ToolKind::Model => "◈",
            ToolKind::Other => "◇",
        }
    }
}

/// Lifecycle of one tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    /// Requested but not (yet) executing; includes approved-but-pending.
    Requested,
    AwaitingApproval,
    Denied,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl ToolStatus {
    pub fn glyph(&self) -> &'static str {
        match self {
            ToolStatus::Requested => "◌",
            ToolStatus::AwaitingApproval => "?",
            ToolStatus::Denied => "⊘",
            ToolStatus::Running => "◌",
            ToolStatus::Succeeded => "✓",
            ToolStatus::Failed => "✗",
            ToolStatus::Cancelled => "⊘",
        }
    }

    /// Which tone this status paints with.
    pub fn tone(&self) -> crate::theme::Tone {
        use crate::theme::Tone;
        match self {
            ToolStatus::Requested | ToolStatus::Running => Tone::Info,
            ToolStatus::AwaitingApproval => Tone::Warning,
            ToolStatus::Denied | ToolStatus::Cancelled => Tone::Muted,
            ToolStatus::Succeeded => Tone::Success,
            ToolStatus::Failed => Tone::Error,
        }
    }
}

/// One transcript item.
#[derive(Debug, Clone, PartialEq)]
pub enum BlockKind {
    User {
        text: String,
    },
    /// Markdown payload; `streaming` toggles the live indicator.
    Assistant {
        text: String,
        streaming: bool,
    },
    Tool(ToolBlock),
    /// System notices: info / warning / error.
    Notice {
        tone: crate::theme::Tone,
        text: String,
    },
    /// Run terminal summary (usage tokens come from the runtime; shown
    /// only when the runtime actually reported them).
    RunResult {
        outcome: RunOutcome,
        usage: Option<UsageView>,
        turns: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Completed,
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsageView {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl UsageView {
    pub fn label(&self) -> String {
        format!("{} ↓ ↑ {} tok", self.input_tokens, self.output_tokens)
    }

    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolBlock {
    pub call_id: String,
    pub tool: String,
    pub kind: ToolKind,
    pub summary: String,
    /// Full input JSON (collapsible detail).
    pub input_json: String,
    /// Collapsed output preview (bounded); full detail pages live in
    /// `details_pages`.
    pub output_preview: Option<String>,
    /// Bounded log for a shell/agent tool (capped pages).
    pub detail_pages: Vec<String>,
    pub status: ToolStatus,
    /// When the call was requested; the source for a running block's
    /// elapsed label (`duration_ms` on completion remains authoritative).
    pub started_at: Option<std::time::Instant>,
    pub duration_ms: Option<u64>,
    pub output_bytes: Option<usize>,
    pub error: Option<String>,
    pub side_effect: Option<SideEffect>,
    pub expanded: bool,
}

impl ToolBlock {
    /// Extracts a succinct summary from raw tool input JSON.
    pub fn summarize(tool: &str, input: &serde_json::Value) -> String {
        match tool {
            "read_file" => input
                .get("path")
                .and_then(as_str)
                .unwrap_or("file")
                .to_owned(),
            "list_files" => input
                .get("path")
                .and_then(as_str)
                .unwrap_or("workspace")
                .to_owned(),
            "grep" => format!(
                "{} {}",
                input.get("pattern").and_then(as_str).unwrap_or("?"),
                input
                    .get("path")
                    .and_then(as_str)
                    .map(|p| format!("in {p}"))
                    .unwrap_or_default()
            ),
            "glob" => input
                .get("pattern")
                .and_then(as_str)
                .unwrap_or("?")
                .to_owned(),
            "write_file" => input
                .get("path")
                .and_then(as_str)
                .unwrap_or("file")
                .to_owned(),
            "edit_file" => input
                .get("path")
                .and_then(as_str)
                .unwrap_or("file")
                .to_owned(),
            "shell" => input
                .get("command")
                .and_then(as_str)
                .unwrap_or("(command)")
                .to_owned(),
            "git_status" | "git_diff" => input
                .get("mode")
                .and_then(as_str)
                .unwrap_or("working tree")
                .to_owned(),
            "git_commit" => input
                .get("message")
                .and_then(as_str)
                .unwrap_or("")
                .to_owned(),
            "delegate" => format!(
                "→ {} {}",
                input.get("agent").and_then(as_str).unwrap_or("?"),
                input
                    .get("task")
                    .and_then(as_str)
                    .map(|t| short(t, 48))
                    .unwrap_or_default()
            ),
            _ => short(&input.to_string(), 80),
        }
    }
}

fn as_str(value: &serde_json::Value) -> Option<&str> {
    value.as_str()
}

fn short(s: &str, max_chars: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max_chars {
        s
    } else {
        let cut: String = s.chars().take(max_chars).collect();
        format!("{cut}…")
    }
}

/// Appends text to the last streaming assistant block, creating one when
/// the tail is not a streaming assistant. Returns `true` when appended.
pub fn append_assistant_delta(blocks: &mut [BlockKind], delta: &str) -> bool {
    let len = blocks.len();
    let last = len.checked_sub(1).map(|i| &mut blocks[i]);
    match last {
        Some(BlockKind::Assistant {
            text,
            streaming: true,
        }) => {
            *text = format!("{text}{delta}");
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Tone;

    #[test]
    fn summarizes_tool_inputs() {
        let input = serde_json::json!({"command": "cargo test --workspace"});
        assert_eq!(
            ToolBlock::summarize("shell", &input),
            "cargo test --workspace"
        );
        let input = serde_json::json!({"pattern": "fn main", "path": "crates"});
        assert_eq!(ToolBlock::summarize("grep", &input), "fn main in crates");
        let input = serde_json::json!({"agent": "explorer", "task": "find the event bus"});
        assert_eq!(
            ToolBlock::summarize("delegate", &input),
            "→ explorer find the event bus"
        );
        let input = serde_json::json!({"path": "src/runtime.rs"});
        assert_eq!(ToolBlock::summarize("read_file", &input), "src/runtime.rs");
    }

    #[test]
    fn streams_maintain_single_block() {
        let mut blocks: Vec<BlockKind> = vec![];
        assert!(!append_assistant_delta(&mut blocks, "a"));
        blocks.push(BlockKind::Assistant {
            text: String::new(),
            streaming: true,
        });
        assert!(append_assistant_delta(&mut blocks, "hello"));
        assert!(append_assistant_delta(&mut blocks, " world"));
        match &blocks.last().expect("assistant pushed") {
            BlockKind::Assistant { text, .. } => assert_eq!(text, "hello world"),
            _ => panic!("expected assistant"),
        }
    }

    #[test]
    fn tool_kinds_map() {
        assert_eq!(ToolKind::from_name("read_file"), ToolKind::Read);
        assert_eq!(ToolKind::from_name("mcp_web_fetch"), ToolKind::Other);
        assert_eq!(ToolKind::from_name("delegate"), ToolKind::Model);
    }

    #[test]
    fn usage_labels() {
        let usage = UsageView {
            input_tokens: 1200,
            output_tokens: 34,
        };
        assert!(usage.label().contains("1200"));
        assert_eq!(usage.total(), 1234);
        let notice = Tone::Error;
        assert_eq!(notice, Tone::Error);
    }
}
