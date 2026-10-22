//! Region renderers composing the AgentOS TUI.

pub mod composer;
pub mod conversation;
pub mod header;
pub mod modals;
pub mod sidebar;
pub mod status;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::Block;

use crate::state::AppState;

/// Maximum readable conversation width (spec: ~100-110 columns).
pub const MAX_CONVERSATION_WIDTH: u16 = 105;
/// Sidebar width at wide terminals (spec: 24-28 columns).
pub const SIDEBAR_WIDTH: u16 = 28;

/// Computes region rectangles for the current terminal size (responsive).
#[derive(Debug, Clone, Copy)]
pub struct Regions {
    pub header: Rect,
    pub conversation: Rect,
    pub composer: Rect,
    pub status_bar: Option<Rect>,
    /// Session/agent sidebar; `None` below 140 columns or when disabled.
    pub sidebar: Option<Rect>,
}

/// Whether the sidebar is visible and its rectangle.
fn sidebar_area(width: u16, height: u16, state: &AppState) -> Option<Rect> {
    let enabled = match state.prefs.show_sidebar {
        Some(false) => false,
        Some(true) => true,
        None => width >= 140,
    };
    if enabled && width >= SIDEBAR_WIDTH + 12 && height >= 6 {
        Some(Rect::new(0, 0, SIDEBAR_WIDTH, height))
    } else {
        None
    }
}

/// Centers a narrower column inside `area` (readable-width cap).
pub fn centered_column(area: Rect, width: u16) -> Rect {
    let width = width.min(area.width);
    let x = area.x + (area.width - width) / 2;
    Rect::new(x, area.y, width.max(1), area.height)
}

pub fn layout(area: ratatui::layout::Rect, state: &AppState) -> Regions {
    let area = Rect::new(area.x, area.y, area.width.max(1), area.height.max(1));
    let width = area.width;
    let height = area.height;
    let sidebar = sidebar_area(width, height, state);

    // Vertical band to the right of the sidebar.
    let (band_x, band_width) = match sidebar {
        Some(sb) => (sb.width, width - sb.width),
        None => (0, width),
    };
    let band = Rect::new(area.x + band_x, area.y, band_width, height);

    let show_status = state.prefs.show_status_bar.unwrap_or(true);
    let header_height = if band_width >= 100 { 2 } else { 1 };
    let status_height = u16::from(show_status && height >= 6);

    let composer_lines = composer::needed_height(state, band_width, height);

    let vertical = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Min(1),
        Constraint::Length(composer_lines.max(3)),
        Constraint::Length(status_height),
    ]);
    let [header, conversation, composer, status] = vertical.areas(band);

    Regions {
        header,
        conversation: centered_column(conversation, MAX_CONVERSATION_WIDTH),
        // Both share the same readable column, so the composer aligns
        // with the conversation's left and right edges instead of
        // stretching edge-to-edge under a centered transcript.
        composer: centered_column(composer, MAX_CONVERSATION_WIDTH),
        status_bar: (status_height > 0).then_some(status),
        sidebar: sidebar.map(|sb| {
            Rect::new(
                area.x,
                area.y + header_height,
                sb.width,
                height - header_height,
            )
        }),
    }
}

/// A composer-width popup rectangle just above the composer box, or a
/// zero-height rect when there are no suggestions.
fn suggestion_popup_area(regions: Regions, state: &AppState) -> Rect {
    let height = composer::popup_height(state);
    if height == 0 || regions.composer.y < height {
        return Rect::ZERO;
    }
    let width = regions.composer.width.min(60);
    let x = regions.composer.x;
    Rect::new(x, regions.composer.y - height, width, height)
}

