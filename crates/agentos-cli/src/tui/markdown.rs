//! Markdown to styled terminal rows: headings, emphasis, inline code, code
//! blocks with a gutter, nested lists with numbers and hanging indents,
//! quotes, rules, links (target kept visible so it can be copied) and
//! tables (aligned when they fit, one row per line when they do not).

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::code::{self, Language};
use super::graphics::{id_color, placeholder};
use super::images::Thumb;
use super::pictures::{Kind, Pictures, Shown};
use super::wrap::{truncate, width, wrap};
use super::{links, theme};

pub fn render(md: &str, cols: usize, indent: usize, pictures: &Pictures) -> Vec<Line<'static>> {
    let mut r = Renderer {
        cols,
        pictures,
        language: String::new(),
        indent: " ".repeat(indent),
        out: Vec::new(),
        spans: Vec::new(),
        written: 0,
        styles: vec![Style::default()],
        lists: Vec::new(),
        marker: None,
        quote: 0,
        code: None,
        link: None,
        table: None,
        need_blank: false,
    };
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    for (event, range) in Parser::new_ext(md, opts).into_offset_iter() {
        match event {
            Event::End(TagEnd::CodeBlock) => r.end_code(is_closed(&md[range])),
            Event::Start(Tag::Emphasis) | Event::End(TagEnd::Emphasis)
                if is_times(md, range.start, "*") =>
            {
                r.event(Event::Text("*".into()));
            }
            Event::Start(Tag::Strong) | Event::End(TagEnd::Strong)
                if is_times(md, range.start, "**") =>
            {
                r.event(Event::Text("**".into()));
            }
            event => r.event(event),
        }
    }
    r.flush();
    if r.out.is_empty() {
        r.out.push(Line::from(r.indent.clone()));
    }
    r.out
}

/// Whether the stars at `at` multiply, as in `17*23 or 19*21`. Markdown makes
/// the words between them italic, and the numbers read wrong.
fn is_times(md: &str, at: usize, stars: &str) -> bool {
    let is_word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    let after = md[at..].strip_prefix(stars);
    is_word(md[..at].chars().next_back()) && is_word(after.and_then(|s| s.chars().next()))
}

/// Whether a fenced block has its closing fence: while an answer comes in,
/// the last block has not.
fn is_closed(block: &str) -> bool {
    let block = block.trim_end();
    let last = block.lines().skip(1).last().unwrap_or_default();
    let last = last.trim_start_matches([' ', '>']);
    last.len() >= 3 && (last.chars().all(|c| c == '`') || last.chars().all(|c| c == '~'))
}

/// `line` on the surface that code stands on, across all columns.
pub fn on_surface(mut line: Line<'static>, cols: usize) -> Line<'static> {
    let used: usize = line.spans.iter().map(|s| width(&s.content)).sum();
    line.spans
        .push(Span::raw(" ".repeat(cols.saturating_sub(used))));
    for span in &mut line.spans {
        span.style = theme::on_surface().patch(span.style);
    }
    line
}

/// The cells that show an uploaded picture.
pub fn picture_rows(thumb: Thumb) -> impl Iterator<Item = Vec<Span<'static>>> {
    let style = Style::default().fg(id_color(thumb.id));
    (0..thumb.rows).map(move |row| {
        let cells = (0..thumb.cols).map(|col| Span::styled(placeholder(row, col), style));
        cells.collect()
    })
}

struct Table {
    rows: Vec<Vec<Vec<Span<'static>>>>,
    align: Vec<Alignment>,
    head_rows: usize,
    in_head: bool,
}

/// Whether a cell is a number, maybe with a unit: `-12.5%`, `$3`, `685ms`.
fn is_amount(cell: &str) -> bool {
    let cell = cell
        .trim()
        .trim_start_matches(['+', '-', '−', '~', '$', '€']);
    let unit = cell.trim_start_matches(|c: char| c.is_ascii_digit() || ".,-–".contains(c));
    let unit = unit.trim_start();
    cell.starts_with(|c: char| c.is_ascii_digit())
        && unit.chars().count() <= 3
        && unit.chars().all(|c| c.is_alphabetic() || "%/".contains(c))
}

