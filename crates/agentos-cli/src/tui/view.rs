//! Drawing. Layout, top to bottom: header, sessions sidebar beside the
//! conversation, queued messages, the approval card, the input box and a
//! key hint line. Overlays (pickers, help) draw on top.

use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use serde_json::Value;

use super::app::{Answer, App, COMMANDS, Overlay, Phase, PickerKind, ago, now_ms, tokens};
use super::theme;
use super::transcript::Rendered;
use super::wrap::{truncate, width, wrap};

/// What the event loop needs from the last frame for mouse handling.
pub struct FrameInfo {
    pub top: usize,
    pub rendered: Rendered,
}

const MAX_TEXT: usize = 120;
const SIDEBAR_MIN_WIDTH: u16 = 100;
const SIDEBAR: u16 = 30;
const SPINNER: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];

fn spin(since: Instant) -> &'static str {
    SPINNER[(since.elapsed().as_millis() / 120) as usize % SPINNER.len()]
}

pub fn draw(f: &mut Frame, app: &mut App) -> FrameInfo {
    let area = f.area();
    app.regions.buttons.clear();
    app.regions.jump = None;
    app.regions.sidebar_new = None;

    // Input box height follows its text, up to 8 rows.
    let show_sidebar = app.sidebar && area.width >= SIDEBAR_MIN_WIDTH;
    let main_x = if show_sidebar {
        area.x + SIDEBAR + 1
    } else {
        area.x
    };
    let main_w = area.width.saturating_sub(main_x - area.x);
    let text_w = (main_w.saturating_sub(4) as usize).min(MAX_TEXT);
    let comp_cols = text_w.max(10);
    app.composer_cols = comp_cols;
    let comp_layout = app.composer.layout(comp_cols);
    let comp_rows = comp_layout.rows.len().clamp(1, 8) as u16;

    let card = app.approvals.front().map(|a| approval_lines(a, text_w));
    let card_h = card.as_ref().map(|l| l.len() as u16 + 2).unwrap_or(0);
    let chips_h = u16::from(!app.attachments.is_empty());
    let queue_h = app.queue.len().min(3) as u16 + chips_h;

    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(queue_h),
        Constraint::Length(card_h),
        Constraint::Length(comp_rows + 2),
        Constraint::Length(1),
    ])
    .split(area);

    draw_header(f, app, rows[0]);

    let body = rows[1];
    let convo = Rect {
        x: main_x,
        width: main_w,
        ..body
    };
    if show_sidebar {
        // The sidebar runs from under the header to above the key hints.
        let full = Rect {
            y: body.y,
            height: rows[5].y - body.y,
            ..body
        };
        let side = Rect {
            width: SIDEBAR,
            ..full
        };
        draw_sidebar(f, app, side);
        let sep = Rect {
            x: area.x + SIDEBAR,
            width: 1,
            ..full
        };
        let bar: Vec<Line> = (0..sep.height)
            .map(|_| Line::styled("│", theme::faint()))
            .collect();
        f.render_widget(Paragraph::new(bar), sep);
    } else {
        app.regions.sidebar = Rect::default();
    }

    let info = draw_transcript(f, app, convo, text_w);

    let lower_x = main_x + 1;
    let lower_w = (text_w as u16 + 2).min(main_w.saturating_sub(1));
    if queue_h > 0 {
        let mut lines: Vec<Line> = app
            .queue
            .iter()
            .take(3)
            .map(|q| {
                let images = match q.attachments.len() {
                    0 => String::new(),
                    n => format!(" +{n} image{}", if n == 1 { "" } else { "s" }),
                };
                let room = text_w.saturating_sub(9 + images.len());
                Line::from(vec![
                    Span::styled("  queued ", Style::default().fg(theme::WARN)),
                    Span::styled(truncate(&q.text.replace('\n', " ⏎ "), room), theme::dim()),
                    Span::styled(images, theme::faint()),
                ])
            })
            .collect();
        if !app.attachments.is_empty() {
            let mut spans = vec![Span::raw("  ")];
            for a in &app.attachments {
                spans.push(Span::styled(
                    format!(" ▣ {} {}×{} ", truncate(&a.label, 24), a.dims.0, a.dims.1),
                    Style::default()
                        .fg(theme::ACCENT)
                        .add_modifier(Modifier::REVERSED),
                ));
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled("Backspace removes", theme::faint()));
            lines.push(Line::from(spans));
        }
        f.render_widget(
            Paragraph::new(lines),
            Rect {
                x: lower_x,
                width: lower_w,
                ..rows[2]
            },
        );
    }
    if let Some(lines) = card {
        draw_card(
            f,
            app,
            Rect {
                x: lower_x,
                width: lower_w,
                ..rows[3]
            },
            lines,
        );
    }
    draw_composer(
        f,
        app,
        Rect {
            x: lower_x,
            width: lower_w,
            ..rows[4]
        },
        comp_layout,
        comp_rows,
    );
    draw_footer(f, app, rows[5]);

    // Slash command popup above the input box.
    let matches = app.slash_matches();
    if !matches.is_empty() && app.overlay.is_none() {
        let h = matches.len() as u16 + 2;
        let y = rows[4].y.saturating_sub(h);
        let r = Rect {
            x: lower_x,
            y,
            width: lower_w.min(56),
            height: h,
        };
        f.render_widget(Clear, r);
        let sel = app.slash_selected.min(matches.len() - 1);
        let lines: Vec<Line> = matches
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let style = if i == sel {
                    theme::key().add_modifier(Modifier::REVERSED)
                } else {
                    theme::accent()
                };
                Line::from(vec![
                    Span::styled(format!(" {:<10}", c.name), style),
                    Span::styled(format!(" {}", c.help), theme::dim()),
                ])
            })
            .collect();
        f.render_widget(
            Paragraph::new(lines).block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(theme::faint()),
            ),
            r,
        );
    }

    match &app.overlay {
        Some(Overlay::Help) => draw_help(f, area),
        Some(Overlay::Picker(_)) => draw_picker(f, app, area),
        None => {}
    }
    info
}

