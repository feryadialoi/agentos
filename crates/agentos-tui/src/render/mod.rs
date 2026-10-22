//! Region renderers composing the AgentOS TUI.

pub mod composer;
pub mod conversation;
pub mod header;
pub mod modals;
pub mod status;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};

use crate::state::AppState;

/// Computes region rectangles for the current terminal size (responsive).
#[derive(Debug, Clone, Copy)]
pub struct Regions {
    pub header: Rect,
    pub conversation: Rect,
    pub composer: Rect,
    pub status_bar: Option<Rect>,
}

pub fn layout(area: ratatui::layout::Rect, state: &AppState) -> Regions {
    let area = Rect::new(area.x, area.y, area.width.max(1), area.height.max(1));
    let width = area.width;
    let height = area.height;

    let show_status = state.prefs.show_status_bar.unwrap_or(true);
    let header_height = if width >= 100 { 2 } else { 1 };
    let status_height = u16::from(show_status && height >= 6);

    let composer_lines = composer::needed_height(state, width, height);

    let vertical = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Min(1),
        Constraint::Length(composer_lines.max(3)),
        Constraint::Length(status_height),
    ]);
    let [header, conversation, composer, status] = vertical.areas(area);
    Regions {
        header,
        conversation,
        composer,
        status_bar: (status_height > 0).then_some(status),
    }
}

/// Top-level render entry.
pub fn render(frame: &mut Frame, state: &mut AppState) {
    let regions = layout(frame.area(), state);
    header::render(frame, regions.header, state);
    conversation::render_viewport(frame, regions.conversation, state);
    composer::render(frame, regions.composer, state);

    if let (Some(status_area), Some(true)) = (regions.status_bar, state.prefs.show_status_bar) {
        status::render(frame, status_area, state);
    }
    if let Some(modal) = state.modal.as_ref() {
        modals::render_overlay(frame, modal, state);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::prefs::TuiPrefs;
    use crate::state::Modal;
    use crate::theme::ThemeId;
    use crate::transcript::{BlockKind, ToolBlock, ToolKind, ToolStatus};

    fn screen_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn layout_regions_never_panic_on_tiny_terminal() {
        let mut state = AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp".into(),
            "agentos".into(),
            None,
        );
        for (w, h) in [(10, 3), (30, 6), (40, 8), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|frame| render(frame, &mut state)).unwrap();
        }
    }

    #[test]
    fn brand_and_status_bar_render() {
        let mut state = AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            Some("mock/dev".to_owned()),
        );
        state.status.git_branch = Some("main".to_owned());
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal.draw(|frame| render(frame, &mut state)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("AGENTOS"));
        assert!(text.contains("mock/dev"));
        assert!(text.contains("main"));
        assert!(text.contains("prompt"));
    }

    #[test]
    fn transcript_renders_messages_and_tools() {
        let mut state = AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            None,
        );
        state.push_block(BlockKind::User {
            text: "inspect the runtime".into(),
        });
        state.push_block(BlockKind::Assistant {
            text: "Here is the plan:\n\n- read files\n- run tests".into(),
            streaming: false,
        });
        state.push_block(BlockKind::Tool(ToolBlock {
            call_id: "call_0".into(),
            tool: "shell".into(),
            kind: ToolKind::Shell,
            summary: "cargo test --workspace".into(),
            input_json: "{}".into(),
            output_preview: None,
            detail_pages: vec![],
            status: ToolStatus::Succeeded,
            duration_ms: Some(1400),
            output_bytes: Some(256),
            error: None,
            side_effect: None,
            expanded: false,
        }));
        let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
        terminal.draw(|frame| render(frame, &mut state)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("› you"));
        assert!(text.contains("inspect the runtime"));
        assert!(text.contains("cargo test --workspace"));
        assert!(text.contains("✓"));
        assert!(text.contains("1400ms"));
        assert!(text.contains("• read files") || text.contains("read files"));
    }

    #[test]
    fn permission_modal_overlays_terminal() {
        let mut state = AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            None,
        );
        let request = agentos_core::permission::PermissionRequest {
            tool: "shell".into(),
            input: serde_json::json!({"command": "cargo test --workspace"}),
            side_effect: agentos_core::tool::SideEffect::ExternalProcess,
        };
        let (reply, _rx) = tokio::sync::oneshot::channel();
        state.modal = Some(Modal::Permission {
            prompt: crate::events::ApprovalPrompt {
                id: 1,
                request,
                reply,
            },
            rows: crate::state::PermissionRows {
                title: "Permission Required".into(),
                tool: "shell".into(),
                args_pretty: "{\n  \"command\": \"cargo test --workspace\"\n}".into(),
                risk_label: "runs an external process".into(),
                risk_tone: crate::theme::Tone::Error,
            },
            cursor: 0,
        });
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render(frame, &mut state)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Permission Required"));
        assert!(text.contains("Tool:"));
        assert!(text.contains("Allow once"));
        assert!(text.contains("Allow for session"));
        assert!(text.contains("Deny"));
    }
}
