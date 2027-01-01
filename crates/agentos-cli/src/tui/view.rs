//! Drawing. Layout, top to bottom: the conversation, queued messages, one
//! panel (the input, or the question about a tool call) and a status line.
//! Lists grow upwards out of the input; help and usage lie over it. There are
//! no boxes: a panel is a surface with a colored bar at its left.

use std::time::Instant;

use agentos::config::{MascotColor, PermissionCards};
use agentos_codemode::tools::EXECUTE_TOOL_NAME;
use agentos_tools::web_fetch::WEB_FETCH;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use serde_json::Value;

use super::app::{
    Answer, App, EFFORT, Overlay, Phase, PickerKind, Question, SETTINGS, Selection, ago, now_ms,
    short_model, tokens,
};
use super::code::{self, Language};
use super::dragon::Scales;
use super::markdown::picture_rows;
use super::memory::Memory;
use super::transcript::{NOBODY, Rendered};
use super::wrap::{line_text, slice_cols, truncate, width, wrap};
use super::{dragon, fleet, links, theme, themes};
use crate::acp::records::ms_of;
use crate::approval::shown_tool;
use crate::settings::Setting;
use crate::usage;

/// Models that `/usage` lists, the most used first.
const MODELS_SHOWN: usize = 5;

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

/// From this width on the panel of `/memory`, `/fleet` or `/gate` stands
/// beside the conversation, this wide; else over its end, this high.
const MEMORY_BESIDE: u16 = 116;
const MEMORY_COLS: u16 = 30;
const MEMORY_ROWS: u16 = 18;
/// A narrower conversation has no room for the dragon.
const DRAGON_FROM: u16 = 46;
const SHIFT_TAB: &str = "next mode, or auto-approve on and off";
const SPINNER: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];

fn spin(since: Instant) -> &'static str {
    SPINNER[(since.elapsed().as_millis() / 120) as usize % SPINNER.len()]
}

/// Free columns between the conversation and a panel beside it.
const GAP: u16 = 3;

pub fn draw(f: &mut Frame, app: &mut App) -> FrameInfo {
    let screen = f.area();
    app.regions.buttons.clear();
    app.regions.jump = None;
    app.regions.texts.clear();
    app.regions.commands = None;
    app.regions.chart = None;
    app.regions.dragon = None;
    app.regions.cursor = None;
    app.regions.memory = None;
    app.regions.memories.clear();

    // A panel stands beside the conversation where there is room.
    let has_side = app.has_panel();
    let draw_panel = match (&app.fleet, &app.gate) {
        (Some(_), _) => draw_fleet,
        (_, Some(_)) => draw_gate,
        _ => draw_memory,
    };
    let beside = match has_side && screen.width >= MEMORY_BESIDE {
        true => MEMORY_COLS + GAP,
        false => 0,
    };
    // Everything goes from edge to edge, however wide the window is.
    let area = Rect {
        width: screen.width - beside,
        ..screen
    };
    // A free row above the status, which is the last row of the window.
    let free = Constraint::Length(u16::from(screen.height >= 24));
    let rows = [Constraint::Min(0), free, Constraint::Length(1)];
    let [main, _, status] = Layout::vertical(rows).areas(area);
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
        approval_lines(a, waiting, text_w, main.height as usize, app.cards)
    });
    let panel_h = match &asked {
        Some(card) => card.lines.len() as u16 + 2,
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
        Some(card) => draw_approval(f, app, panel, card),
        None => draw_composer(f, app, panel, room, comp_layout, comp_rows),
    }
    draw_status(f, app, status);
    app.regions.texts.push(status);
    if beside > 0 {
        let r = Rect {
            x: area.right() + GAP,
            width: MEMORY_COLS,
            ..main
        };
        draw_panel(f, app, r);
    } else if has_side && app.overlay.is_none() {
        let height = talk.height.min(MEMORY_ROWS);
        let r = Rect {
            y: talk.bottom() - height,
            height,
            ..talk
        };
        draw_panel(f, app, r);
    }

    match &mut app.overlay {
        Some(Overlay::Help(scroll)) => *scroll = draw_help(f, main, *scroll),
        Some(Overlay::Usage) => app.regions.chart = draw_usage(f, app, main),
        Some(Overlay::Picker(_)) => draw_picker(f, app, panel, room),
        None if app.approvals.is_empty() => app.regions.commands = draw_commands(f, app, panel),
        None => {}
    }
    app.regions.links = links::take(f.buffer_mut());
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

/// The panel of `/memory`: a search, then the memories in groups, or the
/// whole text of one.
fn draw_memory(f: &mut Frame, app: &mut App, r: Rect) {
    let focused = app.in_memory();
    let Some(panel) = &app.memory else { return };
    let Some((cols, room)) = side_room(r) else {
        return;
    };
    let groups = panel.groups(&app.transcript);
    let count: usize = groups.iter().map(|group| group.memories.len()).sum();
    let query = panel.query.as_str();
    let hint = match (&panel.open, focused) {
        (Some(_), true) => "esc goes back",
        (_, true) => "type to search",
        (_, false) => "tab to search",
    };
    let mut lines: Vec<Line> = Vec::new();
    // The first row of each memory, and the one after its last.
    let mut places: Vec<(usize, usize)> = Vec::new();
    let roomy = room > MEMORY_ROWS as usize;
    let mut top = 0;
    if let Some((memory, row)) = &panel.open {
        lines.extend(wrap(&[Span::raw(memory.statement.clone())], cols, &[], &[]));
        lines.push(Line::default());
        let kind = [("kind", memory.kind.to_owned())];
        for (name, is) in kind.into_iter().chain(memory.origin()) {
            let name = Span::styled(format!("{name:<7}"), theme::dim());
            lines.extend(wrap(
                &[Span::raw(is)],
                cols,
                &[name],
                &[Span::raw("       ")],
            ));
        }
        top = (*row).min(lines.len().saturating_sub(room));
    } else {
        for group in groups {
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            let count = group.memories.len().to_string();
            lines.push(Line::from(apart(
                vec![Span::styled(group.title, theme::dim())],
                vec![Span::styled(count, theme::dim())],
                cols,
            )));
            for memory in group.memories {
                if roomy && !places.is_empty() && lines.len() == places[places.len() - 1].1 {
                    lines.push(Line::default());
                }
                let first = lines.len();
                lines.extend(memory_rows(&memory, cols, if roomy { 3 } else { 2 }));
                places.push((first, lines.len()));
            }
        }
        // The chosen one shows whole, the first with the title over it.
        if let Some((_, end)) = places.get(panel.selected) {
            top = end.saturating_sub(room);
        }
    }
    let empty = match &panel.found {
        _ if count > 0 || panel.open.is_some() => None,
        _ if query.trim().is_empty() => Some(
            "Nothing yet. What the agent reads for your messages and what it saves shows here.",
        ),
        None => Some("searching…"),
        Some(Ok(_)) => Some("nothing found"),
        Some(Err(why)) => Some(why.as_str()),
    };
    if let Some(empty) = empty {
        lines = wrap(
            &[Span::styled(empty.to_owned(), theme::dim())],
            cols,
            &[],
            &[],
        );
    }
    let side = Side {
        title: "memory".to_owned(),
        right: Span::styled("memoryos", theme::dim()),
        typed: panel.open.is_none().then(|| query.to_owned()),
        hint,
        lines,
        places,
        chosen: panel.selected,
        top,
        focused,
    };
    if let Some((_, row)) = app.memory.as_mut().and_then(|panel| panel.open.as_mut()) {
        // As far as it goes, so that the way back starts at once.
        *row = top;
    }
    draw_side(f, app, r, side);
}

/// The panel of `/fleet`: the other agents, or the messages with one.
fn draw_fleet(f: &mut Frame, app: &mut App, r: Rect) {
    let focused = app.in_fleet();
    let Some(panel) = &app.fleet else { return };
    let Some((cols, room)) = side_room(r) else {
        return;
    };
    let say = |text: &str| {
        wrap(
            &[Span::styled(text.to_owned(), theme::dim())],
            cols,
            &[],
            &[],
        )
    };
    let look = |marked: bool| match marked {
        true => Style::default().fg(theme::WARN),
        false => theme::dim(),
    };
    let listed = panel.listed(&app.transcript);
    let mut lines: Vec<Line> = Vec::new();
    let mut places: Vec<(usize, usize)> = Vec::new();
    let mut side = Side {
        title: "fleet".to_owned(),
        right: Span::styled("fleetos", theme::dim()),
        typed: Some(panel.typed.clone()),
        hint: match focused {
            true => "type to search",
            false => "tab to search",
        },
        lines: Vec::new(),
        places: Vec::new(),
        chosen: panel.selected,
        top: 0,
        focused,
    };
    let mut end = 0;
    if let Some((name, row)) = &panel.open {
        let agent = listed.iter().find(|agent| agent.name == *name);
        let (does, marked) = agent.map_or(("gone", false), |a| a.does(&app.transcript));
        side.right = Span::styled(does.to_owned(), look(marked));
        // Without room for both, the name shows.
        side.title = truncate(name, cols);
        side.hint = match focused {
            true => "write to it, esc goes back",
            false => "tab to write to it",
        };
        for (from_it, text) in fleet::letters(&app.transcript, name) {
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            let who = if from_it { "it wrote" } else { "you wrote" };
            lines.push(Line::styled(who, theme::dim()));
            for line in text.lines() {
                lines.extend(wrap(&[Span::raw(line.to_owned())], cols, &[], &[]));
            }
        }
        if lines.is_empty() {
            lines = say("No messages in this conversation yet.");
        }
        end = lines.len().saturating_sub(room);
        side.top = row.unwrap_or(end).min(end);
    } else {
        for agent in &listed {
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            let first = lines.len();
            let (does, marked) = agent.does(&app.transcript);
            lines.push(Line::raw(truncate(&agent.name, cols)));
            let mut about = agent.about();
            if !about.is_empty() {
                about = format!(" · {about}");
            }
            lines.push(Line::from(vec![
                Span::styled(does.to_owned(), look(marked)),
                Span::styled(truncate(&about, cols - width(does)), theme::dim()),
            ]));
            places.push((first, lines.len()));
        }
        if let Some((_, end)) = places.get(panel.selected) {
            side.top = end.saturating_sub(room);
        }
        if listed.is_empty() {
            lines = match &panel.agents {
                None => say("looking for agents…"),
                Some(Err(why)) => say(why),
                Some(Ok(all)) if all.is_empty() => say("No other agent is open."),
                Some(Ok(_)) => say("nothing found"),
            };
        }
    }
    (side.lines, side.places) = (lines, places);
    if let Some(panel) = &mut app.fleet {
        panel.end = end;
    }
    draw_side(f, app, r, side);
}