fn draw_header(f: &mut Frame, app: &App, r: Rect) {
    let mut left = vec![
        Span::styled(" agentos ", theme::key()),
        Span::styled(app.workspace.clone(), theme::dim()),
    ];
    if let Some(b) = &app.branch {
        left.push(Span::styled(format!("  ⎇ {b}"), theme::dim()));
    }
    if let Some(s) = &app.session {
        let title = truncate(&s.title, 40);
        left.push(Span::styled(format!("  · {title}"), theme::faint()));
    }
    let (state, style) = match &app.phase {
        Phase::Starting => ("starting…".to_owned(), theme::dim()),
        _ if !app.approvals.is_empty() => (
            "◆ needs you".into(),
            Style::default()
                .fg(theme::WARN)
                .add_modifier(Modifier::BOLD),
        ),
        Phase::Ready => ("● ready".into(), Style::default().fg(theme::OK)),
        Phase::Running { since } => (
            format!("{} working {}s", spin(*since), since.elapsed().as_secs()),
            Style::default().fg(theme::WARN),
        ),
        Phase::Unavailable(_) => ("✕ no agent".into(), Style::default().fg(theme::ERR)),
    };
    let right = vec![
        Span::styled(state.clone(), style),
        Span::styled(format!("  {} ", app.model), theme::dim()),
    ];
    let right_w: usize = right.iter().map(|s| width(&s.content)).sum();
    let total = r.width as usize;
    // Narrow: drop the session title, then the branch, keeping a gap of 2.
    while left.len() > 2
        && left.iter().map(|s| width(&s.content)).sum::<usize>() + right_w + 2 > total
    {
        left.pop();
    }
    let left_w: usize = left.iter().map(|s| width(&s.content)).sum();
    let pad = total.saturating_sub(left_w + right_w).max(1);
    let mut spans = left;
    spans.push(Span::raw(" ".repeat(pad)));
    spans.extend(right);
    f.render_widget(Paragraph::new(Line::from(spans)), r);
}

