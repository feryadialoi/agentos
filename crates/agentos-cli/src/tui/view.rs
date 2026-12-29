//! Drawing. Layout, top to bottom: the conversation card, queued
//! messages, the approval card, the input card and a status line.
//! Overlays (pickers, help) draw on top.

use std::time::Instant;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use serde_json::Value;

use super::app::{Answer, App, COMMANDS, Overlay, Phase, PickerKind, Selection, tokens};
use super::theme;
use super::transcript::Rendered;
use super::wrap::{truncate, width, wrap};

/// What the event loop needs from the last frame for mouse handling.
pub struct FrameInfo {
    pub top: usize,
    pub rendered: Rendered,
    /// Everything as it was drawn, to copy text from outside the
    /// conversation.
    pub screen: Buffer,
}

/// The rows of `area` as text.
pub fn screen_lines(screen: &Buffer, area: Rect) -> Vec<Line<'static>> {
    let area = area.intersection(screen.area);
    (area.top()..area.bottom())
        .map(|y| {
            let mut row = String::new();
            let mut x = area.left();
            while x < area.right() {
                let symbol = screen[(x, y)].symbol();
                row.push_str(symbol);
                // A wide character covers the next cell too.
                x += width(symbol).max(1) as u16;
            }
            Line::raw(row)
        })
        .collect()
}

const MAX_TEXT: usize = 120;
const SPINNER: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];

fn spin(since: Instant) -> &'static str {
    SPINNER[(since.elapsed().as_millis() / 120) as usize % SPINNER.len()]
}

pub fn draw(f: &mut Frame, app: &mut App) -> FrameInfo {
    let area = f.area();
    app.regions.buttons.clear();
    app.regions.jump = None;
    app.regions.texts.clear();

    // Panels are rounded cards with their title in the top border, as in
    // CodeOS: the conversation card, the input card under it, and one
    // status line at the bottom. Sessions open from Ctrl+P.
    let [body, status] = Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(area);
    let main = body;
    // Text sits one column inside a card's border; cards stack with no
    // gap between them, as CodeOS's panels do.
    let text_w = (main.width.saturating_sub(4) as usize).min(MAX_TEXT);
    let comp_cols = text_w.max(10);
    app.composer_cols = comp_cols;
    // Input box height follows its text, up to 8 rows.
    let comp_layout = app.composer.layout(comp_cols);
    let comp_rows = comp_layout.rows.len().clamp(1, 8) as u16;

    let card = app.approvals.front().map(|a| approval_lines(a, text_w));
    let card_h = card.as_ref().map(|l| l.len() as u16 + 2).unwrap_or(0);
    let chips_h = u16::from(!app.attachments.is_empty());
    let queue_h = app.queue.len().min(3) as u16 + chips_h;

    let rows = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(queue_h),
        Constraint::Length(card_h),
        Constraint::Length(comp_rows + 2),
    ])
    .split(main);

    let (top, rendered) = draw_transcript(f, app, rows[0], text_w);

    let lower_x = main.x;
    let lower_w = main.width;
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
                ..rows[1]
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
                ..rows[2]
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
            ..rows[3]
        },
        comp_layout,
        comp_rows,
    );
    draw_status(f, app, status);
    app.regions.texts.push(status);

    // Slash command popup above the input box.
    let matches = app.slash_matches();
    if !matches.is_empty() && app.overlay.is_none() {
        let h = matches.len() as u16 + 2;
        let y = rows[3].y.saturating_sub(h);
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

    match &mut app.overlay {
        Some(Overlay::Help(scroll)) => *scroll = draw_help(f, area, *scroll),
        Some(Overlay::Picker(_)) => draw_picker(f, app, area),
        None => {}
    }
    let screen = f.buffer_mut().clone();
    if let Some((area, sel)) = app.screen_selection {
        highlight(f, area, 0, sel);
    }
    FrameInfo {
        top,
        rendered,
        screen,
    }
}