/// The panel of `/gate`: the connections, and the latest calls.
fn draw_gate(f: &mut Frame, app: &mut App, r: Rect) {
    let focused = app.in_gate();
    let Some(panel) = &app.gate else { return };
    let Some((cols, room)) = side_room(r) else {
        return;
    };
    let say = |text: &str| {
        let text = Span::styled(text.to_owned(), theme::dim());
        wrap(&[text], cols, &[], &[])
    };
    let look = |marked: bool| match marked {
        true => Style::default().fg(theme::WARN),
        false => theme::dim(),
    };
    // The name gives way to what stands at the end of its row.
    let row = |name: &str, says: String, marked: bool| {
        let name = truncate(name, cols.saturating_sub(width(&says) + 2));
        let says = Span::styled(says, look(marked));
        Line::from(apart(vec![Span::raw(name)], vec![says], cols))
    };
    let mut lines: Vec<Line> = Vec::new();
    let mut places: Vec<(usize, usize)> = Vec::new();
    for connection in panel.listed() {
        let first = lines.len();
        let (says, marked) = panel.says(connection);
        lines.push(row(&connection.name, says.to_owned(), marked));
        if let Some(why) = panel.why.get(&connection.slug) {
            lines.extend(say(why));
        }
        places.push((first, lines.len()));
    }
    match &panel.seen {
        None => lines = say("asking the gateway…"),
        Some(Err(why)) => lines = say(why),
        Some(Ok(seen)) => {
            if seen.connections.is_empty() {
                lines = say("No connections yet.");
            }
            if !seen.calls.is_empty() {
                lines.push(Line::default());
                lines.push(Line::styled("last calls", theme::dim()));
            }
            for call in &seen.calls {
                let from = call.connection.as_deref().unwrap_or("removed");
                let when = ms_of(&call.at).map(|at| ago(now_ms(), at));
                let when = when.unwrap_or_default();
                let when = when.trim_end_matches(" ago").replace("just now", "now");
                let when = match call.ok {
                    true => when,
                    false => format!("failed {when}"),
                };
                // On two rows, so that names of tools show whole.
                lines.push(Line::raw(truncate(&call.tool, cols)));
                let mut about = row(from, when, !call.ok);
                about.spans[0].style = theme::dim();
                lines.push(about);
            }
        }
    }
    // The chosen one shows whole. With the last one the calls below it come
    // into view, which nothing else can reach.
    let top = match places.get(panel.selected) {
        Some((first, _)) if panel.selected + 1 == places.len() => {
            lines.len().saturating_sub(room).min(*first)
        }
        Some((_, end)) => end.saturating_sub(room),
        None => 0,
    };
    let side = Side {
        title: "gate".to_owned(),
        right: Span::styled("gateos", theme::dim()),
        typed: None,
        hint: match (&panel.seen, focused) {
            (_, false) => "tab to use it",
            (Some(Ok(_)), true) => panel.hint(),
            (_, true) => "esc closes it",
        },
        lines,
        places,
        chosen: panel.selected,
        top,
        focused,
    };
    draw_side(f, app, r, side);
}

/// What a panel beside the conversation shows.
struct Side {
    title: String,
    right: Span<'static>,
    /// `None`: nothing can be typed now.
    typed: Option<String>,
    /// Instead of the text while there is none.
    hint: &'static str,
    lines: Vec<Line<'static>>,
    /// The first row of each thing in the list, and the one after its last.
    places: Vec<(usize, usize)>,
    chosen: usize,
    /// The first row that shows.
    top: usize,
    focused: bool,
}

/// The columns and rows for the lines of a panel; `None`: it is too small.
fn side_room(r: Rect) -> Option<(usize, usize)> {
    let fits = r.height >= 8 && r.width >= 24;
    fits.then(|| (r.width as usize - 4, r.height as usize - 5))
}

fn draw_side(f: &mut Frame, app: &mut App, r: Rect, side: Side) {
    let Side {
        lines,
        places,
        chosen,
        top,
        focused,
        ..
    } = side;
    let edge = if focused { theme::ACCENT } else { theme::DIM };
    draw_surface(f, r, edge, Edge::Fade);
    app.regions.memory = Some(r);
    let inner = Rect {
        x: r.x + 2,
        y: r.y + 1,
        width: r.width - 4,
        height: r.height - 2,
    };
    let cols = inner.width as usize;
    let text = side.typed.as_deref().unwrap_or_default();
    // The end of a long text is what is being typed.
    let from = width(text).saturating_sub(cols - 1);
    let shown = slice_cols(text, from, width(text));
    let cursor = inner.x + width(&shown) as u16;
    let typed = match text.is_empty() {
        true => Span::styled(side.hint, theme::faint().add_modifier(Modifier::ITALIC)),
        false => Span::raw(shown),
    };
    let title = apart(
        vec![Span::styled(side.title, theme::key())],
        vec![side.right],
        cols,
    );
    let head = vec![Line::from(title), Line::from(typed)];
    f.render_widget(Paragraph::new(head), Rect { height: 2, ..inner });

    let body = Rect {
        y: inner.y + 3,
        height: inner.height - 3,
        ..inner
    };
    let room = body.height as usize;
    for (place, (first, end)) in places.into_iter().enumerate() {
        let (from, to) = (first.max(top), end.min(top + room));
        if from >= to {
            continue;
        }
        let rows = Rect {
            y: body.y + (from - top) as u16,
            height: (to - from) as u16,
            x: r.x,
            width: end_of(f.buffer_mut(), r) - r.x,
        };
        if place == chosen && focused {
            f.buffer_mut().set_style(rows, theme::chosen());
        }
        app.regions.memories.push((rows, place));
    }
    let hidden = lines.len().saturating_sub(top + room);
    let shown: Vec<Line> = lines.into_iter().skip(top).take(room).collect();
    f.render_widget(Paragraph::new(shown), body);
    if hidden > 0 {
        // Between the search and the list, out of the way of both.
        let text = Line::styled(format!("↓ {hidden} more"), theme::faint());
        let head = Rect {
            y: body.y - 1,
            height: 1,
            ..body
        };
        f.render_widget(Paragraph::new(text.right_aligned()), head);
    }
    app.regions.texts.push(body);
    if focused && side.typed.is_some() {
        draw_cursor(f, app, cursor, inner.y + 1);
    }
}

