//! Session/agent sidebar (only rendered at wide terminals).
//!
//! Spec: a 24-28 column column of *supporting* navigation next to the
//! conversation. Muted section headers (no borders); rows are single
//! lines and clip instead of wrapping.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::state::AppState;
use crate::theme::Theme;

/// Renders the sidebar into `area` (already sized to the sidebar width).
pub fn render(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.width < 12 || area.height < 4 {
        return;
    }
    let theme = state.theme;

    // Breathing room: one cell of padding on every edge so the column
    // does not glue to the screen edge or the conversation band.
    let inner = Rect::new(
        area.x + 2,
        area.y + 1,
        area.width.saturating_sub(3),
        area.height.saturating_sub(2),
    );

    let mut lines = Vec::new();

    lines.extend(sessions_section(state, inner.width, &theme));
    lines.push(Line::default());
    lines.push(Line::default());
    lines.extend(agents_section(state, inner.width, &theme));
    lines.push(Line::default());
    lines.push(Line::default());
    lines.extend(tools_section(state, inner.width, &theme));

    lines.truncate(inner.height as usize);
    frame.render_widget(Paragraph::new(lines), inner);
}

fn sessions_section(state: &AppState, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = vec![section_header("Sessions", theme)];
    let current_id = state.status.session_id.clone();
    let mut current_listed = false;
    for session in state.sidebar_sessions.iter().take(10) {
        let is_current = current_id.as_deref().is_some_and(|c| c == session.id);
        current_listed |= is_current;
        let time = if is_current {
            "now".to_owned()
        } else {
            crate::util::relative_ms_short(session.updated_at_ms)
        };
        // Prefix (2) + title + gap (1) + time must fit in one clipped row.
        let title_budget = (width as usize).saturating_sub(2 + time.width() + 2).max(6);
        let title = row_text(&session.title, title_budget);
        let mut spans = Vec::new();
        spans.push(Span::styled(
            format!("{}{title}", if is_current { "▸ " } else { "  " }),
            Style::new().fg(if is_current {
                theme.tokens.accent
            } else {
                theme.tokens.foreground
            }),
        ));
        let used = 2 + title.width();
        let pad = (width as usize)
            .saturating_sub(used + time.width() + 1)
            .max(1);
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(
            time,
            Style::new().fg(theme.tokens.foreground_muted),
        ));
        lines.push(Line::from(spans));
    }
    if let Some(id) = current_id.filter(|_| !current_listed) {
        let label = short(&id);
        let used = 2 + label.width();
        let pad = (width as usize).saturating_sub(used + 3 + 1).max(1);
        lines.insert(
            1,
            Line::from(vec![
                Span::styled("▸ ", Style::new().fg(theme.tokens.accent)),
                Span::raw(label),
                Span::raw(" ".repeat(pad)),
                Span::styled("now", Style::new().fg(theme.tokens.foreground_muted)),
            ]),
        );
    }
    if state.sidebar_sessions.is_empty() && state.status.session_id.is_none() {
        lines.push(hint_line("no stored sessions", theme));
    }
    lines
}

fn agents_section(state: &AppState, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let _ = width;
    let mut lines = vec![section_header("Agents", theme)];
    if state.agent_identities.is_empty() {
        lines.push(hint_line("none yet — /agents", theme));
        return lines;
    }
    for name in state.agent_identities.iter().take(8) {
        lines.push(row("• ", name, theme));
    }
    lines
}

fn tools_section(state: &AppState, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let _ = width;
    let mut lines = vec![section_header("Tools", theme)];
    if state.tool_summaries.is_empty() {
        lines.push(hint_line("none registered", theme));
        return lines;
    }
    for (name, _) in state.tool_summaries.iter().take(10) {
        lines.push(row("• ", name, theme));
    }
    lines
}

fn section_header(text: &str, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        format!("{text} "),
        Style::new()
            .fg(theme.tokens.foreground_muted)
            .add_modifier(Modifier::BOLD),
    ))
}

fn hint_line(text: &str, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        format!("  {text}"),
        Style::new().fg(theme.tokens.foreground_muted),
    ))
}

fn row(prefix: &str, text: &str, theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            prefix.to_owned(),
            Style::new().fg(theme.tokens.foreground_muted),
        ),
        Span::raw(text.to_owned()),
    ])
}

fn short(id: &str) -> String {
    id.get(..8).unwrap_or(id).to_owned()
}

fn row_text(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut cells = 0usize;
    for g in text.graphemes(true) {
        let w = g.width().max(1);
        if cells + w > max_chars.saturating_sub(1) {
            out.push('…');
            break;
        }
        cells += w;
        out.push_str(g);
    }
    if out.is_empty() { text.to_owned() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use crate::theme::{ColorDepth, ThemeId};

    #[test]
    fn sidebar_lists_sections() {
        let mut state = AppState::new(
            ThemeId::AgentosDark,
            crate::prefs::TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            None,
        );
        state.theme = crate::theme::Theme::resolve(ThemeId::AgentosDark, ColorDepth::TrueColor);
        state.sidebar_sessions.push(crate::state::SidebarSession {
            id: "00000000-0000-0000-0000-000000000001".into(),
            title: "JWT revocation analysis".into(),
            updated_at_ms: 2_000_000,
        });
        state.status.session_id = Some("00000000-0000-0000-0000-000000000001".into());
        state.agent_identities = vec!["code-researcher".into()];
        state.tool_summaries = vec![("read".into(), "".into())];

        let backend = ratatui::backend::TestBackend::new(28, 30);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| render(f, f.area(), &state)).unwrap();
        let buffer = term.backend().buffer();
        let text: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Sessions"));
        assert!(text.contains("Agents"));
        assert!(text.contains("Tools"));
        assert!(text.contains("JWT revocation"));
        assert!(text.contains("code-researcher"));
        assert!(text.contains("read"));
    }
}