/// Marks a selection of the rows shown in `area`, the first of which is row
/// `top`.
fn highlight(f: &mut Frame, area: Rect, top: usize, sel: Selection) {
    let (a, b) = sel.ordered();
    let last = top + (area.height as usize).saturating_sub(1);
    let buf = f.buffer_mut();
    for row in a.0.max(top)..=b.0.min(last) {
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

/// A rounded card with its title set into the top border, as in CodeOS.
fn card(title: &str, focused: bool) -> Block<'static> {
    let border = if focused {
        Style::default().fg(theme::FOCUS)
    } else {
        theme::dim()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border);
    if title.is_empty() {
        return block;
    }
    block.title(Span::styled(
        format!(" {title} "),
        if focused {
            theme::bold().fg(theme::FOCUS)
        } else {
            theme::dim().add_modifier(Modifier::BOLD)
        },
    ))
}

/// Draws the conversation and returns its rows and the first one shown.
fn draw_transcript(f: &mut Frame, app: &mut App, r: Rect, text_w: usize) -> (usize, Rendered) {
    let title = app
        .session
        .as_ref()
        .map(|s| s.title.lines().next().unwrap_or("").trim().to_owned())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "new chat".to_owned());
    let title = truncate(
        &title,
        (r.width as usize).saturating_sub(width(&app.model) + 12),
    );
    let block = card(&title, false).title_top(
        Line::from(Span::styled(format!(" {} ", app.model), theme::dim())).right_aligned(),
    );
    let inner = block.inner(r);
    f.render_widget(block, r);
    // As in CodeOS: text starts on the first row, one column in from the
    // border.
    let area = Rect {
        x: inner.x + 1,
        width: (text_w as u16).min(inner.width.saturating_sub(2)),
        ..inner
    };
    app.regions.transcript = area;
    let mut rendered = app.transcript.render(area.width as usize);
    if !rendered.lines.is_empty() {
        // The header leads the conversation. Its rows belong to no entry,
        // so a click on them toggles nothing.
        let header = header_lines(app);
        rendered
            .owner
            .splice(0..0, std::iter::repeat_n(usize::MAX, header.len()));
        rendered.lines.splice(0..0, header);
    }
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
        app.regions.texts.push(area);
        return (0, rendered);
    }

    let visible: Vec<Line> = rendered.lines[top..(top + h).min(total)].to_vec();
    f.render_widget(Paragraph::new(visible), area);

    // Selection highlight.
    if let Some(sel) = app.selection {
        highlight(f, area, top, sel);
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
    (top, rendered)
}

/// The header at the top of every conversation, as in Claude Code: the
/// AgentOS mark, then the name and version, the model and the folder.
/// It scrolls up with the messages. A blank row follows it.
pub(super) fn header_lines(app: &App) -> Vec<Line<'static>> {
    let mut place = app.workspace.clone();
    if let Some(b) = &app.branch {
        place.push_str(&format!(" · {b}"));
    }
    let text = [
        vec![
            Span::styled("AgentOS", theme::bold()),
            Span::styled(format!(" {}", crate::VERSION), theme::dim()),
        ],
        vec![Span::styled(app.model.clone(), theme::dim())],
        vec![Span::styled(place, theme::dim())],
    ];
    let mut lines: Vec<Line<'static>> = icon_rows()
        .into_iter()
        .zip(text)
        .map(|(mut spans, rest)| {
            spans.push(Span::raw("  "));
            spans.extend(rest);
            Line::from(spans)
        })
        .collect();
    lines.push(Line::default());
    lines
}

/// The AgentOS mark: a small terminal window, blue title bar over a black
/// body, with a cyan prompt and cursor. Drawn on a pixel grid of 10 by 6;
/// each cell holds two pixels stacked with a half block, so pixels are
/// square. Colors come from the terminal's own palette.
const ICON: [&str; 6] = [
    "bbbbbbbbbb",
    "gggggggggg",
    "gcgggggggg",
    "ggcggggggg",
    "gcgggccggg",
    "gggggggggg",
];