/// A memory in a list: its start, at most `most` rows, and since when.
fn memory_rows(memory: &Memory, cols: usize, most: usize) -> Vec<Line<'static>> {
    let when = memory.when();
    // It stands at the end of the last row, so that the text has the width.
    let room = cols.saturating_sub(width(&when) + 2).max(10);
    let rows = wrap(&[Span::raw(memory.statement.clone())], cols, &[], &[]);
    let mut rows: Vec<String> = rows.iter().map(line_text).collect();
    if rows.len() < most && rows.last().is_some_and(|last| width(last) > room) {
        rows.push(String::new());
    }
    let last = rows.split_off(rows.len().min(most) - 1).join(" ");
    let last = vec![Span::raw(truncate(&last, room))];
    let last = apart(last, vec![Span::styled(when, theme::dim())], cols);
    let rows = rows.into_iter().map(Line::from);
    rows.chain([Line::from(last)]).collect()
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
                false => ("  after this answer ", theme::WARN),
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
    let row_of = |(entry, row): (usize, usize)| {
        let rows = rendered.owner.iter().filter(|o| **o == entry).count();
        rendered.row_of(entry).unwrap_or(0) + row.min(rows.saturating_sub(1))
    };

    if let Some(top) = app.hold_top.take() {
        // Keep the same first row after a tool was expanded or collapsed.
        app.scroll = total.saturating_sub(h + top);
    } else if app.scroll > 0 && app.reading.0 != area.width {
        // Another width breaks lines elsewhere: stay at the same entry.
        let top = row_of(app.reading.1.unwrap_or_default());
        app.scroll = total.saturating_sub(h + top);
    } else if app.scroll > 0
        && total != app.last_total
        && let Some(reading) = app.reading.1
    {
        // Hold the view still while scrolled up and rows come and go.
        let below = total - row_of(reading);
        app.scroll = (app.scroll + below).saturating_sub(app.rows_below).max(1);
    }
    app.last_total = total;
    let max_scroll = total.saturating_sub(h);
    app.scroll = app.scroll.min(max_scroll);
    let top = total.saturating_sub(h + app.scroll);
    let reading = (top..total).find(|row| rendered.owner[*row] != NOBODY);
    let reading = reading.and_then(|row| {
        let entry = rendered.owner[row];
        Some((entry, row - rendered.row_of(entry)?))
    });
    app.reading = (area.width, reading);
    app.rows_below = total - reading.map_or(0, row_of);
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
/// and version, the model with its plan and the folder. It scrolls up with the messages.
/// A blank row follows it. A narrow window has no room for the dragon.
fn header_lines(app: &App, cols: usize) -> Vec<Line<'static>> {
    let dragon = match cols < DRAGON_FROM as usize {
        true => Vec::new(),
        false => app.dragon.rows(app.running(), app.shown_mascot()),
    };
    let beside = if dragon.is_empty() {
        0
    } else {
        dragon::COLS as usize + 2
    };
    let room = cols.saturating_sub(beside);
    let place = short_place(&app.workspace, app.branch.as_deref(), room);
    let model = app.model_and_plan();
    let mut text = vec![
        vec![
            Span::styled("AgentOS", theme::bold()),
            Span::styled(format!(" {}", crate::VERSION), theme::dim()),
        ],
        vec![Span::styled(truncate(&model, room), theme::dim())],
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

/// Where in the card an answer is.
type Buttons = Vec<(Answer, Rect)>;

/// The text of a card, where its answers are in it, and where the person
/// types.
struct Card {
    lines: Vec<Line<'static>>,
    buttons: Buttons,
    cursor: Option<(u16, u16)>,
}

/// A question and the ways to answer it. `height` is that of the window.
fn question_lines(
    a: &super::app::PendingApproval,
    question: &Question,
    w: usize,
    height: usize,
) -> Card {
    let title = Span::styled(question.title.clone(), theme::bold());
    let mut out = wrap(&[title], w, &[], &[]);
    let most = (height / 3).max(1);
    if out.len() > most {
        out.truncate(most);
        out.push(Line::styled("…", theme::dim()));
    }
    if !question.about.is_empty() {
        let about = Span::styled(question.about.clone(), theme::dim());
        out.extend(wrap(&[about], w, &[], &[]).into_iter().take(4));
    }
    out.push(Line::default());
    // Long answers show in full where there is room.
    let card = answer_rows(a, w, 3, out.clone());
    match card.lines.len() + 6 > height {
        true => answer_rows(a, w, 1, out),
        false => card,
    }
}

/// The answers of a card below `out`, each in at most `most` rows; the
/// chosen one stands out, and takes the words where it asks for some.
fn answer_rows(
    a: &super::app::PendingApproval,
    w: usize,
    most: usize,
    mut out: Vec<Line<'static>>,
) -> Card {
    let (mut buttons, mut cursor) = (Vec::new(), None);
    for (at, (answer, words)) in a.rows().into_iter().enumerate() {
        let (key, color) = match answer {
            Answer::Deny => ("esc".to_owned(), theme::WARN),
            _ => ((at + 1).to_string(), theme::ACCENT),
        };
        let chosen = at == a.draft.at;
        let takes_words = matches!(answer, Answer::Say(_));
        let first = out.len();
        let indent = key.len() + 3;
        let lead = [
            Span::styled(format!(" {key} "), theme::button(color)),
            Span::raw(" "),
        ];
        let gap = [Span::raw(" ".repeat(indent))];
        if takes_words && !a.draft.text.is_empty() {
            // The hard space is where the cursor stands.
            let text = Span::raw(format!("{}\u{a0}", a.draft.text));
            let rows = wrap(&[text], w, &lead, &gap);
            // The end of a long answer is what is being typed.
            let skipped = rows.len().saturating_sub(most);
            out.extend(rows.into_iter().skip(skipped));
            let end = out.last().map_or(0, Line::width).saturating_sub(1);
            cursor = chosen.then_some((end as u16, out.len() as u16 - 1));
        } else {
            let style = if takes_words {
                theme::dim()
            } else {
                Style::default()
            };
            // As much as fits in the rows that it can have.
            let room = (w.saturating_sub(indent) * most).saturating_sub((most - 1) * 8);
            let words = Span::styled(truncate(&words, room), style);
            let rows = wrap(&[words], w, &lead, &gap);
            out.extend(rows.into_iter().take(most));
            if chosen && takes_words {
                cursor = Some((indent as u16, first as u16));
            }
        }
        if chosen {
            for line in &mut out[first..] {
                let wide = line.width();
                line.push_span(Span::raw(" ".repeat(w.saturating_sub(wide))));
                line.style = theme::chosen();
            }
        }
        let high = (out.len() - first) as u16;
        buttons.push((answer, Rect::new(0, first as u16, w as u16, high)));
    }
    Card {
        lines: out,
        buttons,
        cursor,
    }
}

/// The script in the input of a gateway's tool, below the tools it names.
/// Every field besides `code` and `tools` is named in its own comment line,
/// after the tools line, so that nothing is hidden. `None` when there is no
/// code to show.
fn script_of(input: &Value) -> Option<String> {
    let fields = input.as_object()?;
    let code = fields.get("code")?.as_str()?;
    // As JSON, so that no name can look like another line.
    let name = |key: &str| match is_plain_name(key) {
        true => key.to_owned(),
        false => serde_json::to_string(key).unwrap_or_default(),
    };
    let others = fields
        .iter()
        .filter(|(key, _)| key.as_str() != "code" && key.as_str() != "tools")
        .map(|(key, value)| format!("// {}: {value}", name(key)));
    let tools = fields
        .get("tools")
        .map(|tools| format!("// tools: {tools}"));
    let mut lines = tools.into_iter().collect::<Vec<_>>();
    lines.extend(others);
    lines.push(code.to_owned());
    Some(lines.join("\n"))
}

/// `true` when the name of a field can stand as it is, without quotes.
fn is_plain_name(key: &str) -> bool {
    let mut rest = key.chars();
    match rest.next() {
        Some(c) if c.is_alphabetic() || c == '_' || c == '$' => {}
        _ => return false,
    }
    rest.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// The statements that a call saves to a memory, if it is such a call.
fn facts_in<'a>(tool: &str, input: &'a Value) -> Option<Vec<&'a str>> {
    let facts = input["facts"].as_array().filter(|facts| {
        let is_save = tool
            .rsplit_once('.')
            .is_some_and(|(_, t)| t == "commit_facts");
        is_save && !facts.is_empty()
    })?;
    facts
        .iter()
        .map(|fact| fact["statement"].as_str())
        .collect()
}

/// The input of a tool, a line per value and without the marks of JSON. What
/// it saves to a memory comes first. Nothing is left out.
fn outline(tool: &str, input: &Value) -> String {
    let mut lines = Vec::new();
    let mut rest = input.clone();
    for statement in facts_in(tool, input).into_iter().flatten() {
        lines.push(format!("• {}", in_words(&Value::from(statement))));
    }
    if !lines.is_empty() {
        for fact in rest["facts"].as_array_mut().into_iter().flatten() {
            fact.as_object_mut().map(|fact| fact.remove("statement"));
        }
    }
    match &rest {
        Value::Object(fields) if fields.is_empty() => {}
        rest @ (Value::Object(_) | Value::Array(_)) => outline_into(rest, 0, &mut lines),
        rest => lines.push(in_words(rest)),
    }
    lines.join("\n")
}

fn outline_into(value: &Value, depth: usize, lines: &mut Vec<String>) {
    let named: Vec<(String, &Value)> = match value {
        Value::Object(fields) => {
            let name = |key: &str| match is_plain_name(key) {
                true => format!("{key}:"),
                false => format!("{}:", serde_json::to_string(key).unwrap_or_default()),
            };
            fields.iter().map(|(key, v)| (name(key), v)).collect()
        }
        Value::Array(items) => items.iter().map(|item| ("-".to_owned(), item)).collect(),
        _ => return,
    };
    let gap = "  ".repeat(depth);
    for (name, value) in named {
        let has_more = match value {
            Value::Object(fields) => !fields.is_empty(),
            Value::Array(items) => !items.is_empty(),
            _ => false,
        };
        if has_more {
            lines.push(format!("{gap}{name}"));
            outline_into(value, depth + 1, lines);
        } else {
            lines.push(format!("{gap}{name} {}", in_words(value)));
        }
    }
}

/// A single value. Text that could look like another line stays in quotes.
fn in_words(value: &Value) -> String {
    match value {
        Value::String(text) if !text.is_empty() && !text.contains(char::is_control) => text.clone(),
        value => value.to_string(),
    }
}