/// A line of this width ends where its writer had no more room, so the text
/// goes on. A shorter one ends on purpose, as in a list without marks.
const WRAPPED_BY_HAND: usize = 60;

struct Renderer<'a> {
    cols: usize,
    pictures: &'a Pictures,
    /// What the fence of the open code block says.
    language: String,
    indent: String,
    out: Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    /// How long the open line of the paragraph is in the text itself.
    written: usize,
    styles: Vec<Style>,
    /// One entry per open list: the next number, or `None` for bullets.
    lists: Vec<Option<u64>>,
    /// The marker of a list item whose first row is not written yet.
    marker: Option<String>,
    quote: usize,
    code: Option<String>,
    link: Option<(String, usize)>,
    table: Option<Table>,
    need_blank: bool,
}

impl Renderer<'_> {
    /// The code of a block in its colors, or the picture it describes.
    fn end_code(&mut self, closed: bool) {
        let code = self.code.take().unwrap_or_default();
        let mut first = self.base_prefix();
        if !self.lists.is_empty() {
            first.push(Span::raw("  "));
        }
        self.need_blank = true;
        let before: usize = first.iter().map(|s| width(&s.content)).sum();
        let room = self.cols.saturating_sub(before);
        let kind = Kind::of(&self.language, &code).filter(|_| closed);
        let shown = kind.map(|kind| self.pictures.show(kind, &code, room as u16));
        if let Some(Shown::Thumb(thumb)) = shown {
            // In the middle.
            first.push(Span::raw(" ".repeat((room - thumb.cols as usize) / 2)));
            for cells in picture_rows(thumb) {
                self.out.push(Line::from([first.clone(), cells].concat()));
            }
            return;
        }
        let prefix = first.clone();
        first.push(Span::styled("▏ ", theme::faint()));
        let language = Language::named(&self.language);
        let mut lines = code::lines(language, code.trim_end_matches('\n'));
        if lines.is_empty() {
            lines.push(Vec::new());
        }
        for spans in lines {
            let rows = wrap(&spans, self.cols, &first, &first);
            self.out
                .extend(rows.into_iter().map(|row| on_surface(row, self.cols)));
        }
        let note = match shown {
            Some(Shown::Failed(why)) => {
                let why = why.lines().next().unwrap_or_default().to_owned();
                Span::styled(
                    truncate(&format!("⚠ not drawn: {why}"), room),
                    Style::default().fg(theme::WARN),
                )
            }
            Some(Shown::Drawing) => Span::styled("drawing…", theme::faint()),
            _ => return,
        };
        self.out.push(Line::from([prefix, vec![note]].concat()));
    }

    fn style(&self) -> Style {
        *self.styles.last().expect("base style")
    }

    fn push_style(&mut self, patch: Style) {
        let s = self.style().patch(patch);
        self.styles.push(s);
    }

    fn pop_style(&mut self) {
        if self.styles.len() > 1 {
            self.styles.pop();
        }
    }

    /// Prefix for rows of the current block: indent, quote bars and the
    /// list indentation.
    fn base_prefix(&self) -> Vec<Span<'static>> {
        let mut p = vec![Span::raw(self.indent.clone())];
        for _ in 0..self.quote {
            p.push(Span::styled("│ ", theme::faint()));
        }
        let depth = self.lists.len();
        if depth > 1 {
            p.push(Span::raw("  ".repeat(depth - 1)));
        }
        p
    }

    fn blank(&mut self) {
        if self.need_blank && !self.out.is_empty() {
            self.out.push(Line::default());
        }
        self.need_blank = false;
    }

    fn flush(&mut self) {
        if self.spans.is_empty() && self.marker.is_none() {
            return;
        }
        let base = self.base_prefix();
        let mut first = base.clone();
        let mut rest = base;
        if let Some(marker) = self.marker.take() {
            let w = width(&marker);
            first.push(Span::styled(marker, theme::dim()));
            rest.push(Span::raw(" ".repeat(w)));
        } else if !self.lists.is_empty() {
            // Continuation paragraph of a list item: align under its text.
            let w = 2;
            first.push(Span::raw(" ".repeat(w)));
            rest.push(Span::raw(" ".repeat(w)));
        }
        let spans = std::mem::take(&mut self.spans);
        self.written = 0;
        self.out.extend(wrap(&spans, self.cols, &first, &rest));
    }

    fn text(&mut self, t: &str) {
        if let Some(code) = self.code.as_mut() {
            code.push_str(t);
            return;
        }
        let style = self.style();
        self.put(Span::styled(t.to_owned(), style));
    }

    /// Adds to the open cell of a table, else to the paragraph.
    fn put(&mut self, span: Span<'static>) {
        match self.table.as_mut() {
            Some(table) => {
                if let Some(cell) = table.rows.last_mut().and_then(|r| r.last_mut()) {
                    cell.push(span);
                }
            }
            None => {
                self.written += width(&span.content);
                self.spans.push(span);
            }
        }
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.text(&t),
            Event::Code(t) => {
                let style = Style::default().fg(theme::CODE);
                let style = links::keep(style, self.style());
                self.put(Span::styled(t.into_string(), style));
            }
            Event::SoftBreak => {
                let wrapped = self.written >= WRAPPED_BY_HAND;
                self.text(if wrapped { " " } else { "\n" });
                self.written = 0;
            }
            Event::HardBreak => {
                self.text("\n");
                self.written = 0;
            }
            Event::Rule => {
                self.flush();
                self.blank();
                let w = self.cols.saturating_sub(self.indent.len()).min(60);
                self.out.push(Line::from(vec![
                    Span::raw(self.indent.clone()),
                    Span::styled("─".repeat(w), theme::faint()),
                ]));
                self.need_blank = true;
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "[x] " } else { "[ ] " };
                self.spans.push(Span::styled(mark, theme::dim()));
            }
            Event::Html(t) | Event::InlineHtml(t) => self.text(&t),
            Event::FootnoteReference(t) => self.text(&format!("[{t}]")),
            Event::InlineMath(t) | Event::DisplayMath(t) => self.text(&t),
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph if self.marker.is_none() => {
                self.blank();
            }
            Tag::Heading { level, .. } => {
                self.flush();
                self.blank();
                let style = match level {
                    HeadingLevel::H1 | HeadingLevel::H2 => {
                        theme::accent().add_modifier(Modifier::BOLD)
                    }
                    _ => theme::bold(),
                };
                self.push_style(style);
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.blank();
                self.quote += 1;
                self.push_style(theme::dim().add_modifier(Modifier::ITALIC));
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                self.blank();
                self.language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        let first = info.split([' ', ',', '{']).next();
                        first.unwrap_or_default().to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some(String::new());
            }
            Tag::List(start) => {
                self.flush();
                if self.lists.is_empty() {
                    self.blank();
                }
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    _ => "• ".to_owned(),
                };
                self.marker = Some(marker);
            }
            Tag::Emphasis => self.push_style(Style::default().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.push_style(theme::bold()),
            Tag::Strikethrough => {
                self.push_style(Style::default().add_modifier(Modifier::CROSSED_OUT))
            }
            Tag::Link { dest_url, .. } => {
                let link = links::style(&dest_url).unwrap_or_default();
                self.push_style(theme::accent().patch(link));
                self.link = Some((dest_url.into_string(), self.spans.len()));
            }
            Tag::Image { dest_url, .. } => {
                self.spans
                    .push(Span::styled(format!("[image {dest_url}] "), theme::dim()));
            }
            Tag::Table(align) => {
                self.flush();
                self.blank();
                self.table = Some(Table {
                    rows: Vec::new(),
                    align,
                    head_rows: 0,
                    in_head: false,
                });
            }
            Tag::TableHead => {
                if let Some(t) = self.table.as_mut() {
                    t.in_head = true;
                    t.rows.push(Vec::new());
                }
            }
            Tag::TableRow => {
                if let Some(t) = self.table.as_mut() {
                    t.rows.push(Vec::new());
                }
            }
            Tag::TableCell => {
                if let Some(row) = self.table.as_mut().and_then(|t| t.rows.last_mut()) {
                    row.push(Vec::new());
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                self.need_blank = true;
            }
            TagEnd::Heading(_) => {
                self.flush();
                self.pop_style();
                self.need_blank = true;
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote = self.quote.saturating_sub(1);
                self.pop_style();
                self.need_blank = true;
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.need_blank = true;
                }
            }
            TagEnd::Item => self.flush(),
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => self.pop_style(),
            TagEnd::Link => {
                self.pop_style();
                if let Some((dest, at)) = self.link.take() {
                    let cell = self.table.as_ref().and_then(|t| t.rows.last()?.last());
                    let shown: String = cell
                        .unwrap_or(&self.spans)
                        .iter()
                        .skip(if cell.is_some() { 0 } else { at })
                        .map(|s| s.content.as_ref())
                        .collect();
                    if !dest.is_empty() && shown != dest && !dest.starts_with('#') {
                        let link = links::style(&dest).unwrap_or_default();
                        self.put(Span::styled(" (", theme::dim()));
                        self.put(Span::styled(dest, theme::dim().patch(link)));
                        self.put(Span::styled(")", theme::dim()));
                    }
                }
            }
            TagEnd::TableHead => {
                if let Some(t) = self.table.as_mut() {
                    t.in_head = false;
                    t.head_rows = t.rows.len();
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.render_table(t);
                }
                self.need_blank = true;
            }
            _ => {}
        }
    }

    /// A thin frame with a rule under the head and between the columns; on
    /// every other row lies the surface. Cells wrap in their column when the
    /// table is wider than the screen.
    fn render_table(&mut self, t: Table) {
        let ncols = t.rows.iter().map(|r| r.len()).max().unwrap_or(0);
        let base = self.base_prefix();
        let before: usize = base.iter().map(|s| width(&s.content)).sum();
        // Air at both sides of a cell, and the lines.
        let around = 3 * ncols + 1;
        let room = self.cols.saturating_sub(before + around).max(ncols);
        if ncols == 0 {
            return;
        }
        let text = |cell: &[Span]| -> String { cell.iter().map(|s| s.content.as_ref()).collect() };
        let mut widths = vec![1usize; ncols];
        for (i, cell) in t.rows.iter().flat_map(|row| row.iter().enumerate()) {
            widths[i] = widths[i].max(width(&text(cell)));
        }
        // What a column needs when its head takes two rows.
        let mut needs = vec![1usize; ncols];
        for (ri, row) in t.rows.iter().enumerate() {
            for (i, cell) in row.iter().enumerate() {
                let all = width(&text(cell));
                let two_rows = |w: &usize| wrap(cell, *w, &[], &[]).len() <= 2;
                // Never inside a word.
                let word = text(cell).split_whitespace().map(width).max();
                let least = all.div_ceil(2).max(word.unwrap_or(0));
                let need = match ri < t.head_rows {
                    true => (least..all).find(two_rows).unwrap_or(all),
                    false => all,
                };
                needs[i] = needs[i].max(need);
            }
        }
        // What is too much goes from the heads first, then from the widest.
        while widths.iter().sum::<usize>() > room {
            let spare = (0..ncols).filter(|&i| widths[i] > needs[i]);
            let most = spare.max_by_key(|&i| widths[i] - needs[i]);
            let most = most.or((0..ncols).max_by_key(|&i| widths[i]));
            widths[most.unwrap_or(0)] -= 1;
        }
        let amounts = |i: usize| {
            let body = t.rows.iter().skip(t.head_rows);
            let cells = body.filter_map(|row| row.get(i)).map(|cell| text(cell));
            let none = |cell: &String| matches!(cell.trim(), "" | "-" | "–" | "—" | "n/a" | "N/A");
            let cells: Vec<String> = cells.filter(|cell| !none(cell)).collect();
            !cells.is_empty() && cells.iter().all(|cell| is_amount(cell))
        };
        // Words at the right are hard to read, even where the text asks for it.
        let to_right: Vec<bool> = (0..ncols)
            .map(|i| match t.align.get(i) {
                Some(Alignment::Right | Alignment::None) => amounts(i),
                _ => false,
            })
            .collect();
        let line = theme::faint();
        let rule = |left: &str, between: &str, right: &str| {
            let parts: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
            let rule = format!("{left}{}{right}", parts.join(between));
            Line::from([base.clone(), vec![Span::styled(rule, line)]].concat())
        };
        self.out.push(rule("╭", "┬", "╮"));
        for (ri, row) in t.rows.iter().enumerate() {
            let head = ri < t.head_rows;
            let ground = match ri.checked_sub(t.head_rows) {
                None => theme::bold(),
                Some(n) if n % 2 == 1 => theme::on_surface(),
                Some(_) => Style::default(),
            };
            let cell = |i: usize| row.get(i).map_or(&[][..], Vec::as_slice);
            let cells: Vec<Vec<Line>> = widths
                .iter()
                .enumerate()
                .map(|(i, w)| wrap(cell(i), *w, &[], &[]))
                .collect();
            let height = cells.iter().map(Vec::len).max().unwrap_or(1);
            for at in 0..height {
                let mut spans = vec![Span::raw(" ")];
                for (i, w) in widths.iter().enumerate() {
                    let cell = cells[i].get(at).map(|l| l.spans.clone());
                    let cell = cell.unwrap_or_default();
                    let used: usize = cell.iter().map(|s| width(&s.content)).sum();
                    let pad = Span::raw(" ".repeat(w.saturating_sub(used)));
                    match to_right[i] {
                        true => spans.extend([pad].into_iter().chain(cell)),
                        false => spans.extend(cell.into_iter().chain([pad])),
                    }
                    spans.push(Span::raw(" "));
                    if i + 1 < ncols {
                        spans.push(Span::styled("│", line));
                        spans.push(Span::raw(" "));
                    }
                }
                for span in &mut spans {
                    span.style = match head && span.content != "│" {
                        true => span.style.patch(ground),
                        false => ground.patch(span.style),
                    };
                }
                let side = || vec![Span::styled("│", line)];
                self.out
                    .push(Line::from([base.clone(), side(), spans, side()].concat()));
            }
            if head && ri + 1 == t.head_rows && t.rows.len() > t.head_rows {
                self.out.push(rule("├", "┼", "┤"));
            }
        }
        self.out.push(rule("╰", "┴", "╯"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::wrap::line_text;

    fn plain(md: &str, cols: usize) -> Vec<String> {
        let rows = render(md, cols, 0, &Pictures::default());
        rows.iter()
            .map(|row| line_text(row).trim_end().to_owned())
            .collect()
    }

    #[test]
    fn a_diagram_is_asked_for_only_when_it_is_complete() {
        let mut pictures = Pictures::default();
        pictures.on = true;
        let open = "look:\n\n```mermaid\nflowchart LR\n  a --> b\n";
        render(open, 40, 0, &pictures);
        assert!(pictures.take_wanted().is_empty());
        let rows = render(&format!("{open}```\n\nend"), 40, 0, &pictures);
        assert!(rows.iter().any(|row| line_text(row) == "drawing…"));
        let wanted = pictures.take_wanted();
        assert_eq!(wanted.len(), 1);
        pictures.drawn(wanted[0].key, Err("Unterminated node".into()));
        let rows = render(&format!("{open}```\n\nend"), 40, 0, &pictures);
        let why = "⚠ not drawn: Unterminated node";
        assert!(rows.iter().any(|row| line_text(row) == why));
    }

    #[test]
    fn numbers_that_are_multiplied_keep_their_stars() {
        let said = "19*21 is more than 17*23, and 2**3 or 3**2 too";
        assert_eq!(plain(said, 60), vec![said]);
        assert_eq!(
            plain("an *old* and **new** one", 60),
            ["an old and new one"]
        );
    }

    #[test]
    fn paragraphs_are_separated_by_one_blank_row() {
        assert_eq!(plain("one\n\ntwo", 40), vec!["one", "", "two"]);
    }

    #[test]
    fn short_lines_stay_lines_and_prose_wrapped_by_hand_flows() {
        let long = "word ".repeat(14).trim_end().to_owned();
        assert_eq!(plain("1\n**2**\n3", 40), ["1", "2", "3"]);
        assert_eq!(plain("- a\n  b", 40), ["• a", "  b"]);
        let text = format!("{long}\ngoes on\n1\n2");
        let first = format!("{long} goes on");
        assert_eq!(plain(&text, 100), [first.as_str(), "1", "2"]);
    }

    #[test]
    fn ordered_list_numbers_and_hangs() {
        let out = plain("1. first item wraps here\n2. second", 14);
        assert_eq!(out, vec!["1. first item", "   wraps here", "2. second"]);
    }

    #[test]
    fn nested_bullets_indent() {
        let out = plain("- a\n  - b\n- c", 40);
        assert_eq!(out, vec!["• a", "  • b", "• c"]);
    }

    #[test]
    fn code_block_keeps_lines_and_gutter() {
        let out = plain("text\n\n```rust\nfn main() {\n    x();\n}\n```", 40);
        assert_eq!(out, vec!["text", "", "▏ fn main() {", "▏     x();", "▏ }"]);
    }

    #[test]
    fn link_target_is_visible() {
        let out = plain("see [docs](https://x.dev)", 60);
        assert_eq!(out, vec!["see docs (https://x.dev)"]);
    }

    #[test]
    fn table_aligns_when_it_fits() {
        let out = plain("| a | bb |\n|---|---|\n| ccc | 1 |\n| `d` | 12ms |", 40);
        let table = [
            "╭─────┬──────╮",
            "│ a   │   bb │",
            "├─────┼──────┤",
            "│ ccc │    1 │",
            "│ d   │ 12ms │",
            "╰─────┴──────╯",
        ];
        assert_eq!(out, table);
        // Words stay at the left, a missing number changes nothing.
        let out = plain(
            "| a | b |\n|--:|--:|\n| 1 | word |\n| - | 100 |\n| 10 | x |",
            40,
        );
        assert_eq!(out[3..5], ["│  1 │ word │", "│  - │ 100  │"]);
    }

    #[test]
    fn a_wide_table_wraps_in_its_cells() {
        let out = plain("| a | b |\n|---|---|\n| one | two three four |", 20);
        assert_eq!(out[3..5], ["│ one │ two three  │", "│     │ four       │"]);
        // A long head wraps before the text under it does.
        let out = plain("| build time | b |\n|---|---|\n| 1 | two three |", 21);
        assert_eq!(out[4], "│     1 │ two three │");
        // But not inside a word.
        let text = "| Order | b |\n|---|---|\n| 3-11 | one two three four five |";
        assert_eq!(plain(text, 28)[1], "│ Order │ b                │");
        // Too narrow for anything: no panic.
        plain("| a | b | c |\n|---|---|---|\n| one | two | x |", 5);
    }

    #[test]
    fn indent_applies_to_every_row() {
        let rows = render("hello world", 9, 2, &Pictures::default());
        let out: Vec<String> = rows.iter().map(line_text).collect();
        assert_eq!(out, vec!["  hello", "  world"]);
    }
}
