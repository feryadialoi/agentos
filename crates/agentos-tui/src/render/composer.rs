//! Multiline composer.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::state::AppState;

/// The composer's height: the bordered editor (>=3 rows), shortened by
/// the viewport when the terminal is small. Stable while typing: the
/// suggestion popup floats above the box instead of growing it, so the
/// layout never jitters between keystrokes.
pub fn needed_height(state: &AppState, width: u16, height: u16) -> u16 {
    let _ = width;
    let internal = state.composer.lines().len().max(1) as u16;
    let needed = internal.min(10) + 2; // borders
    needed.clamp(3, height.saturating_sub(4).max(3))
}

/// Popup height for the suggestion popup (rows + border), or `0`.
pub fn popup_height(state: &AppState) -> u16 {
    if state.suggestion_popup_visible() {
        (state.suggestion_rows().len().min(6) as u16).saturating_add(2)
    } else {
        0
    }
}

pub fn render(frame: &mut Frame, area: Rect, popup_area: Rect, state: &mut AppState) {
    if area.height < 3 || area.width < 8 {
        return;
    }

    // Border turns primary while a run is active; label reflects context.
    let border_color = if state.phase.is_active() {
        state.theme.tokens.border_focused
    } else if state.modal.is_some() {
        state.theme.tokens.border
    } else {
        state.theme.tokens.border_focused
    };
    let label: &'static str = if state.phase.is_active() {
        "prompt (agent running)"
    } else {
        "prompt"
    };

    let content_area = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    );

    let editor = &state.composer;
    let all_lines: Vec<String> = editor.lines().to_vec();
    let body_area = content_area;
    let cursor_line = editor.cursor().0;
    let (cursor_row, first_visible) =
        visible_window(&all_lines, cursor_line, body_area.height as usize);

    // Horizontal window: when the caret sits beyond the viewport width,
    // shift the cursor line so it stays visible; other lines clip.
    let body_width = body_area.width.saturating_sub(2) as usize; // gutter included
    let cursor_col = editor.cursor().1;
    let cursor_text = all_lines.get(cursor_line).cloned().unwrap_or_default();
    let caret_cell: usize = cursor_text
        .graphemes(true)
        .take(cursor_col)
        .map(|g| g.width().max(1))
        .sum();
    let start_cells = caret_cell.saturating_sub(body_width.saturating_sub(1).max(1));

    let mut rows: Vec<Line<'static>> = Vec::new();
    for (i, line) in all_lines
        .iter()
        .enumerate()
        .skip(first_visible)
        .take(body_area.height as usize)
    {
        let gutter = if i == 0 { "›" } else { " " };
        let gutter_span = Span::styled(
            format!("{gutter} "),
            Style::new().fg(state.theme.tokens.accent),
        );
        let shift = i == cursor_line;
        let text = if shift {
            slice_from_grapheme_cells(line, start_cells)
        } else {
            line.clone()
        };
        if shift {
            let (head, tail) = split_at_col(
                &text,
                editor
                    .cursor()
                    .1
                    .saturating_sub(graphemes_before(&text, start_cells)),
            );
            let next_grapheme: String = tail.graphemes(true).next().unwrap_or(" ").to_owned();
            let tail_rest: String = tail.graphemes(true).skip(1).collect::<Vec<_>>().concat();
            rows.push(Line::from(vec![
                gutter_span,
                Span::raw(head),
                Span::styled(
                    next_grapheme,
                    Style::new()
                        .fg(state.theme.tokens.background)
                        .bg(state.theme.tokens.foreground),
                ),
                Span::raw(tail_rest),
            ]));
        } else {
            rows.push(Line::from(vec![gutter_span, Span::raw(text)]));
        }
    }

    let widget = Paragraph::new(rows).style(Style::new().fg(state.theme.tokens.foreground));

    let border = Block::bordered()
        .border_set(ratatui::symbols::border::ROUNDED)
        .border_style(Style::new().fg(border_color))
        .style(Style::new().bg(state.theme.tokens.surface))
        .title(Span::styled(
            format!(" {label} "),
            Style::new()
                .fg(state.theme.tokens.foreground_muted)
                .add_modifier(Modifier::BOLD),
        ));
    frame.render_widget(border, area);
    frame.render_widget(widget, body_area);

    // Terminal cursor position inside the visible window.
    let cursor_pos = cursor_terminal_position(state, &body_area, cursor_row, first_visible);
    if let Some(position) = cursor_pos {
        frame.set_cursor_position(position);
    }

    // The popup floats above the composer, into the conversation band.
    if popup_area.height >= 3 && popup_area.width >= 8 {
        render_suggestions(frame, state, popup_area);
    }
}