fn draw_sidebar(f: &mut Frame, app: &mut App, r: Rect) {
    app.regions.sidebar = r;
    let w = r.width as usize;
    let mut lines = vec![
        Line::from(Span::styled(" Sessions", theme::bold())),
        Line::from(vec![
            Span::styled(" + New session", theme::accent()),
            Span::styled("  ^N", theme::faint()),
        ]),
        Line::default(),
    ];
    app.regions.sidebar_new = Some(Rect {
        x: r.x,
        y: r.y + 1,
        width: r.width,
        height: 1,
    });
    if app.sessions_off.is_some() {
        lines.push(Line::styled(" sessions unavailable", theme::dim()));
    } else if app.sessions.is_empty() {
        lines.push(Line::styled(" no sessions yet", theme::dim()));
    }
    let now = now_ms();
    let current = app.session.as_ref().map(|s| s.id);
    for s in &app.sessions {
        if lines.len() + 2 > r.height as usize {
            break;
        }
        let is_current = Some(s.id) == current;
        let title = if s.title.trim().is_empty() {
            "(untitled)"
        } else {
            s.title.trim()
        };
        let mark = if is_current { "● " } else { "  " };
        let style = if is_current {
            theme::bold().fg(theme::ACCENT)
        } else {
            Style::default()
        };
        lines.push(Line::from(vec![
            Span::styled(format!(" {mark}"), theme::accent()),
            Span::styled(
                truncate(&title.replace('\n', " "), w.saturating_sub(4)),
                style,
            ),
        ]));
        lines.push(Line::styled(
            format!(
                "   {} · {} msgs",
                ago(now, s.updated_at_ms),
                s.message_count
            ),
            theme::faint(),
        ));
    }
    f.render_widget(Paragraph::new(lines), r);
}

fn draw_transcript(f: &mut Frame, app: &mut App, r: Rect, text_w: usize) -> FrameInfo {
    let area = Rect {
        x: r.x + 1,
        width: (text_w as u16 + 2).min(r.width.saturating_sub(1)),
        ..r
    };
    app.regions.transcript = area;
    let rendered = app.transcript.render(area.width as usize);
    let total = rendered.lines.len();
    let h = area.height as usize;

    if let Some(top) = app.hold_top.take() {
        // Keep the same first row after a tool was expanded or collapsed.
        app.scroll = total.saturating_sub(h + top);
    } else if app.scroll > 0 && total > app.last_total {
        // Hold the view still while scrolled up and new rows arrive.
        app.scroll += total - app.last_total;
    }
    app.last_total = total;
    let max_scroll = total.saturating_sub(h);
    app.scroll = app.scroll.min(max_scroll);
    let top = total.saturating_sub(h + app.scroll);

    if total == 0 {
        draw_welcome(f, app, area);
        return FrameInfo { top: 0, rendered };
    }

    let visible: Vec<Line> = rendered.lines[top..(top + h).min(total)].to_vec();
    f.render_widget(Paragraph::new(visible), area);

    // Selection highlight.
    if let Some(sel) = app.selection {
        let (a, b) = sel.ordered();
        let buf = f.buffer_mut();
        for row in a.0.max(top)..=b.0.min(top + h.saturating_sub(1)) {
            let y = area.y + (row - top) as u16;
            let from = if row == a.0 { a.1 } else { 0 };
            let to = if row == b.0 { b.1 } else { area.width as usize };
            for x in from..to.min(area.width as usize) {
                if let Some(cell) = buf.cell_mut((area.x + x as u16, y)) {
                    // Image cells carry the image id in their color.
                    if !cell.symbol().starts_with('\u{10EEEE}') {
                        cell.modifier.insert(Modifier::REVERSED);
                    }
                }
            }
        }
    }

    if app.scroll > 0 {
        let below = app.scroll;
        let label = format!(" ↓ {below} more rows · click or Ctrl+End ");
        let w = width(&label) as u16;
        let jr = Rect {
            x: area.x + area.width.saturating_sub(w + 1),
            y: area.y + area.height - 1,
            width: w,
            height: 1,
        };
        f.render_widget(Clear, jr);
        f.render_widget(
            Paragraph::new(Span::styled(
                label,
                Style::default()
                    .fg(theme::ACCENT)
                    .add_modifier(Modifier::REVERSED),
            )),
            jr,
        );
        app.regions.jump = Some(jr);
    }
    FrameInfo { top, rendered }
}

