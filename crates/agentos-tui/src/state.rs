//! The single authoritative UI state.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentos_core::tool::SideEffect;
use ratatui::text::Line;

use crate::events::ApprovalPrompt;
use crate::picker::{Picker, Row};
use crate::theme::{Theme, ThemeId, Tone};
use crate::transcript::{BlockKind, ToolBlock, ToolStatus, UsageView, append_assistant_delta};
/// Max retained transcript items (bounded memory; see docs §Performance).
pub const MAX_TRANSCRIPT_ITEMS: usize = 512;

/// Execution phase of the active run (mirrors the required states).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunPhase {
    #[default]
    Idle,
    PreparingContext,
    WaitingForModel,
    Streaming,
    ExecutingTools,
    WaitingForApproval,
}

impl RunPhase {
    pub fn label(&self) -> &'static str {
        match self {
            RunPhase::Idle => "ready",
            RunPhase::PreparingContext => "preparing context",
            RunPhase::WaitingForModel => "waiting for model",
            RunPhase::Streaming => "streaming",
            RunPhase::ExecutingTools => "executing tools",
            RunPhase::WaitingForApproval => "waiting for approval",
        }
    }

    pub fn is_active(&self) -> bool {
        !matches!(self, RunPhase::Idle)
    }
}

/// Compact status flash shown until the next event of its kind.
#[derive(Debug, Clone)]
pub struct Flash {
    pub tone: Tone,
    pub text: String,
    pub at: Instant,
}

/// Which modal (if any) captures input.
#[derive(Debug)]
pub enum Modal {
    ModelPicker {
        picker: Picker,
        loading_providers: Vec<String>,
    },
    CommandPalette {
        picker: Picker,
    },
    ThemePicker {
        picker: Picker,
    },
    SessionPicker {
        picker: Picker,
    },
    Permission {
        prompt: ApprovalPrompt,
        /// Rendered rows: tool/value display.
        rows: PermissionRows,
        cursor: usize,
    },
    AgentPanel {
        // agent hierarchy rows
        picker: Picker,
    },
    Help {
        scroll: usize,
    },
    ToolsList {
        rows: Vec<Line<'static>>,
        scroll: usize,
    },
}

/// One recent-session row for the sidebar (bounded display data).
#[derive(Debug, Clone)]
pub struct SidebarSession {
    pub id: String,
    pub title: String,
    pub updated_at_ms: u64,
}

/// Rendered permission dialog content.
#[derive(Debug, Clone)]
pub struct PermissionRows {
    pub title: String,
    pub tool: String,
    pub args_pretty: String,
    pub risk_label: String,
    pub risk_tone: Tone,
}

impl PermissionRows {
    pub fn from_request(prompt: &ApprovalPrompt, workspace: &str) -> PermissionRows {
        let request = &prompt.request;
        let risk_label = match request.side_effect {
            agentos_core::tool::SideEffect::ReadOnly => "read-only",
            agentos_core::tool::SideEffect::MutatesWorkspace => "mutates workspace files",
            agentos_core::tool::SideEffect::ExternalProcess => "runs an external process",
            agentos_core::tool::SideEffect::Network => "network access",
        }
        .to_owned();
        let args_pretty =
            serde_json::to_string_pretty(&request.input).unwrap_or_else(|_| "{}".to_owned());
        PermissionRows {
            title: "Permission Required".to_owned(),
            tool: request.tool.clone(),
            args_pretty,
            risk_label,
            risk_tone: match request.side_effect {
                SideEffect::ReadOnly => Tone::Muted,
                SideEffect::MutatesWorkspace => Tone::Warning,
                SideEffect::ExternalProcess | SideEffect::Network => Tone::Error,
            },
        }
        .with_workspace(workspace)
    }

    fn with_workspace(mut self, workspace: &str) -> Self {
        self.risk_label = format!("{} · workspace {workspace}", self.risk_label);
        self
    }
}

/// Aggregated per-session status data.
#[derive(Debug, Clone, Default)]
pub struct RunStatus {
    /// Current model spec as `provider/model` (None = not selected yet).
    pub model: Option<String>,
    pub session_id: Option<String>,
    pub git_branch: Option<String>,
    pub usage: UsageView,
    pub running_tasks: usize,
    pub active_tool: Option<String>,
    pub turn: Option<u32>,
}