/// What a tool wants to do and the answers to it. `height` is that of the
/// whole window.
fn approval_lines(
    a: &super::app::PendingApproval,
    waiting: usize,
    w: usize,
    height: usize,
    cards: PermissionCards,
) -> Card {
    if let Some(question) = &a.question {
        return question_lines(a, question, w, height);
    }
    let get = |k: &str| a.input.get(k).and_then(Value::as_str);
    let (text, language) = match (a.tool.as_str(), &a.change) {
        (_, Some(change)) => (change.path.clone(), None),
        ("shell", _) => (
            format!("$ {}", get("command").unwrap_or("")),
            Some(Language::Shell),
        ),
        ("read_file", _) => (get("path").unwrap_or("").to_owned(), None),
        (WEB_FETCH, _) => (get("url").unwrap_or("").to_owned(), None),
        (EXECUTE_TOOL_NAME, _) => {
            let saved = get("saved").map(|name| format!("// the saved script {name}"));
            let code = get("code").map(str::to_owned).or(saved);
            (code.unwrap_or_default(), Some(Language::JavaScript))
        }
        ("git_commit", _) => (format!("commit: {}", get("message").unwrap_or("")), None),
        _ if script_of(&a.input).is_some() => (
            script_of(&a.input).unwrap_or_default(),
            Some(Language::JavaScript),
        ),
        _ => (outline(&a.tool, &a.input), None),
    };
    let warn = Style::default().fg(theme::WARN);
    let warnings: Vec<Line> = a
        .warnings
        .iter()
        .flat_map(|warning| wrap(&[Span::styled(warning.clone(), warn)], w, &[], &[]))
        .collect();

    // The answers always fit, and some of the conversation with them.
    let answers = match cards {
        PermissionCards::List => a.rows().len(),
        PermissionCards::Letters => 1,
    };
    let room = height.saturating_sub(warnings.len() + 7 + answers);
    let room = room.clamp(1, 26);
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
    // An MCP tool is no program of this computer that runs.
    let about = match (facts_in(&a.tool, &a.input), a.tool.split_once('.')) {
        (Some(facts), _) => {
            let s = if facts.len() == 1 { "" } else { "s" };
            format!(" wants to save {} fact{s} to memory{more}", facts.len())
        }
        (None, Some((server, _))) => format!(" wants to run · a tool of {server}{more}"),
        (None, None) => format!(" wants to run · {}{more}", a.risk),
    };
    let tool = shown_tool(&a.tool);
    let mut out = vec![Line::from(vec![
        Span::styled(tool.clone(), warn.add_modifier(Modifier::BOLD)),
        Span::styled(
            truncate(&about, w.saturating_sub(width(&tool))),
            theme::dim(),
        ),
    ])];
    out.extend(body);
    out.extend(warnings);
    out.push(Line::default());
    if cards == PermissionCards::List {
        return answer_rows(a, w, if height >= 30 { 3 } else { 1 }, out);
    }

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
        let place = Rect::new(x as u16, out.len() as u16, wide as u16, 1);
        buttons.push((answer, place));
        x += wide + 3;
        spans.push(Span::styled(format!(" {key} "), theme::button(color)));
        spans.push(Span::raw(format!(" {words}   ")));
    }
    out.push(Line::from(spans));
    Card {
        lines: out,
        buttons,
        cursor: None,
    }
}

/// The question about a tool call, in the place of the input.
fn draw_approval(f: &mut Frame, app: &mut App, r: Rect, card: Card) {
    draw_surface(f, r, theme::WARN, Edge::Fade);
    let inner = Rect {
        x: r.x + 2,
        y: r.y + 1,
        width: r.width.saturating_sub(4),
        height: r.height.saturating_sub(2),
    };
    f.render_widget(Paragraph::new(card.lines), inner);
    if let Some((x, y)) = card.cursor.filter(|(_, y)| *y < inner.height) {
        draw_cursor(f, app, inner.x + x, inner.y + y);
    }
    let place = |(answer, at): (Answer, Rect)| {
        let button = Rect {
            x: inner.x + at.x,
            y: inner.y + at.y,
            ..at
        };
        (button.intersection(inner), answer)
    };
    app.regions.buttons = card.buttons.into_iter().map(place).collect();
    app.regions.texts.push(inner);
}

/// The lower edge of a panel.
#[derive(Clone, Copy, PartialEq)]
enum Edge {
    /// The color, which fades out to the right.
    Fade,
    /// A light at this part of the width.
    Light(f32),
}

/// One row of a panel.
fn draw_row(buf: &mut Buffer, r: Rect, y: u16, color: Color) {
    if r.width < 2 {
        return;
    }
    let row = Rect::new(r.x, y, end_of(buf, r) - r.x, 1);
    buf.set_style(row, theme::on_surface());
    draw_bar(buf, r.x, y, color);
}

/// Where the surface of a panel ends: before the last column of the window,
/// because terminals run its color on to their border.
fn end_of(buf: &Buffer, r: Rect) -> u16 {
    r.right().min(buf.area.right() - 1)
}

/// Only in a terminal that cannot show the surface: there a bar at the left
/// is all that tells a panel from the conversation.
fn draw_bar(buf: &mut Buffer, x: u16, y: u16, color: Color) {
    if theme::surface().is_none() {
        buf[(x, y)].set_symbol(BAR).set_fg(color);
    }
}

const BAR: &str = "▎";

