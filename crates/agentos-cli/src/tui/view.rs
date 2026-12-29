//! Drawing. Layout, top to bottom: the conversation, queued messages, one
//! panel (the input, or the question about a tool call) and a status line.
//! Lists grow upwards out of the input; help and usage lie over it. There are
//! no boxes: a panel is a surface with a colored bar at its left.

use std::time::Instant;

use agentos_codemode::tools::EXECUTE_TOOL_NAME;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use serde_json::Value;

use super::app::{
    Answer, App, Overlay, Phase, PickerKind, SETTINGS, Selection, short_model, tokens,
};
use super::code::{self, Language};
use super::markdown::picture_rows;
use super::transcript::{NOBODY, Rendered};
use super::wrap::{truncate, width, wrap};
use super::{dragon, theme};
use crate::settings::Setting;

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

/// Wide enough for changes side by side.
const MAX_WIDTH: u16 = 164;
/// A narrower conversation has no room for the dragon.
const DRAGON_FROM: u16 = 46;
const SHIFT_TAB: &str = "next mode, or auto-approve on and off";
const SPINNER: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];

fn spin(since: Instant) -> &'static str {
    SPINNER[(since.elapsed().as_millis() / 120) as usize % SPINNER.len()]
}

pub fn draw(f: &mut Frame, app: &mut App) -> FrameInfo {
    let screen = f.area();
    app.regions.buttons.clear();
    app.regions.jump = None;
    app.regions.texts.clear();
    app.regions.commands = None;
    app.regions.chart = None;
    app.regions.dragon = None;
    app.regions.cursor = None;

    // A very wide window has everything in a column in its middle.
    let w = screen.width.min(MAX_WIDTH);
    let area = Rect {
        x: screen.x + (screen.width - w) / 2,
        width: w,
        ..screen
    };
    let [main, status] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    // Text of the conversation and of the panels starts in the same column.
    let text_w = main.width.saturating_sub(4).max(1) as usize;
    let comp_cols = text_w.max(10);
    app.composer_cols = comp_cols;

    // At the bottom is one panel: the question about a tool call, or the
    // input, which is as high as its text.
    let picking = matches!(app.overlay, Some(Overlay::Picker(_)));
    let comp_layout = app.composer.layout(comp_cols);
    let most = (main.height / 3).clamp(1, 8);
    let comp_rows = match picking {
        true => 1,
        false => (comp_layout.rows.len() as u16).clamp(1, most),
    };
    // An empty row above the input, instead of half of one, and one below
    // it, where there is room.
    let room = u16::from(main.height >= 20);
    let asked = app.approvals.front().filter(|_| !picking);
    let asked = asked.map(|a| {
        let waiting = app.approvals.len() - 1;
        approval_lines(a, waiting, text_w, main.height as usize)
    });
    let panel_h = match &asked {
        Some((lines, _)) => lines.len() as u16 + 2,
        None => comp_rows + 3 + room,
    };
    let chips_h = u16::from(!app.attachments.is_empty());
    let queue_h = app.queue.len().min(3) as u16 + chips_h;
    let [talk, _, queue, panel] = Layout::vertical([
        Constraint::Min(0),
        // The conversation does not touch the panel.
        Constraint::Length(room),
        Constraint::Length(queue_h),
        Constraint::Length(panel_h),
    ])
    .areas(main);

    let (top, rendered) = draw_transcript(f, app, talk);
    if queue_h > 0 {
        draw_queue(f, app, queue, text_w);
    }
    match asked {
        Some((lines, buttons)) => draw_approval(f, app, panel, lines, buttons),
        None => draw_composer(f, app, panel, room, comp_layout, comp_rows),
    }
    draw_status(f, app, status);
    app.regions.texts.push(status);

    match &mut app.overlay {
        Some(Overlay::Help(scroll)) => *scroll = draw_help(f, main, *scroll),
        Some(Overlay::Usage) => app.regions.chart = draw_usage(f, app, main),
        Some(Overlay::Picker(_)) => draw_picker(f, app, panel, room),
        None if app.approvals.is_empty() => app.regions.commands = draw_commands(f, app, panel),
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

/// The messages that wait for the running turn, and the images that go with
/// the next one.
fn draw_queue(f: &mut Frame, app: &App, r: Rect, text_w: usize) {
    let mut lines: Vec<Line> = app
        .queue
        .iter()
        .take(3)
        .map(|q| {
            let images = match q.attachments.len() {
                0 => String::new(),
                n => format!(" +{n} image{}", if n == 1 { "" } else { "s" }),
            };
            let (state, color) = match q.now {
                true => ("  at the next step ", theme::ACCENT),
                false => ("  queued ", theme::WARN),
            };
            let room = text_w.saturating_sub(state.len() - 2 + images.len());
            Line::from(vec![
                Span::styled(state, Style::default().fg(color)),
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
                theme::button(theme::ACCENT),
            ));
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled("backspace removes", theme::faint()));
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), r);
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
                    cell.set_style(theme::selected());
                }
            }
        }
    }
}