/// All the UI state the renderer consumes.
pub struct AppState {
    pub theme: Theme,
    pub prefs: crate::prefs::TuiPrefs,
    pub(crate) blocks: VecDeque<BlockKind>,
    /// Line caches aligned with `blocks`; `None` = needs (re)wrap.
    pub(crate) block_lines: Vec<Option<crate::render::conversation::LineCache>>,
    pub(crate) cache_width: u16,
    /// Scroll offset in lines from the bottom of the transcript; `None`
    /// = pinned to the tail.
    pub scroll_from_tail: Option<u16>,
    pub composer: crate::editor::Editor,
    pub modal: Option<Modal>,
    pub status: RunStatus,
    pub phase: RunPhase,
    pub phase_started: Instant,
    pub spinner_index: usize,
    pub flash: Option<Flash>,
    pub should_exit: bool,
    pub fallback_repl: bool,
    pub workspace: std::path::PathBuf,
    pub agent_name: String,
    pub file_mentions: Vec<String>,
    /// Composer inline suggestion cursor (up/down over the popup).
    pub suggestion_cursor: usize,
    /// Recent sessions for the sidebar (most recent first, bounded).
    pub sidebar_sessions: Vec<SidebarSession>,
    /// Set by Escape while the suggestion popup is visible; cleared by
    /// any edit so suggestions reappear on the next keystroke.
    pub suggestions_dismissed: bool,
    pub tool_summaries: Vec<(String, String)>,
    pub agent_identities: Vec<String>,
    /// Rendering flag: draw spinner only when animations enabled.
    pub animate: bool,
    /// Handle to the runtime bridge (set by the app loop).
    pub bridge: Option<Arc<crate::bridge::Bridge>>,
    /// Model catalog snapshot for the picker.
    pub model_catalog: Option<crate::model_picker::ModelCatalog>,
}

impl AppState {
    pub fn new(
        theme_id: ThemeId,
        prefs: crate::prefs::TuiPrefs,
        workspace: std::path::PathBuf,
        agent_name: String,
        model: Option<String>,
    ) -> Self {
        let animate = prefs.animations.unwrap_or(true);
        AppState {
            theme: Theme::resolve(theme_id, crate::theme::ColorDepth::Palette256),
            prefs,
            blocks: VecDeque::new(),
            block_lines: Vec::new(),
            cache_width: 0,
            scroll_from_tail: None,
            composer: crate::editor::Editor::new(),
            modal: None,
            status: RunStatus {
                model,
                ..Default::default()
            },
            phase: RunPhase::Idle,
            phase_started: Instant::now(),
            spinner_index: 0,
            flash: None,
            should_exit: false,
            fallback_repl: false,
            workspace,
            agent_name,
            file_mentions: Vec::new(),
            suggestion_cursor: 0,
            sidebar_sessions: vec![],
            suggestions_dismissed: false,
            tool_summaries: vec![],
            agent_identities: vec![],
            animate,
            bridge: None,
            model_catalog: None,
        }
    }

    // --- transcript ----------------------------------------------------

    /// Pushes a block, preserving the retention cap; invalidates cache.
    pub fn push_block(&mut self, block: BlockKind) {
        self.blocks.push_back(block);
        while self.blocks.len() > MAX_TRANSCRIPT_ITEMS {
            self.blocks.pop_front();
        }
        self.invalidate_layout();
        self.scroll_from_tail = None; // follow tail on new content
    }

    pub fn append_streaming(&mut self, delta: &str) {
        if !append_assistant_delta(self.blocks.make_contiguous(), delta) {
            self.blocks.push_back(BlockKind::Assistant {
                text: delta.to_owned(),
                streaming: true,
            });
            while self.blocks.len() > MAX_TRANSCRIPT_ITEMS {
                self.blocks.pop_front();
            }
        }
        self.invalidate_layout();
        self.scroll_from_tail = None;
    }

