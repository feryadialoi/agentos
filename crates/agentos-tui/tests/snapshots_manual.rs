//! Snapshot generator (manual eyeball run with --nocapture).
#![cfg(test)]

use agentos_tui::picker::Picker;
use agentos_tui::prefs::TuiPrefs;
use agentos_tui::state::{AppState, Modal, PermissionRows};
use agentos_tui::theme::{ColorDepth, ThemeId, Tone};
use agentos_tui::transcript::{BlockKind, RunOutcome, ToolBlock, ToolKind, ToolStatus, UsageView};

fn build_state() -> AppState {
    let mut state = AppState::new(
        ThemeId::AgentosDark,
        TuiPrefs::default().with_defaults(),
        "/Users/demo/agentrepo".into(),
        "agentos-cli".into(),
        Some("opencode/glm-5.3-flash".to_owned()),
    );
    state.status.git_branch = Some("feat/tui-v04".to_owned());
    state.status.usage = UsageView {
        input_tokens: 41_200,
        output_tokens: 5_180,
    };
    state.push_block(BlockKind::User {
        text: "Add a doc comment to the event bus and run the tests".into(),
    });
    state.push_block(BlockKind::Assistant {
        text: "Done. Here is a summary of the change:\n\n- documented the **`UiEvent`** channel\n- added tests\n\n```rust\n/// Bounded channel carrying runtime events to the UI.\npub type UiEvent = crate::events::UiEvent;\n```\n\nThe workspace tests pass.".to_owned(),
        streaming: false,
    });
    state.push_block(BlockKind::Tool(ToolBlock {
        call_id: "call_a".into(),
        tool: "shell".into(),
        kind: ToolKind::Shell,
        summary: "cargo test --workspace".into(),
        input_json: "{\n  \"command\": \"cargo test --workspace\"\n}".into(),
        output_preview: None,
        detail_pages: vec![],
        status: ToolStatus::Running,
        started_at: Some(std::time::Instant::now()),
        duration_ms: None,
        output_bytes: None,
        error: None,
        side_effect: None,
        expanded: false,
    }));
    state.push_block(BlockKind::RunResult {
        outcome: RunOutcome::Failed("provider error: 429 rate limited".into()),
        usage: None,
        turns: 3,
    });
    state
}

#[test]
fn snapshot_main_screen() {
    let mut state = build_state();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 18)).unwrap();
    terminal
        .draw(|frame| agentos_tui::render::render(frame, &mut state))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let text: String = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    println!("=== main screen (100x18) ===\n{text}\n");
}

#[test]
fn snapshot_narrow() {
    let mut state = build_state();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(56, 14)).unwrap();
    terminal
        .draw(|frame| agentos_tui::render::render(frame, &mut state))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let text: String = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    println!("=== narrow (56x14) ===\n{text}\n");
}

#[test]
fn snapshot_model_picker() {
    let mut state = build_state();
    let mut picker = Picker::new(vec![
        agentos_tui::picker::Row::new("opencode/glm-5.3-flash", "GLM 5.3 Flash")
            .group("opencode")
            .badges(vec!["tools".into()])
            .detail("current"),
        agentos_tui::picker::Row::new("opencode/glm-5.2", "GLM 5.2").group("opencode"),
        agentos_tui::picker::Row::new("openai/gpt-5", "GPT 5").group("openai"),
    ]);
    picker.set_query("glm");
    let loading: Vec<String> = vec![];
    state.modal = Some(Modal::ModelPicker {
        picker,
        loading_providers: loading,
    });
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 22)).unwrap();
    terminal
        .draw(|frame| agentos_tui::render::render(frame, &mut state))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let text: String = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    println!("=== model picker ===\n{text}\n");
}

#[test]
fn snapshot_permission() {
    let mut state = AppState::new(
        ThemeId::AgentosDark,
        TuiPrefs::default().with_defaults(),
        "/Users/demo/agentrepo".into(),
        "agentos-cli".into(),
        None,
    );
    let request = agentos_core::permission::PermissionRequest {
        tool: "shell".into(),
        input: serde_json::json!({"command": "cargo test --workspace"}),
        side_effect: agentos_core::tool::SideEffect::ExternalProcess,
    };
    let (reply, _rx) = tokio::sync::oneshot::channel();
    let prompt = agentos_tui::events::ApprovalPrompt {
        id: 0,
        request,
        reply,
    };
    let rows = PermissionRows::from_request(&prompt, "/Users/demo/agentrepo");
    state.modal = Some(Modal::Permission {
        prompt,
        rows,
        cursor: 0,
    });
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 22)).unwrap();
    terminal
        .draw(|frame| agentos_tui::render::render(frame, &mut state))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let text: String = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    println!("=== permission ===\n{text}\n");
    let _ = Tone::Info;
    let _ = ColorDepth::TrueColor;
}