/// Draws the conversation and returns its rows and the first one shown.
fn draw_transcript(f: &mut Frame, app: &mut App, r: Rect) -> (usize, Rendered) {
    let area = Rect {
        x: r.x + 2,
        width: r.width.saturating_sub(4),
        ..r
    };
    app.regions.transcript = area;
    let mut rendered = app.transcript.render(area.width as usize);
    if !rendered.lines.is_empty() {
        // The header leads the conversation. Its rows belong to no entry,
        // so a click on them toggles nothing.
        let header = header_lines(app, area.width as usize);
        rendered
            .owner
            .splice(0..0, std::iter::repeat_n(NOBODY, header.len()));
        rendered.lines.splice(0..0, header);
    }
    let total = rendered.lines.len();
    let h = area.height as usize;
    let first_of = |entry: usize| rendered.owner.iter().position(|o| *o == entry);

    if let Some(top) = app.hold_top.take() {
        // Keep the same first row after a tool was expanded or collapsed.
        app.scroll = total.saturating_sub(h + top);
    } else if app.scroll > 0 && app.reading.0 != area.width {
        // Another width breaks lines elsewhere: stay at the same entry.
        let (entry, row) = app.reading.1.unwrap_or_default();
        let rows = rendered.owner.iter().filter(|o| **o == entry).count();
        let top = first_of(entry).unwrap_or(0) + row.min(rows.saturating_sub(1));
        app.scroll = total.saturating_sub(h + top);
    } else if app.scroll > 0 && total > app.last_total {
        // Hold the view still while scrolled up and new rows arrive.
        app.scroll += total - app.last_total;
    }
    app.last_total = total;
    let max_scroll = total.saturating_sub(h);
    app.scroll = app.scroll.min(max_scroll);
    let top = total.saturating_sub(h + app.scroll);
    let reading = (top..total).find(|row| rendered.owner[*row] != NOBODY);
    let reading = reading.and_then(|row| {
        let entry = rendered.owner[row];
        Some((entry, row - first_of(entry)?))
    });
    app.reading = (area.width, reading);
    if area.width >= DRAGON_FROM && top < dragon::ROWS as usize {
        let dragon = Rect {
            width: dragon::COLS,
            height: dragon::ROWS - top as u16,
            ..area
        };
        app.regions.dragon = Some(dragon.intersection(area));
    }

    if total == 0 {
        draw_welcome(f, app, area);
        app.regions.texts.push(area);
        return (0, rendered);
    }

    let last = (top + h).min(total);
    for (y, owner) in (area.y..).zip(&rendered.owner[top..last]) {
        if app.transcript.is_message(*owner) {
            draw_row(f.buffer_mut(), r, y, theme::ACCENT);
        }
    }
    f.render_widget(Paragraph::new(rendered.lines[top..last].to_vec()), area);

    // Selection highlight.
    if let Some(sel) = app.selection {
        highlight(f, area, top, sel);
    }

    if app.scroll > 0 && h > 0 {
        let label = format!(" ↓ {} more rows ", app.scroll);
        let w = (width(&label) as u16).min(area.width);
        let jr = Rect {
            x: area.right() - w,
            y: area.bottom() - 1,
            width: w,
            height: 1,
        };
        f.render_widget(Clear, jr);
        f.render_widget(
            Paragraph::new(Span::styled(label, theme::button(theme::ACCENT))),
            jr,
        );
        app.regions.jump = Some(jr);
    }
    (top, rendered)
}

/// The header at the top of every conversation: the dragon, then the name
/// and version, the model and the folder. It scrolls up with the messages.
/// A blank row follows it. A narrow window has no room for the dragon.
fn header_lines(app: &App, cols: usize) -> Vec<Line<'static>> {
    let dragon = match cols < DRAGON_FROM as usize {
        true => Vec::new(),
        false => app.dragon.rows(app.running()),
    };
    let beside = if dragon.is_empty() {
        0
    } else {
        dragon::COLS as usize + 2
    };
    let room = cols.saturating_sub(beside);
    let place = short_place(&app.workspace, app.branch.as_deref(), room);
    let mut text = vec![
        vec![
            Span::styled("AgentOS", theme::bold()),
            Span::styled(format!(" {}", crate::VERSION), theme::dim()),
        ],
        vec![Span::styled(truncate(&app.model, room), theme::dim())],
        vec![Span::styled(place, theme::dim())],
    ];
    if !dragon.is_empty() {
        // At the height of its face.
        text.insert(0, Vec::new());
        text.resize(dragon.len(), Vec::new());
    }
    let mut dragon = dragon.into_iter();
    let mut lines: Vec<Line<'static>> = text
        .into_iter()
        .map(|text| match dragon.next() {
            Some(mut spans) => {
                spans.push(Span::raw("  "));
                spans.extend(text);
                Line::from(spans)
            }
            None => Line::from(text),
        })
        .collect();
    lines.push(Line::default());
    lines
}