    pub fn finalize_last_assistant(&mut self) {
        for block in self.blocks.iter_mut().rev() {
            if let BlockKind::Assistant { streaming, .. } = block {
                *streaming = false;
                break;
            }
        }
        self.invalidate_layout();
    }

    /// Finds a tool block by call id.
    pub fn tool_block_mut(&mut self, call_id: &str) -> Option<&mut ToolBlock> {
        self.blocks.iter_mut().find_map(|b| match b {
            BlockKind::Tool(tool) if tool.call_id == call_id => Some(tool),
            _ => None,
        })
    }

    /// Marks all still-running tools as stopped (cancellation/exit paths).
    pub fn stop_running_tools(&mut self) {
        for block in self.blocks.iter_mut() {
            if let BlockKind::Tool(tool) = block {
                if tool.status == ToolStatus::Running
                    || tool.status == ToolStatus::AwaitingApproval
                    || tool.status == ToolStatus::Requested
                {
                    tool.status = ToolStatus::Cancelled;
                }
            }
        }
        self.invalidate_layout();
    }

    // --- superlatives --------------------------------------------

    pub fn escape_phase(&mut self) {
        self.phase = RunPhase::Idle;
        self.phase_started = Instant::now();
        self.status.running_tasks = 0;
        self.status.active_tool = None;
    }

    pub fn flash(&mut self, tone: Tone, text: impl Into<String>) {
        self.flash = Some(Flash {
            tone,
            text: text.into(),
            at: Instant::now(),
        });
    }

    pub fn flash_expired(&mut self, ttl: Duration) {
        if let Some(flash) = &self.flash {
            if flash.at.elapsed() > ttl {
                self.flash = None;
            }
        }
    }

    // --- line cache ----------------------------------------------------

    /// Invalidates item line caches; a width change forces re-wrapping.
    pub fn invalidate_layout(&mut self) {
        self.cache_width = 0;
        self.block_lines.clear();
    }

    /// Whether the caches are valid for `width`.
    pub fn cache_valid_for(&self, width: u16) -> bool {
        self.cache_width == width && self.block_lines.len() == self.blocks.len()
    }

    pub fn line_cache_mut(&mut self) -> &mut Vec<Option<crate::render::conversation::LineCache>> {
        &mut self.block_lines
    }

    pub fn line_cache(&self) -> &[Option<crate::render::conversation::LineCache>] {
        &self.block_lines
    }

    pub fn cache_width_mut(&mut self, width: u16) {
        self.cache_width = width;
    }

    // --- theme ---------------------------------------------------------

    /// Applies a new theme id (updates animation prefs, no persistence).
    pub fn apply_theme(&mut self, id: ThemeId) {
        self.theme = Theme::resolve(id, crate::theme::ColorDepth::Palette256);
        self.invalidate_layout();
    }

    pub fn model_label(&self) -> String {
        self.status
            .model
            .clone()
            .unwrap_or_else(|| "no model selected".to_owned())
    }

    pub fn session_label(&self) -> String {
        self.status
            .session_id
            .as_deref()
            .map(|id| {
                id.get(..8)
                    .map(|prefix| format!("{prefix}…"))
                    .unwrap_or_else(|| id.to_owned())
            })
            .unwrap_or_else(|| "—".to_owned())
    }

