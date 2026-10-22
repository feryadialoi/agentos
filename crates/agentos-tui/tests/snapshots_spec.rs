//! Spec conformance snapshots: the three mandated sizes (80x24,
//! 120x35, 160x45). Run with `--nocapture` to eyeball the render.
#![cfg(test)]

use agentos_tui::prefs::TuiPrefs;
use agentos_tui::state::{AppState, SidebarSession};
use agentos_tui::theme::{ColorDepth, Theme, ThemeId};
use agentos_tui::transcript::{BlockKind, ToolBlock, ToolKind, ToolStatus, UsageView};

fn build_state() -> AppState {
    let mut state = AppState::new(
        ThemeId::AgentosDark,
        TuiPrefs::default().with_defaults(),
        "/Users/feryadi/Project/agentos".into(),
        "agentos".into(),
        Some("openai/gpt-5".to_owned()),
    );
    state.theme = Theme::resolve(ThemeId::AgentosDark, ColorDepth::TrueColor);
    state.status.git_branch = Some("main".to_owned());
    state.status.usage = UsageView {
        input_tokens: 12_400,
        output_tokens: 3_100,
    };
    state.sidebar_sessions.push(SidebarSession {
        id: "11111111-2222-3333-4444-555555555555".into(),
        title: "JWT revocation analysis".into(),
        updated_at_ms: 10_000,
    });
    state.sidebar_sessions.push(SidebarSession {
        id: "99999999-9999-9999-9999-999999999999".into(),
        title: "Fix clippy warnings".into(),
        updated_at_ms: 1000 * 60 * 130,
    });
    state.agent_identities = vec!["code-researcher".into(), "test-runner".into()];
    state.tool_summaries = vec![
        ("read".into(), "Read a file".into()),
        ("search".into(), "Search".into()),
        ("git".into(), "Git".into()),
    ];
    state.push_block(BlockKind::User {
        text: "Find the JWT validation implementation and explain how revocation works.".into(),
    });
    state.push_block(BlockKind::Tool(ToolBlock {
        call_id: "call_1".into(),
        tool: "grep".into(),
        kind: ToolKind::Search,
        summary: "Searched 24 files for \"jwt validation\"".into(),
        input_json: "{}".into(),
        output_preview: None,
        detail_pages: vec![],
        status: ToolStatus::Succeeded,
        started_at: None,
        duration_ms: Some(820),
        output_bytes: Some(512),
        error: None,
        side_effect: None,
        expanded: false,
    }));
    state.push_block(BlockKind::Assistant {
        text: "Here's the current JWT validation implementation and the revocation gap:\n\n1. **Current implementation** — the token signature and expiry are validated in the auth middleware.\n\n2. **Revocation gap** — revoked tokens still pass; add a check against the revocation list before expiry handling.".into(),
        streaming: false,
    });
    state
}

fn render_text(width: u16, height: u16) -> String {
    let mut state = build_state();
    render_state(&mut state, width, height)
}

/// Per-row text for a given x range (sidebar/overlap checks).
fn row_slice(width: u16, height: u16, from: u16, upto: u16) -> Vec<String> {
    let mut state = build_state();
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| agentos_tui::render::render(frame, &mut state))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (from..upto.min(buffer.area.width))
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect()
}

fn render_state(state: &mut AppState, width: u16, height: u16) -> String {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| agentos_tui::render::render(frame, state))
        .unwrap();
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

#[tokio::test]
async fn model_picker_modal_renders_query_rows_and_footer() {
    let mut state = build_state();
    let picker = agentos_tui::picker::Picker::new(vec![
        agentos_tui::picker::Row::new("openai/gpt-5", "GPT 5")
            .group("openai")
            .detail("flagship")
            .badges(vec!["vision".into()]),
    ]);
    state.modal = Some(agentos_tui::state::Modal::ModelPicker {
        picker,
        loading_providers: vec![],
    });
    let text = render_state(&mut state, 80, 24);
    println!("=== model picker 80x24 ===\n{text}\n");
    assert!(text.contains("Select Model"));
    assert!(text.contains("search:"));
    assert!(text.contains("openai"));
    assert!(text.contains("GPT 5"));
    assert!(text.contains("vision"));
    assert!(text.contains("Enter select"));
}

#[test]
fn snapshot_80x24() {
    let text = render_text(80, 24);
    println!("=== 80x24 ===\n{text}\n");
    assert!(text.contains("AgentOS"));
    assert!(text.contains("prompt"));
}

#[test]
fn snapshot_120x35() {
    let text = render_text(120, 35);
    println!("=== 120x35 ===\n{text}\n");
    assert!(text.contains("openai/gpt-5"));
    assert!(text.contains("JWT validity") || text.contains("JWT"));
}

#[test]
fn snapshot_160x45_with_sidebar() {
    let text = render_text(160, 45);
    println!("=== 160x45 ===\n{text}\n");
    // The sidebar appears at >= 140 columns by default.
    assert!(text.contains("Sessions"));
    assert!(text.contains("Agents"));
    assert!(text.contains("Tools"));
    // Sidebar rows clip instead of wrapping; only the prefix fits in 24 cols.
    assert!(text.contains("JWT revocation"));
    assert!(!text.contains("JWT revocation analysis"));
}

#[test]
fn wrap_cap_m6_regression_no_midword_clip() {
    // Jev-frame catch: the conversation column cap is a layout property,
    // so the mandated sizes must never cut words mid-word at the cap.
    for (w, h) in [(120, 35), (160, 45)] {
        let text = render_text(w, h);
        assert!(
            text.contains("expiry handling."),
            "{w}x{h}: continuation word clipped from the cap"
        );
    }
}

#[test]
fn sidebar_strip_m6_no_overlapping_widgets() {
    // At 160 columns the sidebar owns x < 24; bordered widgets (composer,
    // conversation frame) must not encroach on that strip.
    let rows = row_slice(160, 45, 0, 24);
    for (y, row) in rows.iter().enumerate().skip(2) {
        assert!(
            !row.matches(['│', '┌', '└', '┐', '┘', '├', '┤'])
                .any(|_| true),
            "border glyph in sidebar strip at y={y}: {row:?}"
        );
    }
}