fn draw_welcome(f: &mut Frame, app: &App, r: Rect) {
    let cols = r.width as usize;
    let mut lines = header_lines(app, cols);
    match &app.phase {
        Phase::Unavailable(why) => {
            lines.extend(wrap(
                &[Span::styled(why.clone(), Style::default().fg(theme::ERR))],
                cols,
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
    for (key, what) in [
        ("/", "commands"),
        ("ctrl+p", "open an earlier session"),
        ("shift+tab", SHIFT_TAB),
        ("/help", "every key"),
    ] {
        let name = Span::styled(format!("{key:<11}"), theme::key());
        let what = Span::styled(what, theme::dim());
        lines.extend(wrap(&[what], cols, &[name], &[Span::raw(" ".repeat(11))]));
    }
    if let Some(why) = &app.sessions_off {
        lines.push(Line::default());
        lines.extend(wrap(
            &[Span::styled(
                format!("This chat is not saved: {why}."),
                Style::default().fg(theme::WARN),
            )],
            cols,
            &[Span::raw("⚠ ")],
            &[Span::raw("  ")],
        ));
    }
    f.render_widget(Paragraph::new(lines), r);
}

/// What a tool wants to do and the answers to it, with the columns of each
/// answer in the last row. `height` is that of the whole window.
fn approval_lines(
    a: &super::app::PendingApproval,
    waiting: usize,
    w: usize,
    height: usize,
) -> (Vec<Line<'static>>, Vec<(Answer, usize, usize)>) {
    let get = |k: &str| a.input.get(k).and_then(Value::as_str);
    let (text, language) = match (a.tool.as_str(), &a.change) {
        (_, Some(change)) => (change.path.clone(), None),
        ("shell", _) => (
            format!("$ {}", get("command").unwrap_or("")),
            Some(Language::Shell),
        ),
        ("read_file", _) => (get("path").unwrap_or("").to_owned(), None),
        (EXECUTE_TOOL_NAME, _) => (
            get("code").unwrap_or("").to_owned(),
            Some(Language::JavaScript),
        ),
        ("git_commit", _) => (format!("commit: {}", get("message").unwrap_or("")), None),
        _ => (
            serde_json::to_string_pretty(&a.input).unwrap_or_default(),
            Some(Language::Json),
        ),
    };
    let warn = Style::default().fg(theme::WARN);
    let warnings: Vec<Line> = a
        .warnings
        .iter()
        .flat_map(|warning| wrap(&[Span::styled(warning.clone(), warn)], w, &[], &[]))
        .collect();

    // The answers always fit, and some of the conversation with them.
    let room = height.saturating_sub(warnings.len() + 8).clamp(1, 26);
    let lines = code::lines(language, &text);
    let mut hidden = lines.len().saturating_sub(8);
    let mut body: Vec<Line> = lines
        .iter()
        .take(8)
        .flat_map(|line| wrap(line, w, &[], &[]))
        .collect();
    if let Some(change) = &a.change {
        let (rows, rest) = change.render(w, room.saturating_sub(body.len()).max(1));
        body.extend(rows);
        hidden += rest;
    }
    // What is cut off is said, so nobody allows lines they did not see.
    if body.len() > room {
        hidden += body.len() - room;
        body.truncate(room);
    }
    if hidden > 0 {
        let s = if hidden == 1 { "" } else { "s" };
        body.push(Line::styled(format!("… {hidden} more line{s}"), warn));
    }

    let more = match waiting {
        0 => String::new(),
        n => format!(" · {n} more waiting"),
    };
    let about = format!(" wants to run · {}{more}", a.risk);
    let mut out = vec![Line::from(vec![
        Span::styled(a.tool.clone(), warn.add_modifier(Modifier::BOLD)),
        Span::styled(
            truncate(&about, w.saturating_sub(width(&a.tool))),
            theme::dim(),
        ),
    ])];
    out.extend(body);
    out.extend(warnings);
    out.push(Line::default());

    let always = a.always.as_ref().map(|covers| {
        // The rest of the row: three keys, the other words and the gaps.
        let room = w.saturating_sub(42);
        let covers = if room < 8 {
            String::new()
        } else {
            format!(" {}", truncate(covers, room))
        };
        (
            Answer::Always,
            "a",
            format!("always allow{covers}"),
            theme::ACCENT,
        )
    });
    let answers = [
        Some((Answer::Allow, "y", "allow".to_owned(), theme::OK)),
        always,
        Some((Answer::Deny, "n", "deny".to_owned(), theme::ERR)),
    ];
    let (mut spans, mut buttons, mut x) = (Vec::new(), Vec::new(), 0);
    for (answer, key, words, color) in answers.into_iter().flatten() {
        let wide = 4 + width(&words);
        buttons.push((answer, x, wide));
        x += wide + 3;
        spans.push(Span::styled(format!(" {key} "), theme::button(color)));
        spans.push(Span::raw(format!(" {words}   ")));
    }
    out.push(Line::from(spans));
    (out, buttons)
}

/// The question about a tool call, in the place of the input.
fn draw_approval(
    f: &mut Frame,
    app: &mut App,
    r: Rect,
    lines: Vec<Line<'static>>,
    buttons: Vec<(Answer, usize, usize)>,
) {
    draw_surface(f, r, theme::WARN, Edge::Plain);
    let inner = Rect {
        x: r.x + 2,
        y: r.y + 1,
        width: r.width.saturating_sub(4),
        height: r.height.saturating_sub(2),
    };
    f.render_widget(Paragraph::new(lines), inner);
    let row = Rect {
        y: inner.bottom().saturating_sub(1),
        height: 1,
        ..inner
    };
    let place = |(answer, x, wide): (Answer, usize, usize)| {
        let button = Rect {
            x: row.x + x as u16,
            width: wide as u16,
            ..row
        };
        (button.intersection(row), answer)
    };
    app.regions.buttons = buttons.into_iter().map(place).collect();
    app.regions.texts.push(inner);
}

/// The lower edge of a panel.
#[derive(Clone, Copy, PartialEq)]
enum Edge {
    Plain,
    /// The accent, which fades out to the right.
    Fade,
    /// A light at this part of the width.
    Light(f32),
}

/// One row of a panel: the bar at its left and the surface.
fn draw_row(buf: &mut Buffer, r: Rect, y: u16, color: Color) {
    if r.width < 2 {
        return;
    }
    buf[(r.x, y)]
        .set_symbol("┃")
        .set_style(Style::default().fg(color));
    // Terminals run the color of the last column on to their border.
    let row = Rect::new(r.x + 1, y, r.width - 2, 1);
    buf.set_style(row, theme::on_surface());
}

/// A panel, the one shape everything on the screen has: a surface with half
/// a row of it above and below, and a bar at its left in the color of what
/// goes on.
fn draw_surface(f: &mut Frame, r: Rect, color: Color, edge: Edge) {
    if r.width < 2 || r.height < 2 {
        return;
    }
    f.render_widget(Clear, r);
    let last = r.bottom() - 1;
    let buf = f.buffer_mut();
    for y in r.top() + 1..last {
        draw_row(buf, r, y, color);
    }
    let bar = Style::default().fg(color);
    buf[(r.x, r.y)].set_symbol("╻").set_style(bar);
    buf[(r.x, last)].set_symbol("╹").set_style(bar);
    for x in r.left() + 1..r.right() - 1 {
        let at = f32::from(x - r.x) / f32::from(r.width);
        let below = match edge {
            Edge::Plain => theme::surface(),
            Edge::Fade => theme::glow(1.0 - at * 1.6),
            Edge::Light(light) => theme::glow(1.0 - (at - light).abs() * 4.0),
        };
        for (y, symbol, color) in [(r.y, "▄", theme::surface()), (last, "▀", below)] {
            if let Some(color) = color {
                buf[(x, y)].set_symbol(symbol).set_fg(color);
            }
        }
    }
}

/// A panel for something to read, over the lower part of `area`, with its
/// title. Returns the place of its `rows`, fewer when they do not fit.
fn draw_sheet(f: &mut Frame, area: Rect, title: &str, rows: usize) -> Rect {
    let height = (rows as u16).saturating_add(4).min(area.height);
    let r = Rect {
        y: area.bottom() - height,
        height,
        ..area
    };
    draw_surface(f, r, theme::ACCENT, Edge::Fade);
    let head = Rect {
        x: r.x + 2,
        y: r.y + 1,
        width: r.width.saturating_sub(4),
        height: 1,
    };
    f.render_widget(
        Paragraph::new(Span::styled(title.to_owned(), theme::key())),
        head.intersection(r),
    );
    Rect {
        y: head.y + 2,
        height: height.saturating_sub(4),
        ..head
    }
}

/// A list to choose from, on the surface of the input, which grows upwards
/// for it. `row` gives the spans of a row for so many columns. Returns where
/// the list is and the first row it shows.
fn draw_list(
    f: &mut Frame,
    input: Rect,
    most: u16,
    (count, chosen): (usize, usize),
    row: impl Fn(usize, usize) -> Vec<Span<'static>>,
) -> Option<(Rect, usize)> {
    // Half a row of edge above it, and some of the conversation.
    let shown = count.min(input.y.saturating_sub(3).min(most) as usize);
    if shown == 0 || input.width < 8 {
        return None;
    }
    let first = (chosen + 1).saturating_sub(shown);
    let list = Rect {
        y: input.y - shown as u16,
        height: shown as u16,
        ..input
    };
    let panel = Rect {
        y: list.y - 1,
        height: list.height + 1 + input.height,
        ..list
    };
    // The upper edge of the input becomes a rule between the two.
    let bar = theme::accent();
    let buf = f.buffer_mut();
    for x in panel.left() + 1..panel.right() - 1 {
        buf[(x, panel.y)].reset();
        if let Some(color) = theme::surface() {
            buf[(x, panel.y)].set_symbol("▄").set_fg(color);
        }
        let rule = theme::on_surface().patch(theme::faint());
        buf[(x, input.y)].set_symbol("─").set_style(rule);
    }
    buf[(panel.right() - 1, panel.y)].reset();
    buf[(panel.x, panel.y)].set_symbol("╻").set_style(bar);
    buf[(panel.x, input.y)].set_symbol("┃").set_style(bar);

    f.render_widget(Clear, list);
    let cols = list.width as usize - 4;
    for (i, y) in (first..first + shown).zip(list.y..) {
        let buf = f.buffer_mut();
        draw_row(buf, list, y, theme::ACCENT);
        if i == chosen {
            buf.set_style(Rect::new(list.x + 1, y, list.width - 2, 1), theme::chosen());
        }
        let text = Rect::new(list.x + 2, y, cols as u16, 1);
        f.render_widget(Paragraph::new(Line::from(row(i, cols))), text);
    }
    Some((list, first))
}

/// `left` and `right` with space between them, so that they take `cols`
/// columns. Without room for both, `right` goes.
fn apart(
    mut left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    cols: usize,
) -> Vec<Span<'static>> {
    let wide = |spans: &[Span]| spans.iter().map(|s| width(&s.content)).sum::<usize>();
    let used = wide(&left) + wide(&right);
    if used + 2 <= cols {
        left.push(Span::raw(" ".repeat(cols - used)));
        left.extend(right);
    }
    left
}

/// The commands that match what is typed.
fn draw_commands(f: &mut Frame, app: &App, input: Rect) -> Option<(Rect, usize)> {
    let matches = app.slash_matches();
    let chosen = app.slash_selected.min(matches.len().saturating_sub(1));
    // The names of skills can be long; the descriptions keep their column.
    let names = matches.iter().map(|c| width(c.name)).max();
    let names = names.unwrap_or_default().min(24);
    let typed = app.composer.text();
    draw_list(f, input, 12, (matches.len(), chosen), |i, cols| {
        let c = &matches[i];
        // The part that is typed already stands out.
        let begin = if c.name.starts_with(typed) {
            typed.len()
        } else {
            0
        };
        let (done, rest) = c.name.split_at(begin);
        let rest = truncate(rest, names.max(width(done)) - width(done));
        let used = width(done) + width(&rest);
        let gap = names.saturating_sub(used) + 2;
        let help = truncate(&c.help.replace('\n', " "), cols.saturating_sub(used + gap));
        let left = vec![
            Span::styled(done.to_owned(), theme::key()),
            Span::styled(rest, theme::accent()),
            Span::raw(" ".repeat(gap)),
            Span::styled(
                help,
                if i == chosen {
                    Style::new()
                } else {
                    theme::dim()
                },
            ),
        ];
        let note = Span::styled(app.command_note(c.name), theme::dim());
        apart(left, vec![note], cols)
    })
}

/// The line under the input: mode and model, and how full the context is.
fn info_line(app: &App, cols: usize) -> Line<'static> {
    let mut left = Vec::new();
    if let Some(mode) = &app.mode {
        left.push(Span::styled(mode.clone(), theme::key()));
        left.push(Span::styled(" · ", theme::faint()));
    }
    let model = short_model(&app.model);
    let provider = app.model.strip_suffix(&model).unwrap_or_default();
    left.push(Span::raw(model));
    left.push(Span::styled(
        format!(" {}", provider.trim_end_matches('/')),
        theme::dim(),
    ));
    let mut right = Vec::new();
    if app.context_tokens > 0 {
        let used = tokens(app.context_tokens);
        match app.context_size {
            Some(size) => {
                right = meter(app.context_tokens, size, 12);
                let text = format!(" {used} of {}", tokens(size));
                right.push(Span::styled(text, theme::dim()));
            }
            None => right.push(Span::styled(format!("context {used}"), theme::dim())),
        }
    }
    let wide = |spans: &[Span]| spans.iter().map(|s| width(&s.content)).sum::<usize>();
    // Narrow: the model matters more.
    if wide(&left) + wide(&right) + 1 > cols {
        right.clear();
    }
    let pad = cols.saturating_sub(wide(&left) + wide(&right));
    left.push(Span::raw(" ".repeat(pad)));
    left.extend(right);
    Line::from(left)
}

/// A bar of `cells` cells that goes from teal to red as it fills.
fn meter(used: u64, size: u64, cells: usize) -> Vec<Span<'static>> {
    let part = used as f32 / size.max(1) as f32;
    let full = ((part * cells as f32).ceil() as usize).min(cells);
    (0..cells)
        .map(|i| match i < full {
            true => {
                let color = theme::ramp(i as f32 / (cells - 1).max(1) as f32);
                Span::styled("━", Style::default().fg(color))
            }
            false => Span::styled("━", theme::faint()),
        })
        .collect()
}

fn draw_composer(
    f: &mut Frame,
    app: &mut App,
    r: Rect,
    room: u16,
    layout: super::composer::Layout,
    rows: u16,
) {
    app.regions.composer = r;
    let blocked = app.overlay.is_some();
    let (color, edge) = match &app.phase {
        Phase::Running { since } => {
            // There and back in 2.4 s.
            let at = since.elapsed().as_secs_f32() / 1.2 % 2.0;
            (
                theme::WARN,
                Edge::Light(if at > 1.0 { 2.0 - at } else { at }),
            )
        }
        Phase::Unavailable(_) => (theme::ERR, Edge::Plain),
        _ => (theme::ACCENT, Edge::Fade),
    };
    draw_surface(f, r, color, edge);
    if room > 0 {
        draw_row(f.buffer_mut(), r, r.y, color);
    }
    // The same columns as the conversation, so their text lines up.
    let text_area = Rect {
        x: r.x + 2,
        y: r.y + 1,
        width: r.width.saturating_sub(4),
        height: r.height.saturating_sub(3 + room),
    };
    let info = Rect {
        y: text_area.bottom() + room,
        height: 1,
        ..text_area
    };
    f.render_widget(Paragraph::new(info_line(app, info.width as usize)), info);
    // Scroll the input so the cursor row stays visible.
    let first = layout.cursor_row.saturating_sub(rows as usize - 1);
    app.regions.composer_text = text_area;
    app.regions.composer_first = first;
    if app.composer.is_empty() {
        let hint = match &app.phase {
            Phase::Starting => "starting… you can type already",
            Phase::Unavailable(_) if app.transcript.is_empty() => "no agent: the reason is above",
            Phase::Unavailable(why) => why.lines().next().unwrap_or_default(),
            Phase::Running { .. } if app.runs_command() => {
                "working… esc stops it, ctrl+b moves the command to the background"
            }
            Phase::Running { .. } => "working… esc stops it, or type to queue a message",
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
            draw_cursor(f, app, text_area.x, text_area.y);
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
                        Span::styled(row[from..to].to_owned(), theme::selected()),
                        Span::raw(row[to..].to_owned()),
                    ])
                }
                _ => Line::raw(row.clone()),
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), text_area);
    if !blocked {
        let x = text_area.x + layout.cursor_col as u16;
        let y = text_area.y + (layout.cursor_row - first) as u16;
        draw_cursor(f, app, x, y);
    }
}