/// A panel, the one shape everything on the screen has: a surface with half
/// a row of it above, and a lower edge in the color of what goes on.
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
    for x in r.left()..end_of(buf, r) {
        let at = f32::from(x - r.x) / f32::from(r.width);
        let below = match edge {
            Edge::Fade => theme::glow(color, 1.0 - at * 1.6),
            Edge::Light(light) => theme::glow(color, 1.0 - (at - light).abs() * 4.0),
        };
        if let Some(color) = theme::surface() {
            buf[(x, r.y)].set_symbol("▄").set_fg(color);
        }
        // Half a row of the surface, so that the text does not stand on it.
        if let Some(color) = below {
            buf[(x, last)]
                .set_symbol("▄")
                .set_style(theme::on_surface().fg(color));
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
    let buf = f.buffer_mut();
    let end = end_of(buf, panel);
    for x in panel.left()..end {
        buf[(x, panel.y)].reset();
        if let Some(color) = theme::surface() {
            buf[(x, panel.y)].set_symbol("▄").set_fg(color);
        }
        let rule = theme::on_surface().patch(theme::faint());
        buf[(x, input.y)].set_symbol("─").set_style(rule);
    }
    if end < panel.right() {
        buf[(end, panel.y)].reset();
    }
    draw_bar(buf, panel.x, input.y, theme::ACCENT);

    f.render_widget(Clear, list);
    let cols = list.width as usize - 4;
    for (i, y) in (first..first + shown).zip(list.y..) {
        let buf = f.buffer_mut();
        draw_row(buf, list, y, theme::ACCENT);
        if i == chosen {
            buf.set_style(Rect::new(list.x, y, end - list.x, 1), theme::chosen());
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

/// The files that match what is typed after `@`.
fn draw_files(f: &mut Frame, files: &[&str], chosen: usize, input: Rect) -> Option<(Rect, usize)> {
    let chosen = chosen.min(files.len().saturating_sub(1));
    let parts = |path: &str| {
        let at = path.rfind('/').map_or(0, |at| at + 1);
        (path[..at].to_owned(), path[at..].to_owned())
    };
    let names = files.iter().map(|path| width(&parts(path).1)).max();
    let names = names.unwrap_or_default().min(40);
    draw_list(f, input, 12, (files.len(), chosen), |i, cols| {
        // The name comes first: it is what tells two rows apart.
        let (folder, name) = parts(files[i]);
        let name = truncate(&name, names.min(cols));
        let gap = names.saturating_sub(width(&name)) + 2;
        let folder = truncate(&folder, cols.saturating_sub(width(&name) + gap));
        vec![
            Span::styled(name, theme::accent()),
            Span::raw(" ".repeat(gap)),
            Span::styled(folder, theme::dim()),
        ]
    })
}

/// The commands that match what is typed.
fn draw_commands(f: &mut Frame, app: &App, input: Rect) -> Option<(Rect, usize)> {
    let files = app.file_matches();
    if !files.is_empty() {
        return draw_files(f, &files, app.slash_selected, input);
    }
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
    if app.typed_shell() {
        let shell = Span::styled("Shell", Style::new().fg(theme::OK).bold());
        let says = " · you run it, and the agent reads what it prints";
        let says = truncate(says, cols.saturating_sub(5));
        return Line::from(vec![shell, Span::styled(says, theme::dim())]);
    }
    let mut left = Vec::new();
    let mode = match &app.mode {
        Some(mode) => Some(mode.clone()),
        None if app.auto_approve => Some("Auto-approve".into()),
        None => app.auto_mode.then(|| "Auto".into()),
    };
    if let Some(mode) = mode {
        left.push(Span::styled(mode, theme::key()));
        left.push(Span::styled(" · ", theme::faint()));
    }
    if let Some(name) = app.model_name() {
        left.push(Span::raw(name.to_owned()));
    } else {
        let model = short_model(&app.model);
        let provider = app.model.strip_suffix(&model).unwrap_or_default();
        left.push(Span::raw(model));
        left.push(Span::styled(
            format!(" {}", provider.trim_end_matches('/')),
            theme::dim(),
        ));
    }
    // The model decides by itself unless the person chose.
    if let Some(effort) = app.effort.as_ref().filter(|t| *t != "Automatic") {
        left.push(Span::styled(" · ", theme::faint()));
        left.push(Span::styled(
            format!("{} effort", effort.to_lowercase()),
            theme::dim(),
        ));
    }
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
    // Narrow: the model matters more, and then the context.
    if wide(&left) + wide(&right) + 1 > cols {
        right.clear();
    }
    let mut plan = plan_note(app);
    if !plan.is_empty() && !right.is_empty() {
        plan.push(Span::raw("   "));
    }
    if wide(&left) + wide(&plan) + wide(&right) + 2 <= cols {
        plan.append(&mut right);
        right = plan;
    }
    let pad = cols.saturating_sub(wide(&left) + wide(&right));
    left.push(Span::raw(" ".repeat(pad)));
    left.extend(right);
    Line::from(left)
}

/// `5h 3% · week 43%`, for a model of the Claude plan. A window that is
/// nearly used up stands out.
fn plan_note(app: &App) -> Vec<Span<'static>> {
    let now = now_ms();
    let windows = app.plan_in_use().into_iter().flat_map(|p| &p.windows);
    let known = windows.filter_map(|w| Some((usage::window_name(w), usage::percent(w, now)?)));
    let mut note = Vec::new();
    for (name, used) in known {
        if !note.is_empty() {
            note.push(Span::styled(" · ", theme::faint()));
        }
        let style = match used {
            95.. => Style::default().fg(theme::ERR),
            80.. => Style::default().fg(theme::WARN),
            _ => theme::dim(),
        };
        note.push(Span::styled(format!("{name} {used}%"), style));
    }
    note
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
    let in_panel = app.in_memory() || app.in_fleet() || app.in_gate();
    let blocked = app.overlay.is_some() || in_panel;
    let (color, edge) = match &app.phase {
        Phase::Running { since } => {
            // There and back in 2.4 s.
            let at = since.elapsed().as_secs_f32() / 1.2 % 2.0;
            (
                theme::ACCENT,
                Edge::Light(if at > 1.0 { 2.0 - at } else { at }),
            )
        }
        Phase::Unavailable(_) => (theme::ERR, Edge::Fade),
        _ if app.typed_shell() => (theme::OK, Edge::Fade),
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
            Phase::Running { .. } if app.runs_shell() => "your command runs… esc stops it",
            Phase::Running { .. } if app.runs_command() => {
                "working… esc stops it, ctrl+b moves the command to the background"
            }
            Phase::Running { .. } if app.can_steer => {
                "working… esc stops it, or write what it should know"
            }
            Phase::Running { .. } => "working… esc stops it, or type to queue a message",
            _ if app.has_shell => "Ask anything   (/ for commands, @ for files, ! for the shell)",
            _ => "Ask anything   (/ for commands, @ for files)",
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
    const KEYS: [(&str, &str); 22] = [
        ("/", "all commands"),
        ("@", "name a file; the agent gets its text with the message"),
        ("!", "run a command yourself"),
        (
            "enter",
            "send; a working agent reads it at its next step, if it can",
        ),
        (
            "ctrl+enter",
            "send; an agent that cannot read while it works stops first",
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
        ("click", "open a link; on a tool row: its details"),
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

/// The Claude plan with a bar per window, then the tokens of this session
/// and the last days as a table.
fn usage_lines(app: &App, cols: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let now = now_ms();
    if let Some(plan) = &app.plan {
        let head = vec![Span::styled("Claude plan", theme::bold())];
        let age = Span::styled(usage::age(plan, now), theme::faint());
        lines.push(Line::from(apart(head, vec![age], cols)));
        for window in &plan.windows {
            let percent = usage::percent(window, now);
            let mut line = vec![Span::raw(format!("{:<11}", usage::window_name(window)))];
            line.extend(meter(
                percent.unwrap_or_default(),
                100,
                (cols / 3).clamp(1, 30),
            ));
            let used = percent.map_or("   ?".into(), |used| format!("{used:>4}%"));
            line.push(Span::styled(used, theme::bold()));
            let resets = format!("  {}", usage::resets(window, now));
            line.push(Span::styled(resets, theme::dim()));
            lines.push(Line::from(line));
        }
        lines.push(Line::default());
    }

    let history = match &app.history {
        Some(Ok(history)) => Some(history),
        _ => None,
    };
    // The names give way in a narrow window.
    let name_cols = cols.saturating_sub(38).clamp(8, 34);
    let row = |name: &str, total: &usage::Total, style: Style| {
        let name = truncate(name, name_cols);
        let pad = " ".repeat(name_cols.saturating_sub(width(&name)));
        let numbers = format!(
            "{:>9}{:>12}{:>9}{:>7}",
            tokens(total.input_tokens),
            usage::cache(total),
            tokens(total.output_tokens),
            total.count
        );
        Line::from(vec![
            Span::styled(format!("{name}{pad}"), style),
            Span::raw(numbers),
        ])
    };
    let head = |last: &str| {
        let words = format!("{:>9}{:>12}{:>9}{last:>7}", "input", "from cache", "output");
        Line::styled(format!("{}{words}", " ".repeat(name_cols)), theme::dim())
    };
    if app.since_open.count > 0 {
        lines.push(head("calls"));
        lines.push(row("this session", &app.since_open, theme::bold()));
        lines.push(Line::default());
    }
    if let Some(history) = history {
        lines.push(head("runs"));
        lines.push(row("today", &history.today, theme::bold()));
        lines.push(row("last 7 days", &history.week, theme::bold()));
        for (model, total) in history.models.iter().take(MODELS_SHOWN) {
            lines.push(row(&format!("  {model}"), total, theme::dim()));
        }
        let hidden = history.models.len().saturating_sub(MODELS_SHOWN);
        let more = match hidden {
            0 => String::new(),
            n => format!(" · {n} more models in `agentos usage`"),
        };
        let covers = format!("AgentOS in {}{more}", history.covers);
        lines.push(Line::styled(truncate(&covers, cols), theme::faint()));
    } else {
        let text = match &app.history {
            Some(Err(why)) => truncate(why, cols),
            _ => "reading the last days…".into(),
        };
        lines.push(Line::styled(text, theme::dim()));
    }
    lines
}

/// Draws what was used and returns where the chart belongs.
fn draw_usage(f: &mut Frame, app: &App, area: Rect) -> Option<Rect> {
    let cols = area.width.saturating_sub(4) as usize;
    let lines = usage_lines(app, cols);
    let above = lines.len();
    let chart = if app.calls.is_empty() { 0 } else { 11 };
    let inner = draw_sheet(f, area, "usage", above + chart).intersection(area);
    let [table, _, top, plot, bottom] = Layout::vertical([
        Constraint::Length(above as u16),
        Constraint::Length(u16::from(chart > 0)),
        Constraint::Length(if chart > 0 { 2 } else { 0 }),
        Constraint::Fill(1),
        Constraint::Length(u16::from(chart > 0)),
    ])
    .areas(inner);
    f.render_widget(Paragraph::new(lines), table);
    if app.calls.is_empty() {
        return None;
    }
    // The chart is a picture.
    let plot = Rect {
        width: plot.width.min(super::graphics::MAX_COLS),
        ..plot
    };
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
        PickerKind::Choice(EFFORT) => ("effort", "how much the model thinks, type to filter"),
        PickerKind::Choice(_) => ("mode", "what the agent may do without asking"),
        PickerKind::Theme if !theme::has_true_color() => {
            ("theme", "this terminal has 16 colors, so only auto works")
        }
        PickerKind::Theme => ("theme", "type to filter, enter keeps it, esc takes it back"),
        PickerKind::Config => ("config", saved_in.as_str()),
        PickerKind::Setting => {
            let row = SETTINGS
                .iter()
                .find(|(setting, ..)| *setting == app.setting);
            let name = row.map_or("", |(_, name, _)| name);
            match app.setting {
                Setting::Model => (name, "type to filter, or type provider/model"),
                setting if setting.is_listed() => (name, row.map_or("", |(_, _, what)| what)),
                _ => (name, "type a name; empty takes it out"),
            }
        }
        PickerKind::Skills => ("skills", "type to filter, enter puts it in your message"),
        PickerKind::Hooks if app.hooks_file.is_empty() => ("hooks", "type to filter"),
        PickerKind::Hooks => ("hooks", app.hooks_file.as_str()),
        PickerKind::Allowed => (
            "always allowed in this project",
            "type to filter, enter takes one back",
        ),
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
        0 if p.kind == PickerKind::Hooks && p.items.is_empty() => {
            "none yet, add one under hooks in agentos.jsonc".to_owned()
        }
        0 if p.kind == PickerKind::Allowed && p.items.is_empty() => {
            "nothing yet, choose \"always allow\" on a card".to_owned()
        }
        0 if p.kind == PickerKind::Skills && p.items.is_empty() => {
            "none yet, add one as .agents/skills/<name>/SKILL.md".to_owned()
        }
        _ if p.kind == PickerKind::Setting && app.setting.is_typed() => {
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
        if p.kind == PickerKind::Theme {
            let name = format!("{:<names$}  ", it.label);
            let mut row = vec![
                Span::styled(truncate(&name, cols), bold),
                Span::styled(format!("{:<7}", it.detail), theme::dim()),
            ];
            let sample = themes::find(&it.value).map(|theme| theme.sample());
            for color in sample.into_iter().flatten() {
                row.push(Span::styled("● ", Style::new().fg(color)));
            }
            return row;
        }
        // The colors themselves: the dragon can be scrolled out of sight.
        if let Some(color) = MascotColor::named(&it.value)
            .filter(|_| p.kind == PickerKind::Setting && app.setting == Setting::MascotColor)
        {
            let scales = Scales::of(color);
            let about = truncate(&it.detail, cols.saturating_sub(names + 9));
            let name = truncate(&format!("{:<names$}  ", it.label), cols);
            let mut row = vec![Span::styled(name, bold)];
            for color in scales.sample() {
                row.push(Span::styled("● ", Style::new().fg(color)));
            }
            row.push(Span::styled(format!(" {about}"), theme::dim()));
            return row;
        }
        // What a tool does stands behind its name, as far as it fits.
        if matches!(
            p.kind,
            PickerKind::Server
                | PickerKind::Skills
                | PickerKind::Hooks
                | PickerKind::Config
                | PickerKind::Choice(_)
        ) || (p.kind == PickerKind::Setting && app.setting.is_listed())
        {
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
    use crate::tui::app::{COMMANDS, Effect, now_ms};
    use crate::tui::transcript::{Entry, Tool, ToolStatus};
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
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
        // From the first column: the bar of a terminal without tints, the text.
        assert!(s.iter().any(|l| l.starts_with("▎ glm-5.3 opencode")));
        assert!(s.iter().any(|l| l == "▎ fix the failing test in parser.rs"));
        assert!(
            s.iter()
                .any(|l| l.contains("✓ read_file  src/parser.rs") && l.ends_with("12ms ▸"))
        );
        // The status is the last row.
        let last = &s[23];
        assert!(
            last.starts_with("  ● ready  Fix the parser newline bug"),
            "{last}"
        );
        assert!(last.ends_with("~/Project/app · main"), "{last}");
        // No boxes.
        assert!(!s.join("").contains(['╭', '╮', '╰', '╯']));
    }

    #[test]
    fn the_chat_fills_the_window_from_edge_to_edge() {
        for w in [72, 130, 230, 400] {
            let mut app = sample();
            let s = screen(&mut app, w, 40);
            assert!(s[39].starts_with("  ● ready"), "{w}: {}", s[39]);
            assert_eq!(width(&s[39]), w as usize - 2, "{w}: {}", s[39]);
            let input = app.regions.composer;
            assert_eq!((input.x, input.width), (0, w), "{w}");

            // An answer wraps at the edge, not before it.
            let text = "word ".repeat(200);
            app.transcript.push(Entry::Assistant { text });
            let s = screen(&mut app, w, 40);
            let longest = s.iter().filter(|l| l.contains("word word"));
            let longest = longest.map(|l| width(l)).max().unwrap();
            assert!(longest + 7 > w as usize, "{w}: {longest}");

            app.calls = vec![5, 9, 3];
            app.overlay = Some(Overlay::Usage);
            screen(&mut app, w, 40);
            let chart = app.regions.chart.unwrap().width;
            assert_eq!(chart, (w - 4).min(super::super::graphics::MAX_COLS), "{w}");
        }
        // A panel beside the conversation ends at the right edge.
        let mut app = sample();
        app.memory = Some(super::super::memory::Panel::default());
        screen(&mut app, 230, 40);
        let (input, side) = (app.regions.composer, app.regions.memory.unwrap());
        assert_eq!((input.x, side.right()), (0, 230));
        assert_eq!(side.x - input.right(), GAP);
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
        assert!(s[8].contains("fix the failing test"), "{}", s[8]);

        // A new chat: the same header above the key list. A narrow window
        // keeps the words.
        let mut app = App::new("~/p".into(), None, "m/x".into(), None);
        let s = screen(&mut app, 100, 20);
        assert!(s[1].contains("AgentOS"), "{}", s[1]);
        assert!(s.iter().any(|l| l.contains("ctrl+p     open")));
        let s = screen(&mut app, 40, 20);
        assert!(s[0].starts_with("  AgentOS"), "{}", s[0]);
    }

    // spec: usage.R-009
    #[test]
    fn the_header_names_the_model_and_its_plan() {
        let mut app = App::new("~/p".into(), None, "claude/opus".into(), None);
        let row = |app: &mut App| screen(app, 100, 20)[2].trim_end().to_owned();
        assert!(row(&mut app).ends_with("  claude/opus"));
        let mut names = agentos_provider::claude_code::ClaudeCodeNames {
            plan: Some("Claude Max".into()),
            models: [("opus".to_owned(), "Opus 5.6".to_owned())].into(),
        };
        let info = |app: &App| -> String {
            let line = super::info_line(app, 100);
            line.spans.iter().map(|s| s.content.as_ref()).collect()
        };
        assert!(info(&app).starts_with("opus claude "), "{}", info(&app));
        app.claude_names.insert("claude".into(), names.clone());
        assert!(row(&mut app).ends_with("  Opus 5.6 · Claude Max"));
        // The line under the input names it the same way.
        assert!(info(&app).starts_with("Opus 5.6  "), "{}", info(&app));
        // A model that the program does not list keeps its own name.
        app.model = "claude/claude-opus-9".into();
        assert!(row(&mut app).ends_with("  claude/claude-opus-9 · Claude Max"));
        names.plan = None;
        app.claude_names.insert("claude".into(), names);
        app.model = "claude/opus".into();
        assert!(row(&mut app).ends_with("  Opus 5.6"));
        // A model of another provider is not on the plan.
        app.model = "opencode/glm-5.3".into();
        assert!(row(&mut app).ends_with("opencode/glm-5.3"));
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
                question: None,
                always: Some("`echo`".into()),
                exact: false,
                draft: Default::default(),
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
                        // Each stands on the screen where a click finds it.
                        for (at, words) in ["allow", "always", "deny"].iter().enumerate() {
                            let row = &s[app.regions.buttons[at].0.y as usize];
                            assert!(row.contains(words), "{w}x{h}: {row}");
                        }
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

    // spec: extensions.R-024
    #[test]
    fn a_script_is_shown_as_code_below_the_tools_it_names() {
        let code = "const all = await tools.notion.find({});\nreturn all.length;";
        let mut input = json!({ "code": code, "tools": ["notion__find"] });
        let shown = format!("// tools: [\"notion__find\"]\n{code}");
        assert_eq!(script_of(&input), Some(shown));
        // Nothing the person should know is left out: every other field is
        // named in a comment line of its own, after the tools line.
        input["folder"] = json!("/");
        input["read_only"] = json!(true);
        let shown =
            format!("// tools: [\"notion__find\"]\n// folder: \"/\"\n// read_only: true\n{code}");
        assert_eq!(script_of(&input), Some(shown));
        // A name that is not a plain one stands as JSON, so that no name
        // can look like another line.
        let input = json!({ "code": "1", "line: true": false });
        assert_eq!(
            script_of(&input),
            Some("// \"line: true\": false\n1".to_owned())
        );
        assert_eq!(script_of(&json!({ "code": 1 })), None);
    }

    #[test]
    fn a_card_of_an_mcp_tool_reads_as_lines() {
        let input = json!({"facts": [
            {"statement": "The build needs Java", "subject": {"name": "app"}},
            {"statement": "a\nscope: all"},
        ], "scope": "agent:x"});
        assert_eq!(
            outline("memory.commit_facts", &input),
            "• The build needs Java\n• \"a\\nscope: all\"\n\
             facts:\n  -\n    subject:\n      name: app\n  - {}\nscope: agent:x"
        );
        // Another tool with such a field, or a fact without words, is no save.
        assert!(outline("notes.add", &input).starts_with("facts:"));
        assert_eq!(
            facts_in("memory.commit_facts", &json!({"facts": [1]})),
            None
        );
        assert_eq!(
            outline("a.b", &json!({"n": 1, "to: x": []})),
            "n: 1\n\"to: x\": []"
        );

        let mut app = sample();
        app.approval_requested(crate::tui::app::PendingApproval {
            id: 1,
            tool: "memory.commit_facts".into(),
            input,
            risk: "runs a program".into(),
            warnings: Vec::new(),
            change: None,
            question: None,
            always: None,
            exact: false,
            draft: Default::default(),
        });
        let s = screen(&mut app, 90, 40).join("\n");
        assert!(
            s.contains("memory.commit_facts wants to save 2 facts to memory"),
            "{s}"
        );
        assert!(s.contains("• The build needs Java"), "{s}");
    }

    #[test]
    fn rows_that_fold_do_not_move_what_is_read() {
        let mut app = sample();
        app.transcript
            .fold_all(crate::tui::transcript::Fold::Closed);
        let steps = |app: &mut App, names: std::ops::Range<usize>| {
            for n in names {
                let (id, input) = (format!("s{n}"), json!({"path": format!("f{n}")}));
                let tool = Tool::new(id, "read_file".into(), input, ToolStatus::Done);
                app.transcript.push(Entry::Tool(tool.into()));
            }
        };
        for n in 0..40 {
            app.transcript.push(Entry::User(format!("message {n}")));
        }
        steps(&mut app, 0..3);
        app.scroll = 30;
        let first = |app: &mut App| {
            let rows = screen(app, 90, 24);
            rows.into_iter().find(|row| row.contains("message"))
        };
        let before = first(&mut app);
        assert!(before.is_some());
        steps(&mut app, 3..9);
        assert_eq!(first(&mut app), before);
        app.transcript.push(Entry::Assistant {
            text: "Done.".into(),
        });
        assert_eq!(first(&mut app), before);
    }

    #[test]
    fn approval_card_shows_command_and_buttons() {
        let mut app = sample();
        app.cards = PermissionCards::Letters;
        app.approval_requested(crate::tui::app::PendingApproval {
            id: 1,
            tool: "shell".into(),
            input: json!({"command": "git commit -m 'fix'"}),
            risk: "runs a program".into(),
            warnings: Vec::new(),
            change: None,
            question: None,
            always: Some("`git commit`".into()),
            exact: false,
            draft: Default::default(),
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

    // spec: usage.R-002, usage.R-003, usage.R-004, usage.R-005, usage.R-007
    #[test]
    fn the_plan_and_the_tokens_are_shown() {
        use agentos_core::plan_limits::{PlanLimits, PlanWindow};
        let window = |name: &str, used, hours: u64| PlanWindow {
            name: name.into(),
            used,
            resets_at_ms: Some(now_ms() + hours * 3_600_000),
        };
        let mut app = sample();
        app.set_plan(PlanLimits {
            windows: vec![window("five_hour", 0.03, 2), window("seven_day", 0.97, 80)],
            at_ms: now_ms() - 180_000,
        });
        // The model is not one of the plan.
        app.on_plan = vec!["claude".into()];
        let status = |s: &[String]| s.iter().any(|l| l.contains("5h 3% · week 97%"));
        assert!(!status(&screen(&mut app, 130, 40)));
        app.model = "claude/opus".into();
        assert!(status(&screen(&mut app, 130, 40)));

        app.since_open.add_call(&agentos_core::model::Usage {
            input_tokens: 184_000,
            output_tokens: 6_000,
            cached_input_tokens: 167_000,
        });
        app.overlay = Some(Overlay::Usage);
        let s = screen(&mut app, 100, 40);
        let row = |s: &[String], word: &str| {
            // The surface has a mark on its left.
            let row = s
                .iter()
                .find(|l| l.trim_start_matches([' ', '▎']).starts_with(word));
            row.unwrap_or_else(|| panic!("no {word}: {s:#?}")).clone()
        };
        assert!(row(&s, "Claude plan").contains("as of 3m ago"));
        assert!(row(&s, "week").contains("97%  resets in 3d 8h"));
        let session = row(&s, "this session");
        for number in ["184.0k", "90%", "6.0k", "1"] {
            assert!(session.contains(number), "{session}");
        }
        row(&s, "reading the last days");

        let week = app.since_open;
        app.history = Some(Ok(usage::History {
            covers: "this folder".into(),
            today: usage::Total::default(),
            week,
            models: (0..7).map(|n| (format!("claude/m{n}"), week)).collect(),
            days: vec![0; usage::DAYS],
        }));
        let s = screen(&mut app, 100, 40);
        assert!(row(&s, "today").contains('-'));
        row(&s, "claude/m4");
        assert!(!s.join("").contains("claude/m5"));
        assert!(
            row(&s, "AgentOS in this folder").contains("folder · 2 more models in `agentos usage`")
        );
    }

    #[test]
    fn a_click_on_a_listed_command_runs_it() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut app = sample();
        app.composer.insert("/");
        let s = screen(&mut app, 90, 30);
        let row = s.iter().position(|l| l.starts_with("▎ /usage")).unwrap();
        let model = s.iter().find(|l| l.starts_with("▎ /model")).unwrap();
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
        assert!(s.iter().any(|l| l.starts_with("▎ /quit")), "{s:?}");
    }

    // spec: agentos-code.R-023
    #[test]
    fn a_click_on_a_link_opens_it_and_a_drag_over_it_copies() {
        let long = format!("https://x.dev/{}", "long/".repeat(30));
        let mut app = App::new("/w".into(), None, "x/m".into(), None);
        app.phase = Phase::Ready;
        app.transcript
            .push(Entry::User("read https://x.dev/user".into()));
        let text = format!(
            "The [文档 `docs`](https://x.dev/label) and [code](src/main.rs).\n\n{long}\n\n\
             | page | about |\n|--|--|\n| {long} | {} |\n",
            "many words ".repeat(12)
        );
        app.transcript.push(Entry::Assistant { text });
        let shell = "shell".to_owned();
        let mut tool = Tool::new("1".into(), shell, json!({}), ToolStatus::Done);
        tool.output = Some(format!("serving {long}"));
        app.transcript.push(Entry::Tool(tool.into()));

        let mut t = Terminal::new(TestBackend::new(80, 60)).unwrap();
        let mut info = None;
        t.draw(|f| info = Some(draw(f, &mut app))).unwrap();
        let info = info.unwrap();
        // The marks never reach the terminal.
        let cells = info.screen.content();
        assert!(cells.iter().all(|c| c.underline_color == Color::Reset));
        let s: Vec<String> = screen_lines(&info.screen, *t.backend().buffer().area())
            .iter()
            .map(line_text)
            .collect();

        let mut mouse = |kind, column, row| {
            let modifiers = KeyModifiers::NONE;
            let event = MouseEvent {
                kind,
                column,
                row,
                modifiers,
            };
            app.on_mouse(event, info.top, &info.rendered)
        };
        let left = MouseButton::Left;
        let mut click = |text: &str, nth: usize| {
            let mut rows = s.iter().enumerate().filter(|(_, row)| row.contains(text));
            let (y, row) = rows.nth(nth).expect(text);
            let x = width(row.split(text).next().unwrap()) as u16;
            mouse(MouseEventKind::Down(left), x, y as u16);
            mouse(MouseEventKind::Up(left), x, y as u16).0
        };
        let opens = |url: &str| [Effect::OpenLink(url.to_owned())];
        assert_eq!(click("https://x.dev/user", 0), opens("https://x.dev/user"));
        // The label, both halves of a wide character in it, and the address.
        for text in ["文档", "docs", "https://x.dev/label"] {
            assert_eq!(click(text, 0), opens("https://x.dev/label"), "{text}");
        }
        // Text beside a link, and a path, open nothing.
        assert!(click("The ", 0).is_empty() && click("code (src", 0).is_empty());
        // Broken over rows, in a column of a table and cut at the edge.
        let rows = s.iter().filter(|row| row.contains("long/")).count();
        assert!(rows > 4, "{s:#?}");
        for nth in 0..rows {
            assert_eq!(click("long/", nth), opens(&long), "{nth}: {s:#?}");
        }

        let y = s.iter().position(|row| row.contains("x.dev/user")).unwrap() as u16;
        mouse(MouseEventKind::Down(left), 8, y);
        mouse(MouseEventKind::Drag(left), 20, y);
        let (effects, copies) = mouse(MouseEventKind::Up(left), 20, y);
        assert!(effects.is_empty() && copies);
    }

    #[test]
    fn the_memory_stands_beside_a_wide_conversation_and_over_a_narrow_one() {
        let mut app = App::new("/w".into(), None, "x/m".into(), None);
        app.phase = Phase::Ready;
        app.transcript.push(Entry::User("what do I drink?".into()));
        let name = "memoryos.recall".to_owned();
        let mut tool = Tool::new("1".into(), name, json!({}), ToolStatus::Done);
        let fact = json!({ "fact": { "id": "1", "statement": "likes tea" } });
        tool.output = Some(json!({ "facts": [fact] }).to_string());
        app.transcript.push(Entry::Tool(tool.into()));
        app.memory = Some(super::super::memory::Panel::default());

        let wide = screen(&mut app, 140, 30).join("\n");
        let row = wide.lines().find(|row| row.contains("likes tea")).unwrap();
        assert!(width(row.split("likes").next().unwrap()) > 90, "{row}");
        assert!(wide.contains("what do I drink?"));
        assert_eq!(app.regions.memories.len(), 1);

        // A drag selects text, a click on the chosen one opens it.
        app.memory.as_mut().unwrap().focused = true;
        let at = app.regions.memories[0].0;
        let none = Rendered {
            lines: Vec::new(),
            owner: Vec::new(),
        };
        let mut mouse = |kind, column| {
            let event = MouseEvent {
                kind,
                column,
                row: at.y,
                modifiers: KeyModifiers::NONE,
            };
            let copies = app.on_mouse(event, 0, &none).1;
            (copies, app.memory.as_ref().unwrap().open.is_some())
        };
        let left = MouseButton::Left;
        mouse(MouseEventKind::Down(left), at.x + 2);
        mouse(MouseEventKind::Drag(left), at.x + 7);
        assert_eq!(mouse(MouseEventKind::Up(left), at.x + 7), (true, false));
        mouse(MouseEventKind::Down(left), at.x + 2);
        assert_eq!(mouse(MouseEventKind::Up(left), at.x + 2), (false, true));
        app.memory.as_mut().unwrap().open = None;

        let narrow = screen(&mut app, 70, 30);
        let row = narrow.iter().position(|row| row.contains("likes tea"));
        let input = narrow.iter().position(|row| row.contains("Ask anything"));
        assert!(row.unwrap() < input.unwrap());
        // Too low for it: the conversation stays.
        screen(&mut app, 70, 12);
        assert!(app.regions.memory.is_none());
    }

    #[test]
    fn the_other_agents_show_what_they_do_and_take_messages() {
        let mut app = App::new("/w".into(), None, "x/m".into(), None);
        app.phase = Phase::Ready;
        let mail = |text: String| fleet::Mail {
            with: "codex.a.1".into(),
            kind: "ask".into(),
            id: "m1".into(),
            text,
        };
        app.transcript.push(Entry::Mail(mail("safe?".into())));
        assert!(
            screen(&mut app, 140, 30)
                .join("\n")
                .contains("codex.a.1 asks")
        );
        let long = (1..=40).map(|n| format!("row {n}\n")).collect::<String>();
        app.transcript.push(Entry::Mail(mail(long)));
        assert!(app.command("/fleet").contains(&Effect::Fleet(Some(true))));
        let agent = |name: &str, state: Option<&str>| fleet::Agent {
            name: name.into(),
            state: state.map(str::to_owned),
            project: Some("shop".into()),
            ..Default::default()
        };
        let agents = vec![agent("codex.a.1", None), agent("pi.b.1", Some("busy"))];
        app.set_fleet(None, Ok(agents));
        let shown = screen(&mut app, 140, 30).join("\n");
        for part in ["codex.a.1", "waits for you", "working", "shop"] {
            assert!(shown.contains(part), "{part}: {shown}");
        }

        let press = |app: &mut App, code| app.on_key(KeyEvent::from(code));
        press(&mut app, KeyCode::Enter);
        // The end shows first; one key goes one row back.
        let side = |app: &mut App| {
            let rows = screen(app, 140, 30);
            let rows = rows.iter().map(|row| slice_cols(row, 108, 140));
            rows.collect::<Vec<_>>().join("\n")
        };
        assert!(side(&mut app).contains("row 40"));
        press(&mut app, KeyCode::Up);
        let up = side(&mut app);
        assert!(up.contains("row 39") && !up.contains("row 40"), "{up}");

        "yes".chars().for_each(|c| {
            press(&mut app, KeyCode::Char(c));
        });
        let sent = press(&mut app, KeyCode::Enter);
        let to = ("codex.a.1".to_owned(), "yes".to_owned());
        assert_eq!(sent, [Effect::WriteTo(to.0.clone(), to.1.clone())]);
        // It did not go out: the text is back.
        app.written(to.0.clone(), to.1.clone(), Err("gone".into()));
        assert_eq!(app.fleet.as_ref().unwrap().typed, "yes");
        app.fleet.as_mut().unwrap().typed.clear();
        app.written(to.0, to.1, Ok(()));
        assert!(side(&mut app).contains("you wrote"));
    }

    #[test]
    fn the_connections_of_the_gateway_are_tested_and_switched() {
        let mut app = App::new("/w".into(), None, "x/m".into(), None);
        app.phase = Phase::Ready;
        assert_eq!(app.command("/gate"), [Effect::Gate(None)]);
        let seen = json!({
            "connections": [
                { "slug": "notion", "name": "Notion", "state": "ok" },
                { "slug": "linear", "name": "A connection with a very long name", "state": "sign_in" },
            ],
            "calls": [{ "connection": "notion", "tool": "search", "ok": false, "at": "2026-01-01T00:00:00Z" }],
            "tested": null,
        });
        app.set_gate(Ok(serde_json::from_value(seen).unwrap()));
        let shown = screen(&mut app, 140, 30).join("\n");
        for part in ["sign in", "works", "search", "failed", "enter signs in"] {
            assert!(shown.contains(part), "{part}: {shown}");
        }
        let press = |app: &mut App, code| app.on_key(KeyEvent::from(code));
        press(&mut app, KeyCode::Down);
        let test = Effect::Gate(Some(("test", "notion".into())));
        assert_eq!(press(&mut app, KeyCode::Enter), [test]);
        assert!(screen(&mut app, 140, 30).join("\n").contains("testing…"));
        // One thing at a time.
        assert!(press(&mut app, KeyCode::Char(' ')).is_empty());
        assert!(app.look_at_gate().is_empty());
        app.set_gate(Err("gone".into()));
        assert_eq!(app.look_at_gate(), [Effect::Gate(None)]);
        let off = Effect::Gate(Some(("disable", "notion".into())));
        assert_eq!(press(&mut app, KeyCode::Char(' ')), [off]);
        // Text is for the message, and only one panel shows.
        press(&mut app, KeyCode::Char('h'));
        assert!(app.composer.text() == "h" && !app.in_gate());
        app.command("/memory");
        assert!(app.gate.is_none());
    }

    #[test]
    fn a_plan_offers_its_ways_one_per_row() {
        use crossterm::event::KeyCode;
        let mut app = sample();
        app.auto_approve = true;
        app.approval_requested(crate::tui::app::PendingApproval {
            id: 1,
            tool: "plan".into(),
            input: json!({}),
            risk: String::new(),
            warnings: Vec::new(),
            change: None,
            always: None,
            question: Some(Question {
                title: "Plan: specs/discount.md".into(),
                about: "2 requirements, 2 tasks".into(),
                choices: vec!["Approve, ask me before changes".into(), "Change it".into()],
                takes_words: false,
            }),
            exact: false,
            draft: Default::default(),
        });
        // Auto-approve leaves it to the person.
        assert_eq!(app.approvals.len(), 1);
        for (w, h) in [(90, 24), (40, 20)] {
            let s = screen(&mut app, w, h);
            let row = |text: &str| s.iter().position(|l| l.contains(text)).expect(text);
            assert!(row("1  Approve") < row("2  Change it"));
            assert!(row("2  Change it") < row("esc  leave it"));
            // A click lands on the row that it shows.
            for (at, text) in [(Answer::Choice(1), "2  Change it"), (Answer::Deny, "esc  ")] {
                let button = app.regions.buttons.iter().find(|(_, a)| *a == at);
                assert_eq!(button.unwrap().0.y as usize, row(text));
            }
        }
        // A number without a choice is no answer.
        assert!(app.on_key(KeyCode::Char('3').into()).is_empty());
        app.on_key(KeyCode::PageUp.into());
        assert_eq!(app.scroll, 10);
        let chosen = app.on_key(KeyCode::Char('2').into());
        assert_eq!(chosen, [Effect::Answer(1, Answer::Choice(1))]);
        // What the agent says next is in sight.
        assert_eq!(app.scroll, 0);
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
            question: None,
            warnings: vec!["Careful: runs as root.".into()],
            always: None,
            exact: false,
            draft: Default::default(),
        });
        for (cards, no) in [
            (PermissionCards::List, Answer::Say(String::new())),
            (PermissionCards::Letters, Answer::Deny),
        ] {
            app.cards = cards;
            let s = screen(&mut app, 90, 30).join("\n");
            assert!(s.contains("Careful: runs as root."), "{s}");
            assert!(s.contains("… 2 more lines"), "{s}");
            assert!(!s.contains("always allow"), "{s}");
            let offered: Vec<Answer> = app.regions.buttons.iter().map(|b| b.1.clone()).collect();
            assert_eq!(offered, [Answer::Allow, no]);
        }
    }

    // spec: agentos-code.R-021
    #[test]
    fn long_answers_show_in_full_and_words_wrap_in_their_row() {
        use crossterm::event::KeyCode;
        let mut app = sample();
        let long = "Keep the old table and copy the rows over in the background, a few at a time";
        app.approval_requested(crate::tui::app::PendingApproval {
            id: 1,
            tool: "ask_user".into(),
            input: json!({}),
            risk: String::new(),
            warnings: Vec::new(),
            change: None,
            always: None,
            question: Some(Question {
                title: "How should the rows move?".into(),
                choices: vec![long.into(), "All at once".into()],
                takes_words: true,
                ..Question::default()
            }),
            exact: false,
            draft: Default::default(),
        });
        let s = screen(&mut app, 60, 30);
        if std::env::var("SHOW").is_ok() {
            println!("{}", s.join("\n"));
        }
        let row = |s: &[String], text: &str| s.iter().position(|l| l.contains(text)).expect(text);
        assert!(row(&s, "a few at a time") > row(&s, "1  Keep the old"));
        assert!(app.regions.cursor.is_none());

        app.on_key(KeyCode::Char('3').into());
        app.on_paste(&"word ".repeat(12));
        let s = screen(&mut app, 60, 30);
        let first = row(&s, "3  word");
        // It stands after the last word, on the second row.
        assert_eq!(app.regions.cursor.expect("a cursor").1 as usize, first + 1);
        assert!(row(&s, "esc  leave it") == first + 2);
    }
}
