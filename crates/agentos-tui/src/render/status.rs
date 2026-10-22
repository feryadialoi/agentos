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

    // The header already owns model + branch; the status bar carries
    // only live run state, so nothing repeats.
    let mut spans: Vec<Span> = Vec::new();

    if state.status.usage.total() > 0 {
        spans.push(Span::styled(
            format!(
                "tok {}↓ ↑{}",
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

    // Right-aligned flash, filling otherwise-empty bars.
    if let Some(flash) = &state.flash {
        spans.push(Span::styled(
            flash.text.clone(),
            Style::new()
                .fg(theme.tokens.tone(flash.tone))
                .add_modifier(Modifier::BOLD),
        ));
    } else if state.phase.is_active() {
        spans.push(Span::styled(
            format!("{} {}", spinner_glyph(state), state.phase.label()),
            emphasis,
        ));
    }

    if spans.is_empty() {
        return; // idle + quiet: nothing to say
    }

    frame.render_widget(
        Paragraph::new(vec![Line::from(spans)]).style(Style::new().bg(theme.tokens.surface)),
        area,
    );
}

fn spinner_glyph(state: &AppState) -> &'static str {
    if state.animate {
        crate::render::header::spinner_frame(state.spinner_index)
    } else {
        "●"
    }
}