/// Draws the cursor as a cell. The terminal's own cursor would run to
/// everything that changes on the screen and back, many times a second.
fn draw_cursor(f: &mut Frame, app: &mut App, x: u16, y: u16) {
    if let Some(cell) = f.buffer_mut().cell_mut((x, y)) {
        // In the color of the panel's edge, the letter in that of its ground.
        let block = Style::reset().fg(theme::ACCENT).bg(cell.bg);
        cell.set_style(block.add_modifier(Modifier::REVERSED));
        app.regions.cursor = Some((x, y));
    }
}

/// The bottom line: what goes on, which session this is (or a message), and
/// on the right where it works.
fn draw_status(f: &mut Frame, app: &App, r: Rect) {
    let (state, color) = match &app.phase {
        Phase::Starting => ("● starting".to_owned(), theme::DIM),
        _ if !app.approvals.is_empty() => ("● needs you".to_owned(), theme::WARN),
        Phase::Ready => ("● ready".to_owned(), theme::OK),
        Phase::Running { since } => (
            format!("{} working {}s", spin(*since), since.elapsed().as_secs()),
            theme::WARN,
        ),
        Phase::Unavailable(_) => ("● no agent".to_owned(), theme::ERR),
    };
    let warn = Style::default().fg(theme::WARN);
    let title = app.session.as_ref().map(|s| s.title.trim());
    let title = title.and_then(|t| t.lines().next()).unwrap_or_default();
    let (text, style, is_title) = match &app.toast {
        Some((t, _)) => (t.as_str(), Style::default().fg(theme::OK), false),
        None if app.quit_armed.is_some() => ("press ctrl+c again to quit", warn, false),
        None if app.auto_approve => ("auto-approve is on: only risky calls ask", warn, false),
        None => (title, theme::dim(), true),
    };
    let cols = r.width.saturating_sub(4) as usize;
    let room = cols.saturating_sub(width(&state) + 2);
    // A title gives way to the place, a message does not.
    let place = match is_title {
        true => short_place(&app.workspace, app.branch.as_deref(), room.min(48)),
        false => String::new(),
    };
    let room = match place.is_empty() {
        true => room,
        false => room.saturating_sub(width(&place) + 3),
    };
    let left = vec![
        Span::styled(state, Style::default().fg(color)),
        Span::raw("  "),
        Span::styled(truncate(text, room), style),
    ];
    let line = apart(left, vec![Span::styled(place, theme::dim())], cols);
    let text = Rect {
        x: r.x + 2,
        width: cols as u16,
        ..r
    };
    f.render_widget(Paragraph::new(Line::from(line)), text.intersection(r));
}

