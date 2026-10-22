//! Modal overlays: pickers, permission dialog, help, tool details.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};

use crate::commands::COMMANDS;
use crate::picker::{Picker, Row};
use crate::state::{AppState, Modal, PermissionRows};
use crate::theme::Theme;

/// Renders any active modal centered on the terminal.
pub fn render_overlay(frame: &mut Frame, modal: &Modal, state: &AppState) {
    let size = frame.area();
    let area = match modal {
        Modal::Permission { .. } => centered(size, 70, 12),
        Modal::Help { .. } => centered(size, 78, 22),
        Modal::ToolsList { .. } => centered(size, 78, 20),
        Modal::AgentPanel { .. } => side_panel(size),
        _ => centered(size, 70, 18),
    };
    frame.render_widget(Clear, area);
    match modal {
        Modal::ModelPicker {
            picker,
            loading_providers,
        } => {
            let title = "Select Model";
            draw_picker(frame, area, state, title, picker);
            if !loading_providers.is_empty() {
                let footer = Rect::new(area.x, area.y + area.height - 1, area.width, 1);
                let loading = loading_providers.join(", ");
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        format!(" loading {loading}…"),
                        Style::new().fg(state.theme.tokens.foreground_muted),
                    ))),
                    footer,
                );
            }
        }
        Modal::CommandPalette { picker } => {
            draw_picker(frame, area, state, "Commands", picker);
        }
        Modal::ThemePicker { picker } => {
            draw_picker(frame, area, state, "Theme", picker);
        }
        Modal::SessionPicker { picker } => {
            draw_picker(frame, area, state, "Sessions", picker);
        }
        Modal::AgentPanel { picker } => {
            draw_picker(frame, area, state, "Agents", picker);
        }
        Modal::Permission { rows, cursor, .. } => {
            draw_permission(frame, area, state, rows, *cursor);
        }
        Modal::Help { scroll } => draw_help(frame, area, state, *scroll),
        Modal::ToolsList { rows, scroll } => draw_scrolled(
            frame,
            area,
            state,
            "Registered Tools",
            rows.clone(),
            *scroll,
        ),
    }
}

fn centered(size: Rect, max_w: u16, max_h: u16) -> Rect {
    let width = max_w.min(size.width.saturating_sub(2)).max(10);
    let height = max_h.min(size.height.saturating_sub(2)).max(3);
    let x = size.width.saturating_sub(width) / 2;
    let y = size.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

fn side_panel(size: Rect) -> Rect {
    let width = 40.min(size.width.saturating_sub(2)).max(10);
    let height = size.height.saturating_sub(2).max(3);
    Rect::new(size.width.saturating_sub(width + 1), 1, width, height)
}

fn modal_frame<'a>(title: &str, theme: &'a Theme, focused: bool) -> Block<'a> {
    let color = if focused {
        theme.tokens.border_focused
    } else {
        theme.tokens.border
    };
    Block::bordered()
        .border_style(Style::new().fg(color))
        .style(Style::new().bg(theme.tokens.surface_elevated))
        .title(Span::styled(
            format!(" {title} "),
            Style::new()
                .fg(theme.tokens.primary)
                .add_modifier(Modifier::BOLD),
        ))
}