fn draw_welcome(f: &mut Frame, app: &App, r: Rect) {
    let mut lines = vec![
        Line::default(),
        Line::from(vec![
            Span::styled("  agentos", theme::key()),
            Span::styled("  chat with your coding agent", theme::dim()),
        ]),
        Line::default(),
    ];
    match &app.phase {
        Phase::Unavailable(why) => {
            lines.extend(wrap(
                &[Span::styled(why.clone(), Style::default().fg(theme::ERR))],
                r.width as usize,
                &[Span::raw("  ✕ ")],
                &[Span::raw("    ")],
            ));
            lines.push(Line::default());
        }
        Phase::Starting => {
            lines.push(Line::styled(
                "  starting the agent and connecting tools…",
                theme::dim(),
            ));
            lines.push(Line::default());
        }
        _ => {}
    }
    for (k, v) in [
        ("Enter", "send   ·   Shift+Enter or Ctrl+J for a new line"),
        ("Esc", "stop the answer while it runs"),
        ("/", "commands: /model /sessions /new /copy /help"),
        ("Shift+Tab", "auto-approve tool calls on or off"),
        (
            "drag",
            "select text to copy it   ·   click a tool row for details",
        ),
    ] {
        lines.push(Line::from(vec![
            Span::styled(format!("  {k:<10}"), theme::key()),
            Span::styled(v, theme::dim()),
        ]));
    }
    if let Some(why) = &app.sessions_off {
        lines.push(Line::default());
        lines.extend(wrap(
            &[Span::styled(
                format!("{why}. Each message starts a fresh conversation."),
                Style::default().fg(theme::WARN),
            )],
            r.width as usize,
            &[Span::raw("  ⚠ ")],
            &[Span::raw("    ")],
        ));
    }
    f.render_widget(Paragraph::new(lines), r);
}