/// The folder and its branch in at most `room` columns: the last folders say
/// the most. Empty when not even one fits.
fn short_place(folder: &str, branch: Option<&str>, room: usize) -> String {
    let branch = branch.map(|b| format!(" · {b}")).unwrap_or_default();
    let all = format!("{folder}{branch}");
    if width(&all) <= room {
        return all;
    }
    let cuts = folder.char_indices().filter(|(_, c)| *c == '/');
    let mut short = cuts.map(|(at, _)| format!("…{}{branch}", &folder[at..]));
    short.find(|s| width(s) <= room).unwrap_or_default()
}

/// Draws the help from row `scroll` on, or the last row that makes sense,
/// and returns that row.
fn draw_help(f: &mut Frame, area: Rect, scroll: usize) -> usize {
    const KEYS: [(&str, &str); 20] = [
        ("/", "all commands"),
        ("enter", "send, or queue while an answer runs"),
        (
            "ctrl+enter",
            "send into the running answer, without waiting for its end",
        ),
        ("shift+enter", "new line, also ctrl+j"),
        ("esc", "stop the running answer"),
        ("ctrl+b", "move the running command to the background"),
        ("shift+tab", SHIFT_TAB),
        ("ctrl+n", "new session"),
        ("ctrl+p", "open an earlier session"),
        ("ctrl+o", "show all, nothing or the start of tool calls"),
        ("ctrl+v", "attach an image, or drop a file here"),
        ("↑ ↓", "move in the input, then earlier messages"),
        ("shift+arrows", "select in the input"),
        ("ctrl+x", "cut; ctrl+z undoes, ctrl+shift+z does it again"),
        ("ctrl+w", "delete a word; ctrl+u and ctrl+k up to an end"),
        ("pgup pgdn", "scroll; ctrl+home and ctrl+end to the ends"),
        ("click", "on a tool row: show or hide its details"),
        ("drag", "select text; it is copied on release"),
        ("double click", "copy a word or path; three clicks a line"),
        ("ctrl+c", "copy, clear or stop; twice quits"),
    ];
    let cols = area.width.saturating_sub(4) as usize;
    let lines: Vec<Line> = KEYS
        .iter()
        .flat_map(|(key, what)| {
            let name = Span::styled(format!("{key:<14}"), theme::key());
            wrap(
                &[Span::raw(*what)],
                cols,
                &[name],
                &[Span::raw(" ".repeat(14))],
            )
        })
        .collect();
    let r = draw_sheet(f, area, "keys", lines.len());
    // Too low for all rows: the arrows and the wheel move through them.
    let hidden = lines.len().saturating_sub(r.height as usize);
    let first = scroll.min(hidden);
    if hidden > first {
        let text = format!("↓ {} more", hidden - first);
        let text = Line::styled(text, theme::dim()).right_aligned();
        let head = Rect {
            y: r.y.saturating_sub(2),
            height: 1,
            ..r
        };
        f.render_widget(Paragraph::new(text), head.intersection(area));
    }
    let rows: Vec<Line> = lines.into_iter().skip(first).collect();
    f.render_widget(Paragraph::new(rows), r.intersection(area));
    first
}