fn render_suggestions(frame: &mut Frame, state: &AppState, area: Rect) {
    let height = area.height.saturating_sub(2); // inner rows under the border
    let theme = &state.theme;
    let mut lines: Vec<Line<'static>> = Vec::new();
    for row in state.suggestion_rows().iter().take(height as usize) {
        let selected =
            Some(row.id.as_str()) == state.suggestion_selected().as_ref().map(|r| r.id.as_str());
        let style = if selected {
            Style::new()
                .bg(theme.tokens.selection)
                .fg(theme.tokens.foreground)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(theme.tokens.foreground)
        };
        let mut spans = vec![
            Span::styled(
                if selected {
                    "▸ ".to_owned()
                } else {
                    "  ".to_owned()
                },
                style,
            ),
            Span::styled(row.label.clone(), style),
        ];
        if let Some(detail) = &row.detail {
            spans.push(Span::styled(
                format!(" — {}", detail),
                Style::new().fg(theme.tokens.foreground_muted),
            ));
        }
        lines.push(Line::from(spans));
    }
    let block = Block::bordered()
        .border_set(ratatui::symbols::border::ROUNDED)
        .border_style(Style::new().fg(theme.tokens.border_focused))
        .title(Span::styled(
            " suggestions ",
            Style::new()
                .fg(theme.tokens.foreground_muted)
                .add_modifier(Modifier::BOLD),
        ));
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::new().bg(theme.tokens.surface)),
        area,
    );
}

/// Picks a window of visible editor lines with the cursor inside it.
/// Returns `(cursor_row_in_window, first_visible_line)`.
fn visible_window(lines: &[String], cursor_line: usize, height: usize) -> (usize, usize) {
    let height = height.max(1);
    let total = lines.len();
    let first = cursor_line.saturating_sub(height.saturating_sub(1));
    let first = first.min(total.saturating_sub(1));
    let row = cursor_line.saturating_sub(first);
    (row, first)
}

/// Computes the frame-space cursor position from editor coords.
fn cursor_terminal_position(
    state: &AppState,
    body_area: &Rect,
    cursor_row: usize,
    first_visible: usize,
) -> Option<ratatui::layout::Position> {
    if state.modal.is_some() {
        return None;
    }
    let (line, col_graphemes) = state.composer.cursor();
    let _ = cursor_row;
    let row = line.saturating_sub(first_visible);
    if row >= body_area.height as usize {
        return None;
    }
    let line_text = state.composer.lines().get(line)?;
    let col: usize = line_text
        .graphemes(true)
        .take(col_graphemes)
        .map(|g| g.width().max(1))
        .sum();
    let x = body_area.x + 2 + col.min(body_area.width.saturating_sub(3) as usize) as u16;
    let y = body_area.y + row as u16;
    Some(ratatui::layout::Position::new(x, y))
}

fn split_at_col(text: &str, col: usize) -> (String, String) {
    let mut head = String::new();
    let mut tail = String::new();
    for (i, g) in text.graphemes(true).enumerate() {
        if i < col {
            head.push_str(g);
        } else {
            tail.push_str(g);
        }
    }
    (head, tail)
}

/// Number of graphemes left for `cells` display columns (the inverse of
/// the caret-cell math).
fn graphemes_before(text: &str, cells: usize) -> usize {
    let mut used = 0usize;
    let mut count = 0usize;
    for g in text.graphemes(true) {
        if used + g.width().max(1) > cells {
            break;
        }
        used += g.width().max(1);
        count += 1;
    }
    count
}

/// Drops the first `cells` display columns from `text`.
fn slice_from_grapheme_cells(text: &str, cells: usize) -> String {
    let mut used = 0usize;
    let mut out = String::new();
    for g in text.graphemes(true) {
        if used >= cells {
            out.push_str(g);
        }
        used += g.width().max(1);
    }
    out
}