/// Top-level render entry.
pub fn render(frame: &mut Frame, state: &mut AppState) {
    let regions = layout(frame.area(), state);

    // Paint the themed base background across the whole screen first.
    frame.render_widget(
        Block::default().style(ratatui::style::Style::new().bg(state.theme.tokens.background)),
        frame.area(),
    );

    if let Some(sb) = regions.sidebar {
        sidebar::render(frame, sb, state);
    }
    header::render(frame, regions.header, state);
    conversation::render_viewport(frame, regions.conversation, state);
    // Suggestion popup floats above the composer, over the conversation
    // band (clamped to the conversation top when space is short).
    let popup = suggestion_popup_area(regions, state);
    composer::render(frame, regions.composer, popup, state);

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
    use crate::picker::Picker;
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
        assert!(text.contains("AgentOS"));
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
            started_at: None,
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
    fn suggestion_popup_floats_above_composer_without_covering_text() {
        // Regression: the popup used to Clear and paint over the first
        // composer lines ("mid-typing text gone").
        let mut state = AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            None,
        );
        state.composer.insert("/mo");
        assert!(state.suggestion_popup_visible(), "popup must be active");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| render(frame, &mut state)).unwrap();
        let buffer = terminal.backend().buffer();
        let regions = layout(ratatui::layout::Rect::new(0, 0, 80, 24), &state);
        // The typed text is still visible (no Clear over the text rows).
        let text = screen_text(&terminal);
        assert!(text.contains("/mo"), "typed text must remain visible");
        // Popup rows render strictly above the composer box.
        let popup_top = (0..regions.composer.y)
            .filter(|&y| (0..80).any(|x| buffer[(x, y)].symbol().contains('/')))
            .max();
        assert!(
            popup_top.is_some(),
            "suggestion rows must render above the composer"
        );
    }

    #[test]
    fn composer_height_is_stable_while_suggestions_come_and_go() {
        let mut state = AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            None,
        );
        let empty = composer::needed_height(&state, 80, 24);
        state.composer.insert("/m"); // opens the popup
        let with_popup = composer::needed_height(&state, 80, 24);
        assert_eq!(empty, with_popup, "popup must not change composer height");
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

    #[test]
    fn command_palette_snapshot() {
        let mut state = AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            Some("mock/dev".to_owned()),
        );
        state.modal = Some(Modal::CommandPalette {
            picker: Picker::new(
                crate::commands::COMMANDS
                    .iter()
                    .map(|spec| {
                        crate::picker::Row::new(format!("cmd:{}", spec.name), spec.full_display())
                            .group("commands")
                            .detail(spec.description)
                    })
                    .collect(),
            ),
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| render(frame, &mut state)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Commands"));
        assert!(text.contains("/model"));
        assert!(text.contains("search:"));
        println!("{text}");
    }

    #[test]
    fn permission_dialog_cursor_on_deny_snapshot() {
        let mut state = AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            None,
        );
        let prompt = crate::events::ApprovalPrompt {
            id: 1,
            request: agentos_core::permission::PermissionRequest {
                tool: "shell".into(),
                input: serde_json::json!({"command": "rm -rf ./target/shell/snapshot"}),
                side_effect: agentos_core::tool::SideEffect::ExternalProcess,
            },
            reply: tokio::sync::oneshot::channel().0,
        };
        state.modal = Some(Modal::Permission {
            prompt,
            rows: crate::state::PermissionRows::from_request(
                &crate::events::ApprovalPrompt {
                    id: 1,
                    request: agentos_core::permission::PermissionRequest {
                        tool: "shell".into(),
                        input: serde_json::json!({"command": "rm -rf ./target/shell/snapshot"}),
                        side_effect: agentos_core::tool::SideEffect::ExternalProcess,
                    },
                    reply: tokio::sync::oneshot::channel().0,
                },
                "/tmp/ws",
            ),
            cursor: 2,
        });
        state.phase = crate::state::RunPhase::WaitingForApproval;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| render(frame, &mut state)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("waiting for approval"));
        println!("{text}");
    }

    #[test]
    fn session_picker_loading_and_filled_snapshot() {
        let mut state = AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            Some("mock/dev".to_owned()),
        );
        let mut picker = Picker::new(vec![crate::picker::Row::new(
            "loading",
            "loading sessions…",
        )]);
        picker.set_rows(vec![
            crate::picker::Row::new("session:11111111-aaaa", "fix the parser")
                .group("sessions")
                .detail("4 msg(s) · 2h ago"),
            crate::picker::Row::new("session:22222222-bbbb", "wire the bridge")
                .group("sessions")
                .detail("9 msg(s) · yesterday"),
        ]);
        state.modal = Some(Modal::SessionPicker { picker });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| render(frame, &mut state)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Sessions"));
        assert!(text.contains("sessions"));
        assert!(text.contains("fix the parser"));
        assert!(text.contains("4 msg(s) · 2h ago"));
        println!("{text}");
    }
}