/// Draws the tokens of the session and returns where the chart belongs.
fn draw_usage(f: &mut Frame, app: &App, area: Rect) -> Option<Rect> {
    let rows = if app.calls.is_empty() { 1 } else { 13 };
    let inner = draw_sheet(f, area, "tokens of this session", rows).intersection(area);
    if app.calls.is_empty() {
        let text = Span::styled("nothing used yet: send a message first", theme::dim());
        f.render_widget(Paragraph::new(text), inner);
        return None;
    }
    let [top, plot, bottom] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(inner);
    let mut now = vec![Span::styled(tokens(app.context_tokens), theme::bold())];
    match app.context_size {
        Some(size) => {
            let part = app.context_tokens * 100 / size.max(1);
            now.push(Span::styled(
                format!(" of {} in the context ({part}%)  ", tokens(size)),
                theme::dim(),
            ));
            let used: usize = now.iter().map(|s| width(&s.content)).sum();
            let room = (top.width as usize).saturating_sub(used);
            now.extend(meter(app.context_tokens, size, room.max(1)));
        }
        None => now.push(Span::styled(" in the context", theme::dim())),
    }
    f.render_widget(Paragraph::new(Line::from(now)), top);

    let most = app.calls.iter().max().copied().unwrap_or_default();
    let n = app.calls.len();
    let s = if n == 1 { "" } else { "s" };
    let text = format!(
        "{n} model call{s} · at most {} · {} together",
        tokens(most),
        tokens(app.session_tokens)
    );
    f.render_widget(Paragraph::new(Span::styled(text, theme::dim())), bottom);
    if plot.width == 0 || plot.height == 0 {
        return None;
    }

    let thumb = app.chart.as_ref().map(|chart| chart.thumb);
    let fits = |t: &super::images::Thumb| (t.cols, t.rows) == (plot.width, plot.height);
    let rows: Vec<Line> = match thumb.filter(fits) {
        Some(thumb) => picture_rows(thumb).map(Line::from).collect(),
        None => bars(&app.calls, plot.width as usize, plot.height as usize),
    };
    f.render_widget(Paragraph::new(rows), plot);
    Some(plot)
}

/// The newest values as columns of eighth blocks, for a terminal without
/// pictures.
fn bars(values: &[u64], cols: usize, rows: usize) -> Vec<Line<'static>> {
    const EIGHTHS: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
    let values = &values[values.len().saturating_sub(cols)..];
    let most = values.iter().copied().max().unwrap_or_default().max(1);
    let steps = rows * 8;
    (0..rows)
        .map(|row| {
            let below = (rows - 1 - row) * 8;
            let color = theme::ramp(1.0 - row as f32 / rows as f32);
            let cells = values.iter().map(|value| {
                let height = (*value as usize * steps).div_ceil(most as usize);
                EIGHTHS[height.saturating_sub(below).min(8)]
            });
            Line::styled(cells.collect::<String>(), Style::default().fg(color))
        })
        .collect()
}