fn icon_rows() -> Vec<Vec<Span<'static>>> {
    // Bright blue over black with a bright cyan prompt: the plain blue,
    // cyan and dark gray read muddy as a filled shape.
    let color = |p: u8| match p {
        b'b' => Some(Color::LightBlue),
        b'g' => Some(Color::Black),
        b'c' => Some(Color::LightCyan),
        _ => None,
    };
    ICON.chunks(2)
        .map(|pair| {
            let (top, bottom) = (pair[0].as_bytes(), pair[1].as_bytes());
            top.iter()
                .zip(bottom)
                .map(|(&t, &b)| match (color(t), color(b)) {
                    (Some(t), Some(b)) if t == b => Span::styled("█", Style::default().fg(t)),
                    (Some(t), Some(b)) => Span::styled("▀", Style::default().fg(t).bg(b)),
                    (Some(t), None) => Span::styled("▀", Style::default().fg(t)),
                    (None, Some(b)) => Span::styled("▄", Style::default().fg(b)),
                    (None, None) => Span::raw(" "),
                })
                .collect()
        })
        .collect()
}

fn draw_welcome(f: &mut Frame, app: &App, r: Rect) {
    // Same column as messages: no indent of its own.
    let mut lines = header_lines(app);
    match &app.phase {
        Phase::Unavailable(why) => {
            lines.extend(wrap(
                &[Span::styled(why.clone(), Style::default().fg(theme::ERR))],
                r.width as usize,
                &[Span::raw("✕ ")],
                &[Span::raw("  ")],
            ));
            lines.push(Line::default());
        }
        Phase::Starting => {
            lines.push(Line::styled(
                "starting the agent and connecting tools…",
                theme::dim(),
            ));
            lines.push(Line::default());
        }
        _ => {}
    }
    for (k, v) in [
        ("Enter", "send   ·   Shift+Enter or Ctrl+J for a new line"),
        ("Esc", "stop the answer while it runs"),
        ("/", "commands: /model /sessions /new /copy"),
        ("/help", "every key and command"),
        ("Shift+Tab", "auto-approve tool calls on or off"),
        (
            "drag",
            "select text to copy it   ·   click a tool row for details",
        ),
    ] {
        lines.push(Line::from(vec![
            Span::styled(format!("{k:<10}"), theme::key()),
            Span::styled(v, theme::dim()),
        ]));
    }
    if let Some(why) = &app.sessions_off {
        lines.push(Line::default());
        lines.extend(wrap(
            &[Span::styled(
                format!("This chat is not saved: {why}."),
                Style::default().fg(theme::WARN),
            )],
            r.width as usize,
            &[Span::raw("⚠ ")],
            &[Span::raw("  ")],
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
    // What is cut off is said, so nobody allows lines they did not see.
    let more = |out: &mut Vec<Line<'static>>, lines: usize, shown: usize| {
        if lines > shown {
            let rest = lines - shown;
            let s = if rest == 1 { "" } else { "s" };
            out.push(Line::from(Span::styled(
                format!("   … {rest} more line{s}"),
                Style::default().fg(theme::WARN),
            )));
        }
    };
    more(&mut out, text.lines().count(), 8);
    let changes: &[(&str, &str, Color)] = match a.tool.as_str() {
        "write_file" => &[("content", "+ ", theme::ADD)],
        "edit_file" => &[
            ("old_string", "- ", theme::DEL),
            ("new_string", "+ ", theme::ADD),
        ],
        _ => &[],
    };
    for (k, mark, color) in changes {
        let content = get(k).unwrap_or("");
        for l in content.lines().take(6) {
            out.push(Line::from(Span::styled(
                truncate(&format!(" {mark}{l}"), inner),
                Style::default().fg(*color),
            )));
        }
        more(&mut out, content.lines().count(), 6);
    }
    for warning in &a.warnings {
        out.extend(wrap(
            &[Span::styled(
                warning.clone(),
                Style::default().fg(theme::WARN),
            )],
            inner,
            &[Span::raw(" ")],
            &[Span::raw(" ")],
        ));
    }
    out.push(Line::default());
    let mut buttons = vec![
        Span::styled(" y ", theme::key().add_modifier(Modifier::REVERSED)),
        Span::raw(" allow   "),
    ];
    if let Some(always) = always_text(a) {
        buttons.push(Span::styled(
            " a ",
            theme::key().add_modifier(Modifier::REVERSED),
        ));
        buttons.push(Span::raw(always));
    }
    buttons.extend([
        Span::styled(
            " n ",
            Style::default()
                .fg(theme::ERR)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
        Span::raw(" deny"),
    ]);
    out.push(Line::from(buttons));
    out
}

/// The words of the "always" button, for a call that may be allowed for good.
fn always_text(a: &super::app::PendingApproval) -> Option<String> {
    let covers = a.always.as_ref()?;
    Some(format!(" always allow {}   ", truncate(covers, 36)))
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
    // 3 for the key, then the words with the gap after them.
    let always = always_text(a).map_or(0, |text| 3 + width(&text) as u16);
    let mut buttons = vec![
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
                x: x + 12,
                y,
                width: always,
                height: 1,
            },
            Answer::Always,
        ),
        (
            Rect {
                x: x + 12 + always,
                y,
                width: 8,
                height: 1,
            },
            Answer::Deny,
        ),
    ];
    buttons.retain(|(area, _)| area.width > 0);
    app.regions.buttons = buttons;
    app.regions.texts.push(r.inner(Margin::new(1, 1)));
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
    // The input is where typing goes, so it is the focused card.
    let block = card("", !blocked);
    let inner = block.inner(r);
    f.render_widget(block, r);
    // The same one column as the conversation, so their text lines up.
    let text_area = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(2),
        ..inner
    };
    // Scroll the input so the cursor row stays visible.
    let first = layout.cursor_row.saturating_sub(rows as usize - 1);
    app.regions.composer_text = text_area;
    app.regions.composer_first = first;
    if app.composer.is_empty() {
        let hint = match &app.phase {
            _ if !app.approvals.is_empty() => "answer the tool call above first",
            _ if blocked => "",
            Phase::Starting => "starting… you can type already",
            Phase::Unavailable(_) => "no agent: pick a model with /model",
            Phase::Running { .. } => "working… Esc stops it, or type to queue a message",
            _ => "Ask anything   (/ for commands)",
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

/// The bottom line, as in CodeOS: a state badge, where you are (or a
/// message), and on the right the help key and token use.
fn draw_status(f: &mut Frame, app: &App, r: Rect) {
    let (badge, color) = match &app.phase {
        Phase::Starting => ("starting".to_owned(), theme::DIM),
        _ if !app.approvals.is_empty() => ("needs you".to_owned(), theme::WARN),
        Phase::Ready => ("ready".to_owned(), theme::OK),
        Phase::Running { since } => (
            format!("{} working {}s", spin(*since), since.elapsed().as_secs()),
            theme::WARN,
        ),
        Phase::Unavailable(_) => ("no agent".to_owned(), theme::ERR),
    };
    // The badge starts at column 0, under the cards' left border.
    let mut left: Vec<Span> = vec![
        Span::styled(
            format!(" {badge} "),
            Style::default()
                .fg(color)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
        Span::raw("  "),
    ];
    if let Some((t, _)) = &app.toast {
        left.push(Span::styled(t.clone(), Style::default().fg(theme::OK)));
    } else if app.quit_armed.is_some() {
        left.push(Span::styled(
            "press Ctrl+C again to quit",
            Style::default().fg(theme::WARN),
        ));
    } else if app.auto_approve {
        left.push(Span::styled(
            "auto-approve is on: only risky calls ask",
            Style::default().fg(theme::WARN),
        ));
    } else {
        let mut place = app.workspace.clone();
        if let Some(b) = &app.branch {
            place.push_str(&format!(" · {b}"));
        }
        left.push(Span::styled(place, theme::dim()));
    }
    let mut right = Vec::new();
    if app.context_tokens > 0 {
        right.push(Span::styled(
            format!(
                "context {} · session {} tokens",
                tokens(app.context_tokens),
                tokens(app.session_tokens)
            ),
            theme::dim(),
        ));
    }
    right.push(Span::raw(" "));
    let total = r.width as usize;
    let lw = |v: &Vec<Span>| v.iter().map(|s| width(&s.content)).sum::<usize>();
    // Narrow: drop the tokens.
    if lw(&left) + lw(&right) > total {
        right.clear();
    }
    let pad = total.saturating_sub(lw(&left) + lw(&right));
    left.push(Span::raw(" ".repeat(pad)));
    left.extend(right);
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

/// Draws the help from row `scroll` on, or the last row that makes sense,
/// and returns that row.
fn draw_help(f: &mut Frame, area: Rect, scroll: usize) -> usize {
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
        (
            "Ctrl+A E U K W",
            "line start, end, delete to start, end, word",
        ),
    ];
    let commands = COMMANDS
        .iter()
        .map(|c| (c.name, c.help, theme::accent(), theme::dim()));
    let keys = rows
        .iter()
        .map(|(k, v)| (*k, *v, theme::key(), Style::new()));
    let full = Rect {
        height: u16::MAX,
        ..area
    };
    let cols = centered(full, 86, u16::MAX).width.saturating_sub(2) as usize;
    let mut lines = Vec::new();
    for (name, help, name_style, help_style) in commands.chain(keys) {
        lines.extend(wrap(
            &[Span::styled(help, help_style)],
            cols,
            &[Span::styled(format!(" {name:<31}"), name_style)],
            &[Span::raw(" ".repeat(32))],
        ));
    }
    let r = centered(area, 86, lines.len() as u16 + 2);
    // Too low for all rows: the arrows and the wheel move through them.
    let hidden = lines
        .len()
        .saturating_sub(r.height.saturating_sub(2) as usize);
    let first = scroll.min(hidden);
    let foot = if hidden > 0 {
        " ↑ ↓ for more · any other key closes "
    } else {
        " any key closes "
    };
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(lines.split_off(first)).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(theme::accent())
                .title(" keys and commands ")
                .title_bottom(foot),
        ),
        r,
    );
    first
}

fn draw_picker(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(Overlay::Picker(p)) = &app.overlay else {
        return;
    };
    let rows = (p.visible().len().max(1) as u16 + 4).max(8);
    let r = centered(area, 76, rows.min(area.height.saturating_sub(4)).min(24));
    f.render_widget(Clear, r);
    let title = match p.kind {
        PickerKind::Sessions if app.sessions_off.is_some() => {
            " open a session (not saved, gone when agentos closes) "
        }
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
    use crate::tui::app::now_ms;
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
            duration_ms: Some(12),
            ..Tool::new(
                "1".into(),
                "read_file".into(),
                json!({"path": "src/parser.rs"}),
                ToolStatus::Done,
            )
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
    fn wide_screen_shows_conversation_card() {
        let mut app = sample();
        let s = screen(&mut app, 130, 24);
        if std::env::var("SHOW").is_ok() {
            println!("{}", s.join("\n"));
        }
        assert!(
            s[0].starts_with("╭ Fix the parser newline bug "),
            "{}",
            s[0]
        );
        assert!(s[0].contains("opencode/glm-5.3"));
        assert!(s.iter().any(|l| l.contains("fix the failing test")));
        assert!(
            s.iter()
                .any(|l| l.contains("✓ read_file  src/parser.rs") && l.contains("12ms"))
        );
        let last = s.last().expect("status line");
        assert!(last.contains(" ready ") && !last.contains("F1"), "{last}");
    }

    #[test]
    fn header_leads_the_conversation_and_the_welcome() {
        // A session: the header is the first rows, before the first message.
        let mut app = sample();
        let s = screen(&mut app, 130, 40);
        // The mark: title bar over the body, then the prompt and cursor.
        assert!(s[1].contains("▀▀▀▀▀▀▀▀▀▀  AgentOS "), "{}", s[1]);
        assert!(s[2].contains("█▀▀███████  "), "{}", s[2]);
        assert!(s[1].contains(crate::VERSION), "{}", s[1]);
        assert!(s[2].contains("opencode/glm-5.3"), "{}", s[2]);
        assert!(s[3].contains("█▀███▀▀███  "), "{}", s[3]);
        let first_msg = s.iter().position(|l| l.contains("● you")).expect("message");
        assert_eq!(first_msg, 5, "header, a blank row, then the messages");

        // A new chat: the same header above the key list.
        let mut app = App::new("~/p".into(), None, "m/x".into(), None);
        let s = screen(&mut app, 100, 20);
        assert!(s[1].contains("AgentOS"), "{}", s[1]);
        assert!(s[3].contains("~/p"), "{}", s[3]);
        assert!(s.iter().any(|l| l.contains("Enter     send")));
    }

    #[test]
    fn narrow_screen_fits() {
        let mut app = sample();
        let s = screen(&mut app, 60, 20);
        if std::env::var("SHOW").is_ok() {
            println!("{}", s.join("\n"));
        }
        assert!(s.last().expect("status").contains(" ready "));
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
            warnings: Vec::new(),
            always: Some("`git commit`".into()),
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
        let row = s
            .iter()
            .find(|l| l.contains("always allow `git commit`"))
            .expect("the buttons");
        // A click lands on the button that is drawn there.
        let under: Vec<String> = app
            .regions
            .buttons
            .iter()
            .map(|(r, _)| {
                let (x, w) = (r.x as usize, r.width as usize);
                row.chars().skip(x).take(w).collect::<String>()
            })
            .collect();
        let under: Vec<&str> = under.iter().map(|text| text.trim()).collect();
        assert_eq!(
            under,
            ["y  allow", "a  always allow `git commit`", "n  deny"]
        );
    }

    #[test]
    fn the_text_of_the_welcome_can_be_copied() {
        let why = Some("PostgreSQL: 你好 is down".to_owned());
        let mut app = App::new("~/p".into(), None, "m/x".into(), why);
        let mut t = Terminal::new(TestBackend::new(70, 26)).unwrap();
        let mut info = None;
        t.draw(|f| info = Some(draw(f, &mut app))).unwrap();
        let lines = screen_lines(&info.unwrap().screen, app.regions.texts[0]);
        let text: Vec<String> = lines.iter().map(crate::tui::wrap::line_text).collect();
        let row = text.iter().find(|row| row.contains("not saved")).unwrap();
        assert_eq!(
            row.trim_end(),
            "⚠ This chat is not saved: PostgreSQL: 你好 is down."
        );
    }

    #[test]
    fn a_risky_call_says_why_and_offers_no_always() {
        let mut app = sample();
        let command: Vec<String> = (1..=10).map(|n| format!("echo {n}")).collect();
        app.approval_requested(crate::tui::app::PendingApproval {
            id: 1,
            tool: "shell".into(),
            input: json!({"command": command.join("\n")}),
            risk: "runs a program".into(),
            warnings: vec!["Careful: runs as root.".into()],
            always: None,
        });
        let s = screen(&mut app, 90, 30).join("\n");
        assert!(s.contains("Careful: runs as root."), "{s}");
        assert!(s.contains("… 2 more lines"), "{s}");
        assert!(!s.contains("always allow"), "{s}");
        let offered: Vec<Answer> = app.regions.buttons.iter().map(|(_, a)| *a).collect();
        assert_eq!(offered, [Answer::Allow, Answer::Deny]);
    }
}
