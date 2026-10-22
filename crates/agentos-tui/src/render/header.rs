//! Header region: AgentOS identity, workspace, branch, model and
//! runtime phase. Two quiet lines at wide widths, one collapsed line
//! below 100 columns (the composer + status bar do the rest).

use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::state::AppState;

/// Fraction (of the header) reserved for the right-aligned column.
const RIGHT_SPLIT: u16 = 40;

pub fn render(frame: &mut Frame, area: Rect, state: &AppState) {
    let theme = state.theme;
    if area.width < 100 {
        render_narrow(frame, area, state);
        return;
    }
    let right_width = area.width.max(RIGHT_SPLIT) * RIGHT_SPLIT / 100;
    let left_width = area.width.saturating_sub(right_width);
    let left = Rect::new(area.x, area.y, left_width, area.height);
    let right = Rect::new(area.x + left_width, area.y, right_width, area.height);

    let muted = Style::new().fg(theme.tokens.foreground_muted);

    // Left column: identity + workspace (line 1), branch (line 2).
    let mut left_row2 = Line::default();
    if let Some(branch) = &state.status.git_branch {
        left_row2 = Line::from(vec![Span::styled("⑂ ", muted), Span::raw(branch.clone())]);
    }
    let mut left_line1 = vec![
        Span::styled("◈", Style::new().fg(theme.tokens.accent)),
        Span::styled(
            " AgentOS",
            Style::new()
                .fg(theme.tokens.foreground)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ", muted),
        Span::raw(abbreviate_home(&state.workspace)),
    ];
    let agent_line = state.agent_name.clone();
    left_line1.push(Span::styled(format!("  · {agent_line}"), muted));
    frame.render_widget(
        Paragraph::new(vec![Line::from(left_line1), left_row2]),
        left,
    );

    // Right column: model + session (line 1), runtime phase (line 2).
    let spinner = if state.animate && state.phase.is_active() {
        spinner_frame(state.spinner_index).to_owned()
    } else if state.phase.is_active() {
        "●".to_owned()
    } else {
        "◌".to_owned()
    };
    let phase_style = Style::new()
        .fg(theme.tokens.tone(crate::theme::Tone::Info))
        .add_modifier(Modifier::BOLD);
    let right_row1 = Line::from(vec![
        Span::styled("model ", muted),
        Span::styled(state.model_label(), Style::new().fg(theme.tokens.primary)),
        Span::styled("  ⌥", muted),
    ]);
    let right_row2 = Line::from(vec![
        Span::styled(format!("{spinner} {} ", state.phase.label()), phase_style),
        Span::styled(format!("session {}", state.session_label()), muted),
    ]);
    frame.render_widget(
        Paragraph::new(vec![right_row1, right_row2]).alignment(Alignment::Right),
        right,
    );
}

/// Compact one-line header for narrow terminals.
fn render_narrow(frame: &mut Frame, area: Rect, state: &AppState) {
    let theme = state.theme;
    let muted = Style::new().fg(theme.tokens.foreground_muted);
    let spinner = if state.animate && state.phase.is_active() {
        spinner_frame(state.spinner_index).to_owned()
    } else if state.phase.is_active() {
        "●".to_owned()
    } else {
        "◌".to_owned()
    };
    let phase_style = Style::new()
        .fg(theme.tokens.tone(crate::theme::Tone::Info))
        .add_modifier(Modifier::BOLD);
    let line = Line::from(vec![
        Span::styled("◈ ", Style::new().fg(theme.tokens.primary)),
        Span::styled("AgentOS", Style::new().add_modifier(Modifier::BOLD)),
        Span::styled(" · ", muted),
        Span::styled(format!("{spinner} {} ", state.phase.label()), phase_style),
        Span::styled(abbreviate_home(&state.workspace), muted),
    ]);
    frame.render_widget(Paragraph::new(vec![line]), area);
}

pub fn spinner_frame(index: usize) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[index % FRAMES.len()]
}

/// Renders the workspace path with `$HOME` abbreviated to `~`.
pub fn abbreviate_home(path: &std::path::Path) -> String {
    let display = path.display().to_string();
    match std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .and_then(|home| display.strip_prefix(&home).map(|rest| rest.to_owned()))
    {
        Some(rest) if rest == "/.." => display, // safety: avoid "~/.." oddities
        Some(rest) => format!("~{rest}"),
        None => display,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::TuiPrefs;
    use crate::theme::{ColorDepth, Theme, ThemeId};

    fn state() -> AppState {
        let mut s = AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/Users/feryadi/Project/agentos".into(),
            "agentos".into(),
            Some("openai/gpt-5".into()),
        );
        s.theme = Theme::resolve(ThemeId::AgentosDark, ColorDepth::TrueColor);
        s.status.git_branch = Some("main".into());
        s
    }

    #[test]
    fn wide_header_shows_identity_workspace_branch_model() {
        let st = state();
        let backend = ratatui::backend::TestBackend::new(120, 6);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| {
            let area = Rect::new(0, 0, f.area().width, 2);
            render(f, area, &st);
        })
        .unwrap();
        let buffer = term.backend().buffer();
        let text: String = (0..2)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("AgentOS"));
        assert!(text.contains("~/Project/agentos"));
        assert!(text.contains("main"));
        assert!(text.contains("openai/gpt-5"));
        assert!(text.contains("ready"));
        assert!(text.contains("session"));
    }

    #[test]
    fn narrow_header_collapses() {
        let st = state();
        let backend = ratatui::backend::TestBackend::new(70, 3);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| render(f, f.area(), &st)).unwrap();
        let buffer = term.backend().buffer();
        let text = (0..1)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<String>();
        assert!(text.contains("AgentOS"));
        assert!(text.contains("ready"));
    }
}