/// The sessions or models to choose from. The input takes the filter.
fn draw_picker(f: &mut Frame, app: &mut App, input: Rect, room: u16) {
    let Some(Overlay::Picker(p)) = &app.overlay else {
        return;
    };
    let saved_in = format!("saved in {}", app.settings.file);
    let (title, hint) = match p.kind {
        PickerKind::Sessions if app.sessions_off.is_some() => (
            "open a session (not saved, gone when agentos closes)",
            "type to filter",
        ),
        PickerKind::Sessions => ("open a session", "type to filter"),
        PickerKind::Models => ("switch the model", "type to filter, or type provider/model"),
        PickerKind::Config => ("config", saved_in.as_str()),
        PickerKind::Setting => {
            let row = SETTINGS
                .iter()
                .find(|(setting, ..)| *setting == app.setting);
            let name = row.map_or("", |(_, name, _)| name);
            match app.setting {
                Setting::Model => (name, "type to filter, or type provider/model"),
                _ => (name, "type a name; empty takes it out"),
            }
        }
        PickerKind::Skills => ("skills", "type to filter, enter puts it in your message"),
        PickerKind::Servers => ("mcp servers", "type to filter"),
        PickerKind::Server => (app.server.as_str(), "type to find a tool, esc goes back"),
    };
    draw_surface(f, input, theme::ACCENT, Edge::Fade);
    let text = Rect {
        x: input.x + 2,
        y: input.y + 1,
        width: input.width.saturating_sub(4),
        height: 2 + room,
    };
    let query = match p.query.is_empty() {
        true => Span::styled(hint, theme::faint().add_modifier(Modifier::ITALIC)),
        false => Span::raw(p.query.clone()),
    };
    let visible = p.visible();
    let state = match visible.len() {
        _ if p.loading && p.kind == PickerKind::Server => "asking the server…".to_owned(),
        0 if p.loading => "loading…".to_owned(),
        0 if p.kind == PickerKind::Servers && p.items.is_empty() => {
            "none yet, add one under mcpServers in agentos.jsonc".to_owned()
        }
        0 if p.kind == PickerKind::Skills && p.items.is_empty() => {
            "none yet, add one as .agents/skills/<name>/SKILL.md".to_owned()
        }
        _ if p.kind == PickerKind::Setting && app.setting != Setting::Model => {
            "enter saves, esc goes back".to_owned()
        }
        0 => "nothing matches".to_owned(),
        n => format!("{} of {n}", p.selected + 1),
    };
    let info = apart(
        vec![Span::styled(title.to_owned(), theme::key())],
        vec![Span::styled(state, theme::dim())],
        text.width as usize,
    );
    let mut lines = vec![Line::from(query)];
    lines.resize(1 + usize::from(room), Line::default());
    lines.push(Line::from(info));
    let text = text.intersection(input);
    f.render_widget(Paragraph::new(lines), text);
    let end = text.x + (width(&p.query) as u16).min(text.width.saturating_sub(1));

    let names = p.items.iter().map(|it| width(&it.label)).max();
    let names = names.unwrap_or_default().min(28);
    let list = draw_list(f, input, 16, (visible.len(), p.selected), |i, cols| {
        let it = &p.items[visible[i]];
        let bold = if i == p.selected {
            theme::bold()
        } else {
            Style::new()
        };
        // What a tool does stands behind its name, as far as it fits.
        if matches!(
            p.kind,
            PickerKind::Server | PickerKind::Skills | PickerKind::Config
        ) {
            let name = truncate(&it.label, names.min(cols));
            let about = truncate(&it.detail, cols.saturating_sub(names + 2));
            let gap = " ".repeat(names.saturating_sub(width(&name)) + 2);
            return vec![
                Span::styled(name, bold),
                Span::styled(format!("{gap}{about}"), theme::dim()),
            ];
        }
        // A reason can be long; the name stays readable.
        let detail = truncate(
            &it.detail,
            cols.saturating_sub(cols.min(width(&it.label)).min(24) + 2),
        );
        let room = cols.saturating_sub(width(&detail) + 2);
        let label = truncate(&it.label.replace('\n', " "), room);
        // The name of a model says more than who runs it.
        let left = match (p.kind, label.rsplit_once('/')) {
            (PickerKind::Models | PickerKind::Setting, Some((provider, name))) => vec![
                Span::styled(name.to_owned(), bold),
                Span::styled(format!(" {provider}"), theme::dim()),
            ],
            _ => vec![Span::styled(label, bold)],
        };
        apart(left, vec![Span::styled(detail, theme::dim())], cols)
    });
    (app.regions.picker_list, app.regions.picker_first) = list.unwrap_or_default();
    draw_cursor(f, app, end, text.y);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{COMMANDS, now_ms};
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
        });
        let input = json!({"path": "src/parser.rs"});
        let mut tool = Tool::new("1".into(), "read_file".into(), input, ToolStatus::Done);
        tool.duration_ms = Some(12);
        app.transcript.push(Entry::Tool(tool.into()));
        app.transcript.push(Entry::Assistant {
            text: "The test expects a **trailing newline**. Fixed in `parse_line`:\n\n```rust\nfn parse_line() {}\n```".into(),
        });
        app.transcript.push(Entry::Footer {
            text: "✓ done in 4.1s · 1 tool · 2 turns · 3.2k tokens".into(),
            ok: true,
        });
        app
    }

    #[test]
    fn a_wide_screen_has_the_conversation_the_input_and_the_status() {
        let mut app = sample();
        let s = screen(&mut app, 130, 24);
        if std::env::var("SHOW").is_ok() {
            println!("{}", s.join("\n"));
        }
        assert!(s.iter().any(|l| l.starts_with("┃ glm-5.3 opencode")));
        assert!(s.iter().any(|l| l == "┃ fix the failing test in parser.rs"));
        assert!(
            s.iter()
                .any(|l| l.contains("✓ read_file  src/parser.rs") && l.ends_with("12ms ▸"))
        );
        let last = s.last().expect("status line");
        assert!(
            last.starts_with("  ● ready  Fix the parser newline bug"),
            "{last}"
        );
        assert!(last.ends_with("~/Project/app · main"), "{last}");
        // No boxes.
        assert!(!s.join("").contains(['╭', '╮', '╰', '╯']));
    }

    #[test]
    fn header_leads_the_conversation_and_the_welcome() {
        // A session: the header is the first rows, before the first message.
        let mut app = sample();
        let s = screen(&mut app, 130, 40);
        assert!(
            s[1].contains("AgentOS ") && s[1].contains(crate::VERSION),
            "{}",
            s[1]
        );
        assert!(s[1].contains('█'), "the dragon: {}", s[1]);
        assert!(s[2].contains("opencode/glm-5.3"), "{}", s[2]);
        assert!(s[3].contains("~/Project/app · main"), "{}", s[3]);
        assert!(s[6].contains("fix the failing test"), "{}", s[6]);

        // A new chat: the same header above the key list. A narrow window
        // keeps the words.
        let mut app = App::new("~/p".into(), None, "m/x".into(), None);
        let s = screen(&mut app, 100, 20);
        assert!(s[1].contains("AgentOS"), "{}", s[1]);
        assert!(s.iter().any(|l| l.contains("ctrl+p     open")));
        let s = screen(&mut app, 40, 20);
        assert!(s[0].starts_with("  AgentOS"), "{}", s[0]);
    }

    #[test]
    fn every_screen_fits_every_size() {
        let ask = |app: &mut App| {
            app.approval_requested(crate::tui::app::PendingApproval {
                id: 1,
                tool: "shell".into(),
                input: json!({"command": "echo one\n".repeat(12)}),
                risk: "runs a program".into(),
                warnings: vec!["Careful: this one runs as root on the server.".into()],
                change: None,
                always: Some("`echo`".into()),
            });
        };
        let models = |app: &mut App| {
            app.composer.insert("/model");
            app.on_key(crossterm::event::KeyCode::Enter.into());
            app.set_models((0..30).map(|n| format!("opencode/model-{n}")).collect());
        };
        type Open<'a> = &'a dyn Fn(&mut App);
        let all: [(&str, Open); 7] = [
            ("talk", &|_| {}),
            ("commands", &|app| app.composer.insert("/")),
            ("draft", &|app| {
                app.composer.insert(&"many words ".repeat(90))
            }),
            ("models", &models),
            ("help", &|app| app.overlay = Some(Overlay::Help(0))),
            ("usage", &|app| {
                app.calls = vec![5, 9, 3];
                app.overlay = Some(Overlay::Usage);
            }),
            ("ask", &ask),
        ];
        for (name, open) in all {
            let mut app = sample();
            open(&mut app);
            // One app through all sizes, as when a pane is dragged.
            for w in [200, 90, 61, 44, 24, 9, 3, 1, 120] {
                for h in [60, 24, 12, 7, 4, 2, 1, 30] {
                    let s = screen(&mut app, w, h);
                    let roomy = w >= 44 && h >= 12;
                    if name == "ask" && roomy {
                        assert_eq!(app.regions.buttons.len(), 3, "{w}x{h}");
                        let keys = s.iter().find(|l| l.contains(" allow")).expect("answers");
                        assert!(keys.contains("deny"), "{w}x{h}: {keys}");
                    }
                    if name == "models" && roomy {
                        assert!(s.iter().any(|l| l.contains("switch the model")), "{w}x{h}");
                        assert!(s.iter().any(|l| l.contains("model-0 opencode")), "{w}x{h}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_new_width_keeps_the_place_in_the_conversation() {
        let mut app = sample();
        for n in 0..40 {
            let text = format!("answer {n} {}", "with many words ".repeat(12));
            app.transcript.push(Entry::Assistant { text });
        }
        screen(&mut app, 120, 30);
        app.scroll = 60;
        let first = |s: Vec<String>| {
            let row = s.iter().find(|l| l.contains("answer ")).expect("an answer");
            row.split_whitespace().nth(1).map(str::to_owned)
        };
        let before = app.reading.1;
        screen(&mut app, 120, 30);
        assert_ne!(app.reading.1, before);
        let entry = app.reading.1.map(|(entry, _)| entry);
        let seen = first(screen(&mut app, 120, 30));
        for w in [70, 50, 90, 120] {
            first(screen(&mut app, w, 30));
            assert_eq!(app.reading.1.map(|(entry, _)| entry), entry, "{w}");
        }
        assert_eq!(first(screen(&mut app, 120, 30)), seen);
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
            change: None,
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
    fn a_click_on_a_listed_command_runs_it() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut app = sample();
        app.composer.insert("/");
        let s = screen(&mut app, 90, 30);
        let row = s.iter().position(|l| l.starts_with("┃ /usage")).unwrap();
        let model = s.iter().find(|l| l.starts_with("┃ /model")).unwrap();
        assert!(model.ends_with("glm-5.3"), "{model}");
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 20,
            row: row as u16,
            modifiers: KeyModifiers::NONE,
        };
        let rendered = app.transcript.render(80);
        app.on_mouse(click, 0, &rendered);
        assert!(matches!(app.overlay, Some(Overlay::Usage)));
        assert!(app.composer.is_empty());
        // A low screen shows the commands around the chosen one.
        app.overlay = None;
        app.composer.insert("/");
        app.slash_selected = COMMANDS.len() - 1;
        let s = screen(&mut app, 60, 14);
        assert!(s.iter().any(|l| l.starts_with("┃ /quit")), "{s:?}");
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
            change: None,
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