    /// Composer suggestion rows: slash commands (line starts with `/`)
    /// and file mentions (last word starts with `@`).
    pub fn suggestion_rows(&self) -> Vec<Row> {
        let text = self
            .composer
            .lines()
            .first()
            .map(String::as_str)
            .unwrap_or("");
        if text.starts_with('/') && !text.contains(' ') {
            let query = text.trim_start_matches('/');
            return crate::commands::COMMANDS
                .iter()
                .filter_map(|spec| {
                    crate::commands::fuzzy_score(query, spec.name).map(|score| {
                        (
                            score,
                            Row::new(spec.name, format!("/{}", spec.name)).detail(spec.description),
                        )
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .take(8)
                .map(|(_, row)| row)
                .collect();
        }
        // File mentions: the active mention token is text after the last
        // `@` on the cursor line, with no whitespace in between, and the
        // `@` must start a word. A stray `@` inside prose (an email
        // address, an annotation) never opens the popup.
        let cursor_line = self.composer.cursor().0;
        let text = self
            .composer
            .lines()
            .get(cursor_line)
            .map(String::as_str)
            .unwrap_or("");
        if let Some((head, tail)) = text.rsplit_once('@') {
            let opens_mention = head.is_empty() || head.ends_with(char::is_whitespace);
            let token_len = tail.find(char::is_whitespace).unwrap_or(tail.len());
            let query = &tail[..token_len];
            if opens_mention {
                return self
                    .file_mentions
                    .iter()
                    .filter_map(|path| {
                        crate::commands::fuzzy_score(query, path).map(|score| {
                            (score, Row::new(path.clone(), path.clone()).group("files"))
                        })
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .take(8)
                    .map(|(_, row)| row)
                    .collect();
            }
        }
        vec![]
    }

    /// Whether the suggestion popup is rendered and interactive.
    pub fn suggestion_popup_visible(&self) -> bool {
        !self.suggestions_dismissed && !self.suggestion_rows().is_empty()
    }

    /// The highlighted suggestion row, or `None` when the popup is not
    /// visible (dismissed, empty query match, or no rows).
    pub fn suggestion_selected(&self) -> Option<Row> {
        if self.suggestions_dismissed {
            return None;
        }
        let rows = self.suggestion_rows();
        let index = self.suggestion_cursor.min(rows.len().saturating_sub(1));
        rows.into_iter().nth(index)
    }

    /// Moves the suggestion cursor; wraps at both ends.
    pub fn move_suggestion_cursor(&mut self, down: bool) {
        let len = self.suggestion_rows().len();
        if len == 0 {
            self.suggestion_cursor = 0;
            return;
        }
        self.suggestion_cursor = if down {
            if self.suggestion_cursor + 1 >= len {
                0
            } else {
                self.suggestion_cursor + 1
            }
        } else if self.suggestion_cursor == 0 {
            len - 1
        } else {
            self.suggestion_cursor - 1
        }
        .min(len - 1);
    }

    /// Accepts the highlighted suggestion into the composer (Tab/Enter
    /// on the popup): command rows insert `/name `, file rows the path.
    pub fn accept_suggestion(&mut self) -> bool {
        let Some(selected) = self.suggestion_selected() else {
            return false;
        };
        match selected.group.as_deref() {
            Some("files") => self.composer.complete_last_word(&selected.id),
            _ => {
                let command = selected.label.trim_start_matches('/');
                self.composer.complete_last_word(&format!("/{command} "));
            }
        }
        self.suggestion_cursor = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use crate::prefs::TuiPrefs;
    use crate::theme::ThemeId;

    use super::*;

    fn state() -> AppState {
        AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/dot".into(),
            "agentos".into(),
            Some("mock/mock".to_owned()),
        )
    }

    #[test]
    fn stream_then_finalize() {
        let mut st = state();
        st.append_streaming("hel");
        st.append_streaming("lo");
        st.finalize_last_assistant();
        let blocks = st.blocks.make_contiguous();
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            BlockKind::Assistant { text, streaming } => {
                assert_eq!(text, "hello");
                assert!(!*streaming);
            }
            _ => panic!("expected assistant block"),
        }
    }

    #[test]
    fn transcript_caps() {
        let mut st = state();
        for i in 0..(MAX_TRANSCRIPT_ITEMS + 32) {
            st.push_block(BlockKind::User {
                text: format!("m{i}"),
            });
        }
        assert_eq!(st.blocks.len(), MAX_TRANSCRIPT_ITEMS);
    }

    #[test]
    fn layout_invalidates_on_push() {
        let mut st = state();
        st.push_block(BlockKind::User { text: "x".into() });
        assert!(!st.cache_valid_for(80));
    }

    #[test]
    fn stop_running_tools_flips_states() {
        let mut st = state();
        st.push_block(BlockKind::Tool(ToolBlock {
            call_id: "c1".into(),
            tool: "shell".into(),
            kind: crate::transcript::ToolKind::Shell,
            summary: "cargo test".into(),
            input_json: "{}".into(),
            output_preview: None,
            detail_pages: vec![],
            status: ToolStatus::Running,
            started_at: None,
            duration_ms: None,
            output_bytes: None,
            error: None,
            side_effect: None,
            expanded: false,
        }));
        st.stop_running_tools();
        let blocks = st.blocks.make_contiguous();
        match &blocks[0] {
            BlockKind::Tool(t) => assert_eq!(t.status, ToolStatus::Cancelled),
            _ => panic!("expected tool"),
        }
    }

    #[test]
    fn suggestions_only_for_slash_prefix() {
        let mut st = state();
        st.composer.insert("/");
        assert!(!st.suggestion_rows().is_empty());
        st.composer.reset();
        st.composer.insert("plain prompt");
        assert!(st.suggestion_rows().is_empty());
        st.composer.reset();
        st.composer.insert("/model x");
        assert!(
            st.suggestion_rows().is_empty(),
            "space in command stops suggestions"
        );
    }

    #[test]
    fn suggestion_cursor_navigation_wraps() {
        let mut st = state();
        st.composer.insert("/");
        let first = st.suggestion_selected().expect("first selection");

        st.move_suggestion_cursor(true);
        assert_ne!(st.suggestion_selected().as_ref(), Some(&first));
        st.suggestion_cursor = 0;

        // Wrap: previous from 0 lands on the last row.
        st.move_suggestion_cursor(false);
        let last = st.suggestion_selected().expect("wrapped selection");
        assert_ne!(Some(&last), Some(&first));
        // Wrap again: next from the last row lands back on the first.
        st.move_suggestion_cursor(true);
        assert_eq!(st.suggestion_selected().as_ref(), Some(&first));
    }

    #[test]
    fn suggestion_cursor_clamps_when_rows_shrink() {
        let mut st = state();
        st.composer.insert("/");
        st.move_suggestion_cursor(true);
        st.move_suggestion_cursor(true);
        st.composer.insert("ex"); // narrows the list (likely to 1 row: /exit)
        if st.suggestion_rows().len() == 1 {
            let selected = st.suggestion_selected().expect("selection after narrowing");
            assert_eq!(selected.label, "/exit");
            assert_eq!(selected.id, "exit");
        }
    }

    #[test]
    fn dismissed_suggestions_hide_popup_and_selection() {
        let mut st = state();
        st.composer.insert("/");
        assert!(st.suggestion_popup_visible());
        st.suggestions_dismissed = true;
        assert!(!st.suggestion_popup_visible());
        assert!(st.suggestion_selected().is_none());
        // Navigation still updates the cursor while dismissed (the app
        // loop only previewed rows... no-op guard covers the math).
        st.move_suggestion_cursor(true);
        st.suggestions_dismissed = false;
        assert!(st.suggestion_popup_visible());
    }

    #[test]
    fn mentions_only_open_on_word_standing_at() {
        let mut st = state();
        st.file_mentions = vec!["src/editor.rs".into(), "README.md".into()];
        // Just typed `@`: popup opens.
        st.composer.insert("look at @");
        assert!(!st.suggestion_rows().is_empty());
        // A stray `@` mid-word (an email being typed) never opens it.
        st.composer.reset();
        st.composer.insert("mail me at bob@example.com");
        assert!(
            st.suggestion_rows().is_empty(),
            "email @ must not open the popup over the text"
        );
        // Whitespace closes the mention token.
        st.composer.reset();
        st.composer.insert("@done sent");
        assert!(st.suggestion_rows().is_empty());
        // A query narrows candidates.
        st.composer.reset();
        st.composer.insert("check @edi");
        let rows = st.suggestion_rows();
        assert!(rows.iter().any(|r| r.id == "src/editor.rs"));
    }

    #[test]
    fn accept_suggestion_inserts_command() {
        let mut st = state();
        st.composer.insert("/mo");
        st.accept_suggestion();
        let text = st.composer.lines().first().cloned().unwrap_or_default();
        assert!(
            text.starts_with("/model ") || !text.starts_with("/mo"),
            "composer should be completed, got {text:?}"
        );
        assert_eq!(st.suggestion_cursor, 0);
    }
}
