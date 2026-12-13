//! Markdown to styled terminal rows: headings, emphasis, inline code, code
//! blocks with a gutter, nested lists with numbers and hanging indents,
//! quotes, rules, links (target kept visible so it can be copied) and
//! tables (aligned when they fit, one row per line when they do not).

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::theme;
use super::wrap::{width, wrap};

pub fn render(md: &str, cols: usize, indent: usize) -> Vec<Line<'static>> {
    let mut r = Renderer {
        cols,
        indent: " ".repeat(indent),
        out: Vec::new(),
        spans: Vec::new(),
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
    for event in Parser::new_ext(md, opts) {
        r.event(event);
    }
    r.flush();
    if r.out.is_empty() {
        r.out.push(Line::from(r.indent.clone()));
    }
    r.out
}

struct Table {
    rows: Vec<Vec<String>>,
    head_rows: usize,
    in_head: bool,
}

struct Renderer {
    cols: usize,
    indent: String,
    out: Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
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

impl Renderer {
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
        self.out.extend(wrap(&spans, self.cols, &first, &rest));
    }

    fn text(&mut self, t: &str) {
        if let Some(code) = self.code.as_mut() {
            code.push_str(t);
            return;
        }
        if let Some(table) = self.table.as_mut() {
            if let Some(cell) = table.rows.last_mut().and_then(|r| r.last_mut()) {
                cell.push_str(t);
            }
            return;
        }
        let style = self.style();
        self.spans.push(Span::styled(t.to_owned(), style));
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.text(&t),
            Event::Code(t) => {
                if let Some(table) = self.table.as_mut() {
                    if let Some(cell) = table.rows.last_mut().and_then(|r| r.last_mut()) {
                        cell.push_str(&t);
                    }
                } else {
                    self.spans.push(Span::styled(
                        t.into_string(),
                        Style::default().fg(theme::CODE),
                    ));
                }
            }
            Event::SoftBreak => self.text(" "),
            Event::HardBreak => self.text("\n"),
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
            Tag::Paragraph => {
                if self.marker.is_none() {
                    self.blank();
                }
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
            Tag::CodeBlock(_) => {
                self.flush();
                self.blank();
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
                self.push_style(theme::accent().add_modifier(Modifier::UNDERLINED));
                self.link = Some((dest_url.into_string(), self.spans.len()));
            }
            Tag::Image { dest_url, .. } => {
                self.spans
                    .push(Span::styled(format!("[image {dest_url}] "), theme::dim()));
            }
            Tag::Table(_) => {
                self.flush();
                self.blank();
                self.table = Some(Table {
                    rows: Vec::new(),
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
                    row.push(String::new());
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
            TagEnd::CodeBlock => {
                let code = self.code.take().unwrap_or_default();
                let mut first = self.base_prefix();
                if !self.lists.is_empty() {
                    first.push(Span::raw("  "));
                }
                first.push(Span::styled("▏ ", theme::faint()));
                let style = Style::default().fg(theme::CODE);
                for line in code.trim_end_matches('\n').split('\n') {
                    let spans = [Span::styled(line.to_owned(), style)];
                    self.out.extend(wrap(&spans, self.cols, &first, &first));
                }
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
                    let shown: String = self.spans[at.min(self.spans.len())..]
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect();
                    if !dest.is_empty() && shown != dest && !dest.starts_with('#') {
                        self.spans
                            .push(Span::styled(format!(" ({dest})"), theme::dim()));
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

    fn render_table(&mut self, t: Table) {
        let ncols = t.rows.iter().map(|r| r.len()).max().unwrap_or(0);
        if ncols == 0 {
            return;
        }
        let mut widths = vec![0usize; ncols];
        for row in &t.rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(width(cell.trim()));
            }
        }
        let base = self.base_prefix();
        let total: usize = widths.iter().sum::<usize>() + 3 * (ncols - 1) + width(&self.indent);
        if total <= self.cols {
            for (ri, row) in t.rows.iter().enumerate() {
                let head = ri < t.head_rows;
                let mut spans = base.clone();
                for (i, w) in widths.iter().enumerate() {
                    let cell = row.get(i).map(|c| c.trim()).unwrap_or("");
                    let pad = w.saturating_sub(width(cell));
                    let style = if head {
                        theme::bold()
                    } else {
                        Style::default()
                    };
                    spans.push(Span::styled(cell.to_owned(), style));
                    if i + 1 < ncols {
                        spans.push(Span::raw(" ".repeat(pad)));
                        spans.push(Span::styled(" │ ", theme::faint()));
                    }
                }
                self.out.push(Line::from(spans));
                if head && ri + 1 == t.head_rows {
                    let mut sep = base.clone();
                    let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
                    sep.push(Span::styled(rule.join("─┼─"), theme::faint()));
                    self.out.push(Line::from(sep));
                }
            }
        } else {
            // Too wide: one row per line, cells joined, header bold.
            for (ri, row) in t.rows.iter().enumerate() {
                let head = ri < t.head_rows;
                let text = row.iter().map(|c| c.trim()).collect::<Vec<_>>().join(" · ");
                let style = if head {
                    theme::bold()
                } else {
                    Style::default()
                };
                let mut rest = base.clone();
                rest.push(Span::raw("  "));
                self.out
                    .extend(wrap(&[Span::styled(text, style)], self.cols, &base, &rest));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::wrap::line_text;

    fn plain(md: &str, cols: usize) -> Vec<String> {
        render(md, cols, 0).iter().map(line_text).collect()
    }

    #[test]
    fn paragraphs_are_separated_by_one_blank_row() {
        assert_eq!(plain("one\n\ntwo", 40), vec!["one", "", "two"]);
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
        let out = plain("| a | bb |\n|---|---|\n| ccc | d |", 40);
        assert_eq!(out, vec!["a   │ bb", "────┼───", "ccc │ d"]);
    }

    #[test]
    fn indent_applies_to_every_row() {
        let out: Vec<String> = render("hello world", 9, 2).iter().map(line_text).collect();
        assert_eq!(out, vec!["  hello", "  world"]);
    }
}
