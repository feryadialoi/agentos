//! Status bar: model, git branch, session, usage, running tools.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::state::AppState;

pub fn render(frame: &mut Frame, area: Rect, state: &AppState) {
    let theme = &state.theme;
    let muted = Style::new().fg(theme.tokens.foreground_muted);
    let emphasis = Style::new()
        .fg(theme.tokens.primary)
        .add_modifier(Modifier::BOLD);

    let mut spans = vec![
        Span::styled("◈ ", muted),
        Span::styled(state.model_label(), emphasis),
    ];

    if let Some(branch) = &state.status.git_branch {
        spans.push(Span::styled("  ⑂ ", muted));
        spans.push(Span::raw(branch.clone()));
    }

    if state.status.usage.total() > 0 {
        spans.push(Span::styled(
            format!(
                "  tok {} ↓ ↑ {}",
                state.status.usage.input_tokens, state.status.usage.output_tokens
            ),
            muted,
        ));
    }

    if state.status.running_tasks > 0 {
        spans.push(Span::styled(
            format!("  ⧗ {} task(s)", state.status.running_tasks),
            Style::new().fg(theme.tokens.warning),
        ));
    }

    if let Some(tool) = &state.status.active_tool {
        spans.push(Span::styled(
            format!("  ⚙ {tool}"),
            Style::new().fg(theme.tokens.tone(crate::theme::Tone::Info)),
        ));
    }

    spans.push(Span::styled("  ", muted));
    spans.push(Span::styled("· ", muted));
    spans.push(Span::styled(
        format!("session {}", state.session_label()),
        muted,
    ));

    // Right-aligned flash, if any.
    if let Some(flash) = &state.flash {
        spans.push(Span::styled(
            format!("  {} ", flash.text),
            Style::new().fg(theme.tokens.tone(flash.tone)),
        ));
    }

    frame.render_widget(
        Paragraph::new(vec![Line::from(spans)]).style(Style::new().bg(theme.tokens.surface)),
        area,
    );
}