/// The approval card body: what the tool wants to do, then the buttons.
fn approval_lines(a: &super::app::PendingApproval, w: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let inner = w.saturating_sub(2);
    let get = |k: &str| a.input.get(k).and_then(Value::as_str);
    let text = match a.tool.as_str() {
        "shell" => format!("$ {}", get("command").unwrap_or("")),
        "edit_file" | "write_file" | "read_file" => get("path").unwrap_or("").to_owned(),
        "git_commit" => format!("commit: {}", get("message").unwrap_or("")),
        _ => serde_json::to_string_pretty(&a.input).unwrap_or_default(),
    };
    for l in text.lines().take(8) {
        out.extend(wrap(
            &[Span::styled(l.to_owned(), theme::bold())],
            inner,
            &[Span::raw(" ")],
            &[Span::raw(" ")],
        ));
    }
    if a.tool == "write_file" {
        let content = get("content").unwrap_or("");
        let n = content.lines().count();
        for l in content.lines().take(6) {
            out.push(Line::from(Span::styled(
                truncate(&format!(" + {l}"), inner),
                Style::default().fg(theme::ADD),
            )));
        }
        if n > 6 {
            out.push(Line::from(Span::styled(
                format!("   … {} more lines", n - 6),
                theme::faint(),
            )));
        }
    }
    if a.tool == "edit_file" {
        for (k, mark, color) in [
            ("old_string", "- ", theme::DEL),
            ("new_string", "+ ", theme::ADD),
        ] {
            for l in get(k).unwrap_or("").lines().take(6) {
                out.push(Line::from(Span::styled(
                    truncate(&format!(" {mark}{l}"), inner),
                    Style::default().fg(color),
                )));
            }
        }
    }
    out.push(Line::default());
    out.push(Line::from(vec![
        Span::styled(" y ", theme::key().add_modifier(Modifier::REVERSED)),
        Span::raw(" allow   "),
        Span::styled(" a ", theme::key().add_modifier(Modifier::REVERSED)),
        Span::raw(format!(
            " always allow {}   ",
            truncate(&a.always_label, 24)
        )),
        Span::styled(
            " n ",
            Style::default()
                .fg(theme::ERR)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
        Span::raw(" deny"),
    ]));
    out
}

fn draw_card(f: &mut Frame, app: &mut App, r: Rect, lines: Vec<Line<'static>>) {
    let a = app
        .approvals
        .front()
        .expect("card drawn for a pending approval");
    let more = match app.approvals.len() {
        1 => String::new(),
        n => format!(" · {} more waiting", n - 1),
    };
    let title = format!(" {} wants to run · {}{more} ", a.tool, a.risk);
    // Button hit areas on the last row, matching approval_lines.
    let y = r.y + r.height.saturating_sub(2);
    let x = r.x + 1;
    let always = 4 + width(&format!(
        " always allow {}   ",
        truncate(&a.always_label, 24)
    )) as u16;
    app.regions.buttons = vec![
        (
            Rect {
                x,
                y,
                width: 10,
                height: 1,
            },
            Answer::Allow,
        ),
        (
            Rect {
                x: x + 11,
                y,
                width: always,
                height: 1,
            },
            Answer::Always,
        ),
        (
            Rect {
                x: x + 11 + always,
                y,
                width: 8,
                height: 1,
            },
            Answer::Deny,
        ),
    ];
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(theme::WARN))
                .title(Span::styled(
                    title,
                    Style::default()
                        .fg(theme::WARN)
                        .add_modifier(Modifier::BOLD),
                )),
        ),
        r,
    );
}

fn draw_composer(
    f: &mut Frame,
    app: &mut App,
    r: Rect,
    layout: super::composer::Layout,
    rows: u16,
) {
    app.regions.composer = r;
    let blocked = !app.approvals.is_empty() || app.overlay.is_some();
    let border = if blocked {
        theme::faint()
    } else if app.running() {
        Style::default().fg(theme::WARN)
    } else {
        theme::accent()
    };
    let title = match &app.phase {
        _ if !app.approvals.is_empty() => " answer the tool call above ".to_owned(),
        Phase::Running { .. } => " Enter queues a message · Esc stops ".to_owned(),
        _ => " message ".to_owned(),
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border)
        .title(Span::styled(title, border));
    if app.auto_approve {
        block = block.title_top(
            Line::from(Span::styled(
                " auto-approve on ",
                Style::default().fg(theme::WARN),
            ))
            .right_aligned(),
        );
    }
    let inner = block.inner(r);
    f.render_widget(block, r);
    let text_area = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(1),
        ..inner
    };
    // Scroll the input so the cursor row stays visible.
    let first = layout.cursor_row.saturating_sub(rows as usize - 1);
    app.regions.composer_text = text_area;
    app.regions.composer_first = first;
    if app.composer.is_empty() {
        let hint = match &app.phase {
            _ if blocked => "",
            Phase::Starting => "starting… you can type already",
            Phase::Unavailable(_) => "no agent: pick a model with /model",
            _ => "Ask anything · / for commands",
        };
        f.render_widget(
            Paragraph::new(Span::styled(
                hint,
                theme::faint().add_modifier(Modifier::ITALIC),
            )),
            text_area,
        );
        if !blocked {
            f.set_cursor_position((text_area.x, text_area.y));
        }
        return;
    }
    let selection = app.composer.selection();
    let end = (first + rows as usize).min(layout.rows.len());
    let lines: Vec<Line> = (first..end)
        .map(|i| {
            let row = &layout.rows[i];
            let start = layout.starts[i];
            match selection {
                Some((a, b)) if a < start + row.len() && b > start => {
                    // Split the row into before, selected and after.
                    let from = a.saturating_sub(start).min(row.len());
                    let to = (b - start).min(row.len());
                    Line::from(vec![
                        Span::raw(row[..from].to_owned()),
                        Span::styled(
                            row[from..to].to_owned(),
                            Style::default().add_modifier(Modifier::REVERSED),
                        ),
                        Span::raw(row[to..].to_owned()),
                    ])
                }
                _ => Line::raw(row.clone()),
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), text_area);
    if !blocked {
        f.set_cursor_position((
            text_area.x + layout.cursor_col as u16,
            text_area.y + (layout.cursor_row - first) as u16,
        ));
    }
}

