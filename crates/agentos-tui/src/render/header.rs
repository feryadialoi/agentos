//! Header region: brand, workspace, session and runtime phase.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::state::AppState;

pub fn render(frame: &mut Frame, area: Rect, state: &AppState) {
    let theme = &state.theme;
    let wide = area.width >= 100;

    let spinner = if state.animate && state.phase.is_active() {
        spinner_frame(state.spinner_index)
    } else if state.phase.is_active() {
        "●".to_owned()
    } else {
        "◇".to_owned()
    };

    let phase_style = Style::new()
        .fg(theme.tokens.tone(crate::theme::Tone::Info))
        .add_modifier(Modifier::BOLD);

    if wide {
        let left = Line::from(vec![
            Span::styled(
                "AGENTOS",
                Style::new()
                    .fg(theme.tokens.primary)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  {} · {}", state.workspace.display(), state.agent_name),
                Style::new().fg(theme.tokens.foreground_muted),
            ),
        ]);
        let right = Line::from(vec![
            Span::styled(format!("{spinner} {}", state.phase.label()), phase_style),
            Span::styled(
                format!("  session {}", state.session_label()),
                Style::new().fg(theme.tokens.foreground_muted),
            ),
        ]);
        let mut lines = vec![left, right];
        lines.truncate(area.height as usize);
        frame.render_widget(Paragraph::new(lines), area);
    } else {
        let line = Line::from(vec![
            Span::styled(
                "AGENTOS",
                Style::new()
                    .fg(theme.tokens.primary)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", Style::new().fg(theme.tokens.foreground_muted)),
            Span::styled(format!("{spinner} {} ", state.phase.label()), phase_style),
            Span::styled(
                state.workspace.display().to_string(),
                Style::new().fg(theme.tokens.foreground_muted),
            ),
        ]);
        frame.render_widget(Paragraph::new(vec![line]), area);
    }
}

pub fn spinner_frame(index: usize) -> String {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[index % FRAMES.len()].to_owned()
}