/// Renders a generic picker modal: query row + rows + footer hints.
pub fn draw_picker(frame: &mut Frame, area: Rect, state: &AppState, title: &str, picker: &Picker) {
    let theme = &state.theme;
    let block = modal_frame(title, theme, true);

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let _rows_height = inner.height.saturating_sub(2).max(1); // query + footer
    let vertical = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ]);
    let [query_area, list_area, footer_area] = vertical.areas(inner);

    let query_line = Line::from(vec![
        Span::styled("search: ", Style::new().fg(theme.tokens.foreground_muted)),
        Span::styled(
            format!("{}▏", picker.query()),
            Style::new().fg(theme.tokens.accent),
        ),
    ]);
    frame.render_widget(Paragraph::new(query_line), query_area);

    let visible = picker.visible();
    let cursor = picker.cursor();
    let viewport = list_area.height as usize;
    let (start, end) = scroll_window(cursor, visible.len(), viewport);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut last_group: Option<String> = None;
    for (i, row) in visible.iter().enumerate().skip(start).take(end - start) {
        if row.group.as_deref() != last_group.as_deref() {
            if let Some(group) = &row.group {
                lines.push(Line::from(Span::styled(
                    group.clone(),
                    Style::new()
                        .fg(theme.tokens.secondary)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            last_group = row.group.clone();
        }
        let selected = i == cursor;
        let base_style = if selected {
            Style::new()
                .bg(theme.tokens.selection)
                .fg(theme.tokens.foreground)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(theme.tokens.foreground)
        };
        let mut spans = vec![Span::styled(
            if selected { "▸ " } else { "  " }.to_owned(),
            base_style,
        )];
        spans.push(Span::styled(row.label.clone(), base_style));
        for badge in &row.badges {
            spans.push(Span::styled(
                format!(" {badge}"),
                Style::new().fg(theme.tokens.foreground_muted),
            ));
        }
        if let Some(detail) = &row.detail {
            spans.push(Span::styled(
                format!(" — {detail}"),
                Style::new().fg(theme.tokens.foreground_muted),
            ));
        }
        lines.push(Line::from(spans));
    }
    if visible.is_empty() {
        lines.push(Line::from(Span::styled(
            "no matches",
            Style::new().fg(theme.tokens.foreground_muted),
        )));
    }
    frame.render_widget(Paragraph::new(lines), list_area);

    let footer = Line::from(Span::styled(
        "Enter select · Esc close",
        Style::new().fg(theme.tokens.foreground_muted),
    ));
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn scroll_window(cursor: usize, total: usize, viewport: usize) -> (usize, usize) {
    if total == 0 || viewport == 0 {
        return (0, 0);
    }
    let start = if cursor >= viewport {
        cursor - viewport + 1
    } else {
        0
    };
    let end = (start + viewport).min(total);
    (start, end)
}

fn draw_permission(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    rows: &PermissionRows,
    cursor: usize,
) {
    let theme = &state.theme;
    let block = modal_frame(&rows.title, theme, true);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let options = ["Allow once", "Allow for session", "Deny"];
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled("Tool:  ", Style::new().fg(theme.tokens.foreground_muted)),
        Span::styled(
            rows.tool.clone(),
            Style::new()
                .fg(theme.tokens.primary)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(Span::styled(
        format!("Risk:  {}", rows.risk_label),
        Style::new().fg(theme.tokens.tone(rows.risk_tone)),
    )));
    lines.push(Line::default());
    for arg_line in rows.args_pretty.lines().take(6) {
        lines.push(Line::from(Span::styled(
            arg_line.to_owned(),
            Style::new().fg(theme.tokens.foreground),
        )));
    }
    lines.push(Line::default());
    for (i, option) in options.iter().enumerate() {
        let selected = i == cursor;
        let tone = match i {
            0 | 1 => theme.tokens.success,
            _ => theme.tokens.error,
        };
        let marker = if selected { "▸ " } else { "  " };
        let style = if selected {
            Style::new()
                .bg(theme.tokens.selection)
                .fg(tone)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(theme.tokens.foreground)
        };
        lines.push(Line::from(vec![
            Span::styled(marker, style),
            Span::styled((*option).to_owned(), style),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "↑↓ move · Enter choose · Esc deny",
        Style::new().fg(theme.tokens.foreground_muted),
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_help(frame: &mut Frame, area: Rect, state: &AppState, scroll: usize) {
    let theme = &state.theme;
    let block = modal_frame("Help", theme, true);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        "Commands",
        Style::new()
            .fg(theme.tokens.secondary)
            .add_modifier(Modifier::BOLD),
    )));
    for spec in COMMANDS {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {}", spec.full_display()),
                Style::new().fg(theme.tokens.primary),
            ),
            Span::styled(
                format!(" — {}", spec.description),
                Style::new().fg(theme.tokens.foreground_muted),
            ),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "Shortcuts",
        Style::new()
            .fg(theme.tokens.secondary)
            .add_modifier(Modifier::BOLD),
    )));
    for (keys, action) in SHORTCUTS {
        lines.push(Line::from(vec![
            Span::styled(format!("  {keys}"), Style::new().fg(theme.tokens.accent)),
            Span::styled(
                format!(" — {action}"),
                Style::new().fg(theme.tokens.foreground_muted),
            ),
        ]));
    }
    let height = inner.height as usize;
    let start = scroll.min(lines.len().saturating_sub(1));
    let view: Vec<Line<'static>> = lines.into_iter().skip(start).take(height).collect();
    frame.render_widget(Paragraph::new(view), inner);
}

pub const SHORTCUTS: &[(&str, &str)] = &[
    ("Enter", "submit prompt"),
    ("Ctrl+J / Shift+Enter", "insert newline"),
    ("Ctrl+C", "cancel run (twice to exit when idle)"),
    ("Ctrl+L", "clear conversation view"),
    ("Ctrl+P", "model picker"),
    ("Ctrl+R", "session picker"),
    ("Ctrl+U", "scroll up"),
    ("Ctrl+D", "scroll down"),
    ("Alt+E", "toggle latest tool detail"),
    ("Esc", "close modal · dismiss suggestions"),
];

fn draw_scrolled(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    title: &str,
    rows: Vec<Line<'static>>,
    scroll: usize,
) {
    let theme = &state.theme;
    let block = modal_frame(title, theme, true);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let height = inner.height as usize;
    let start = scroll.min(rows.len().saturating_sub(1));
    let view: Vec<Line<'static>> = rows.into_iter().skip(start).take(height).collect();
    frame.render_widget(Paragraph::new(view), inner);
}

/// Builds the theme picker rows, marking the active theme.
pub fn theme_rows(current: Option<crate::theme::ThemeId>) -> Vec<Row> {
    crate::theme::ThemeId::all()
        .into_iter()
        .map(|id| {
            let is_current = Some(id) == current;
            let row = Row::new(id.as_config_name(), id.display_name()).detail(id.as_config_name());
            if is_current {
                row.detail("current")
            } else {
                row
            }
        })
        .collect()
}