fn draw_footer(f: &mut Frame, app: &App, r: Rect) {
    let keys: &[(&str, &str)] = if !app.approvals.is_empty() {
        &[
            ("y", "allow"),
            ("a", "always"),
            ("n", "deny"),
            ("⇧Tab", "auto-approve"),
        ]
    } else if app.overlay.is_some() {
        &[("↑↓", "choose"), ("Enter", "open"), ("Esc", "close")]
    } else if app.running() {
        &[
            ("Esc", "stop"),
            ("Enter", "queue"),
            ("^O", "tool details"),
            ("PgUp", "scroll"),
        ]
    } else {
        &[
            ("Enter", "send"),
            ("/", "commands"),
            ("^P", "sessions"),
            ("^O", "tool details"),
            ("⇧Tab", "auto-approve"),
            ("F1", "help"),
        ]
    };
    let mut left: Vec<Span> = vec![Span::raw(" ")];
    if let Some((t, _)) = &app.toast {
        left.push(Span::styled(t.clone(), Style::default().fg(theme::OK)));
    } else if app.quit_armed.is_some() {
        left.push(Span::styled(
            "press Ctrl+C again to quit",
            Style::default().fg(theme::WARN),
        ));
    } else {
        // Only whole hints: drop the ones that do not fit.
        let mut used = 1;
        for (k, v) in keys {
            let hint = format!(" {v}   ");
            let w = width(k) + width(&hint);
            if used + w > r.width as usize {
                break;
            }
            used += w;
            left.push(Span::styled(*k, theme::key()));
            left.push(Span::styled(hint, theme::dim()));
        }
    }
    let mut right = String::new();
    if app.context_tokens > 0 {
        right = format!(
            "context {} · session {} tokens ",
            tokens(app.context_tokens),
            tokens(app.session_tokens)
        );
    }
    let lw: usize = left.iter().map(|s| width(&s.content)).sum();
    let total = r.width as usize;
    if lw + width(&right) > total {
        right.clear();
    }
    let pad = total.saturating_sub(lw + width(&right));
    left.push(Span::raw(" ".repeat(pad)));
    left.push(Span::styled(right, theme::faint()));
    f.render_widget(Paragraph::new(Line::from(left)), r);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn draw_help(f: &mut Frame, area: Rect) {
    let rows: &[(&str, &str)] = &[
        ("Enter", "send (queues while an answer runs)"),
        ("Shift+Enter, Ctrl+J, \\ Enter", "new line"),
        ("Esc", "stop the running answer"),
        ("Ctrl+C", "copy selection, clear, stop, or quit (twice)"),
        ("Shift+arrows, drag in input", "select in the input"),
        ("Ctrl+X / Ctrl+Z / Ctrl+Shift+Z", "cut / undo / redo"),
        ("Ctrl+D", "quit when the input is empty"),
        ("↑ ↓", "move in the input, then history"),
        ("PgUp PgDn, wheel", "scroll the conversation"),
        ("Ctrl+Home / Ctrl+End", "top / latest"),
        ("drag", "select text; it is copied on release"),
        (
            "double / triple click",
            "copy a word or path / a whole line",
        ),
        ("click a tool row", "show or hide its input and output"),
        ("Ctrl+O", "show or hide all tool details"),
        ("Shift+Tab", "auto-approve tool calls on or off"),
        (
            "Ctrl+V, paste or drop a file",
            "attach an image to the message",
        ),
        ("Ctrl+N / Ctrl+P", "new session / open a session"),
        ("Ctrl+B", "show or hide the sessions sidebar"),
        (
            "Ctrl+A E U K W",
            "line start, end, delete to start, end, word",
        ),
    ];
    let mut lines = vec![Line::default()];
    for (k, v) in rows {
        lines.push(Line::from(vec![
            Span::styled(format!("  {k:<32}"), theme::key()),
            Span::styled(*v, Style::default()),
        ]));
    }
    lines.push(Line::default());
    for c in COMMANDS {
        lines.push(Line::from(vec![
            Span::styled(format!("  {:<32}", c.name), theme::accent()),
            Span::styled(c.help, theme::dim()),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::styled("  any key closes", theme::faint()));
    let r = centered(area, 86, lines.len() as u16 + 2);
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(theme::accent())
                .title(" keys and commands "),
        ),
        r,
    );
}

fn draw_picker(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(Overlay::Picker(p)) = &app.overlay else {
        return;
    };
    let rows = (p.visible().len().max(1) as u16 + 4).max(8);
    let r = centered(area, 76, rows.min(area.height.saturating_sub(4)).min(24));
    f.render_widget(Clear, r);
    let title = match p.kind {
        PickerKind::Sessions => " open a session ",
        PickerKind::Models => " switch model ",
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::accent())
        .title(title);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let query = Line::from(vec![
        Span::styled(" › ", theme::key()),
        Span::raw(p.query.clone()),
        Span::styled(
            if p.query.is_empty() {
                match p.kind {
                    PickerKind::Sessions => "type to filter",
                    PickerKind::Models => "type to filter, or type provider/model",
                }
            } else {
                ""
            },
            theme::faint(),
        ),
    ]);
    f.render_widget(Paragraph::new(query), Rect { height: 1, ..inner });
    f.set_cursor_position((inner.x + 3 + width(&p.query) as u16, inner.y));
    let list = Rect {
        y: inner.y + 2,
        height: inner.height.saturating_sub(2),
        ..inner
    };
    let visible = p.visible();
    let h = list.height as usize;
    let first = p.selected.saturating_sub(h.saturating_sub(1));
    let mut lines = Vec::new();
    if p.loading && visible.is_empty() {
        lines.push(Line::styled(" loading…", theme::dim()));
    } else if visible.is_empty() {
        lines.push(Line::styled(" nothing matches", theme::dim()));
    }
    let w = list.width as usize;
    for (row, &i) in visible.iter().enumerate().skip(first).take(h) {
        let it = &p.items[i];
        let sel = row == p.selected;
        let detail_w = width(&it.detail);
        let label = truncate(&it.label.replace('\n', " "), w.saturating_sub(detail_w + 5));
        let pad = w.saturating_sub(width(&label) + detail_w + 4);
        let style = if sel {
            theme::key().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        lines.push(Line::from(vec![
            Span::styled(if sel { " ▸ " } else { "   " }, theme::key()),
            Span::styled(label, style),
            Span::raw(" ".repeat(pad)),
            Span::styled(it.detail.clone(), theme::dim()),
            Span::raw(" "),
        ]));
    }
    f.render_widget(Paragraph::new(lines), list);
    app.regions.picker_list = list;
    app.regions.picker_first = first;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::transcript::{Entry, Tool, ToolStatus};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    fn screen(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| {
            draw(f, app);
        })
        .unwrap();
        let buf = t.backend().buffer().clone();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn sample() -> App {
        let mut app = App::new(
            "~/Project/app".into(),
            Some("main".into()),
            "opencode/glm-5.3".into(),
            None,
        );
        app.agent_ready(Ok("opencode/glm-5.3".into()));
        let id = agentos::SessionId::from_uuid(uuid::Uuid::now_v7());
        app.set_sessions(vec![agentos::session::SessionSummary {
            id,
            title: "Fix the parser newline bug".into(),
            created_at_ms: now_ms() - 3_600_000,
            updated_at_ms: now_ms() - 120_000,
            message_count: 8,
        }]);
        app.session = app.sessions.first().cloned();
        app.transcript
            .push(Entry::User("fix the failing test in parser.rs".into()));
        app.transcript.push(Entry::Assistant {
            text: String::new(),
            label: Some("glm-5.3".into()),
        });
        app.transcript.push(Entry::Tool(Tool {
            id: "1".into(),
            name: "read_file".into(),
            input: json!({"path": "src/parser.rs"}),
            status: ToolStatus::Done,
            started: None,
            duration_ms: Some(12),
            error: None,
            output: None,
            expanded: false,
        }));
        app.transcript.push(Entry::Assistant {
            text: "The test expects a **trailing newline**. Fixed in `parse_line`:\n\n```rust\nfn parse_line() {}\n```".into(),
            label: None,
        });
        app.transcript.push(Entry::Footer {
            text: "✓ done in 4.1s · 1 tool · 2 turns · 3.2k tokens".into(),
            ok: true,
        });
        app
    }

    #[test]
    fn wide_screen_shows_sidebar_and_conversation() {
        let mut app = sample();
        let s = screen(&mut app, 130, 24);
        if std::env::var("SHOW").is_ok() {
            println!("{}", s.join("\n"));
        }
        assert!(s[1].starts_with(" Sessions"));
        assert!(s.iter().any(|l| l.contains("● Fix the parser newline bug")));
        assert!(s.iter().any(|l| l.contains("❯ fix the failing test")));
        assert!(
            s.iter()
                .any(|l| l.contains("✓ read_file  src/parser.rs") && l.ends_with("12ms"))
        );
        assert!(s[0].contains("● ready") && s[0].contains("opencode/glm-5.3"));
    }

    #[test]
    fn narrow_screen_hides_sidebar_and_keeps_header_gap() {
        let mut app = sample();
        let s = screen(&mut app, 60, 20);
        if std::env::var("SHOW").is_ok() {
            println!("{}", s.join("\n"));
        }
        assert!(!s.iter().any(|l| l.contains("Sessions")));
        assert!(s[0].contains("  ● ready"), "{}", s[0]);
        assert!(s.iter().all(|l| width(l) <= 60));
    }

    #[test]
    fn approval_card_shows_command_and_buttons() {
        let mut app = sample();
        app.approval_requested(crate::tui::app::PendingApproval {
            id: 1,
            tool: "shell".into(),
            input: json!({"command": "git commit -m 'fix'"}),
            risk: "runs a program".into(),
            always_label: "shell: git".into(),
        });
        let s = screen(&mut app, 90, 24);
        if std::env::var("SHOW").is_ok() {
            println!("{}", s.join("\n"));
        }
        assert!(
            s.iter()
                .any(|l| l.contains("shell wants to run · runs a program"))
        );
        assert!(s.iter().any(|l| l.contains("$ git commit -m 'fix'")));
        assert!(s.iter().any(|l| l.contains("always allow shell: git")));
        assert_eq!(app.regions.buttons.len(), 3);
    }
}
