//! Word wrapping of styled text into terminal rows, and column helpers for
//! text selection. Widths are display columns (wide CJK characters count 2).

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::links;

pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// One grapheme with its style and display width.
#[derive(Clone)]
struct Cell {
    g: String,
    style: Style,
    w: usize,
}

fn cells(spans: &[Span<'_>]) -> Vec<Cell> {
    let mut out = Vec::new();
    for span in spans {
        for g in span.content.graphemes(true) {
            let g = if g == "\t" { "    " } else { g };
            out.push(Cell {
                g: g.to_owned(),
                style: span.style,
                w: width(g),
            });
        }
    }
    out
}

fn is_space(c: &Cell) -> bool {
    c.g.chars().all(|ch| ch == ' ')
}

/// Wraps styled text to `width` columns. `first` prefixes the first row and
/// `rest` every following row (hanging indent, quote bars, gutters). A `\n`
/// inside the text starts a new row. Always returns at least one row. Web
/// addresses become links.
pub fn wrap(
    spans: &[Span<'_>],
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
) -> Vec<Line<'static>> {
    let first_w = prefix_width(first);
    let rest_w = prefix_width(rest);
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    let mut paragraph: Vec<Cell> = Vec::new();
    let marked = links::mark(spans);
    for c in marked.as_deref().map_or_else(|| cells(spans), cells) {
        if c.g == "\n" || c.g == "\r\n" {
            wrap_paragraph(&paragraph, width, first_w, rest_w, &mut rows);
            paragraph.clear();
        } else {
            paragraph.push(c);
        }
    }
    wrap_paragraph(&paragraph, width, first_w, rest_w, &mut rows);

    rows.into_iter()
        .enumerate()
        .map(|(i, row)| {
            let mut out: Vec<Span<'static>> = if i == 0 { first } else { rest }.to_vec();
            let mut text: Vec<Span<'static>> = Vec::new();
            for c in row {
                match text.last_mut() {
                    Some(last) if last.style == c.style => last.content.to_mut().push_str(&c.g),
                    _ => text.push(Span::styled(c.g, c.style)),
                }
            }
            out.extend(text);
            Line::from(out)
        })
        .collect()
}

fn prefix_width(p: &[Span<'_>]) -> usize {
    p.iter().map(|s| width(&s.content)).sum()
}

/// Greedy word wrap of one paragraph, appending rows. The room of a row is
/// the width less the prefix it will get (`first_w` only for row 0).
fn wrap_paragraph(
    para: &[Cell],
    width: usize,
    first_w: usize,
    rest_w: usize,
    rows: &mut Vec<Vec<Cell>>,
) {
    let room = |rows: &Vec<Vec<Cell>>| -> usize {
        let p = if rows.is_empty() { first_w } else { rest_w };
        width.saturating_sub(p).max(1)
    };
    let mut tokens: Vec<(bool, Vec<Cell>)> = Vec::new();
    for c in para {
        let space = is_space(c);
        match tokens.last_mut() {
            Some((s, v)) if *s == space => v.push(c.clone()),
            _ => tokens.push((space, vec![c.clone()])),
        }
    }
    let mut line: Vec<Cell> = Vec::new();
    let mut line_w = 0usize;
    let mut pending: Vec<Cell> = Vec::new();
    for (i, (space, tok)) in tokens.into_iter().enumerate() {
        if space {
            // Leading spaces are kept (indented code, nested text); spaces
            // at a wrap point are dropped.
            if i == 0 {
                line_w += tok.iter().map(|c| c.w).sum::<usize>();
                line.extend(tok);
            } else {
                pending = tok;
            }
            continue;
        }
        let tok_w: usize = tok.iter().map(|c| c.w).sum();
        let pend_w: usize = pending.iter().map(|c| c.w).sum();
        if line_w + pend_w + tok_w <= room(rows) {
            line_w += pend_w + tok_w;
            line.append(&mut pending);
            line.extend(tok);
            continue;
        }
        pending.clear();
        if !line.is_empty() {
            rows.push(std::mem::take(&mut line));
            line_w = 0;
        }
        if tok_w <= room(rows) {
            line_w = tok_w;
            line.extend(tok);
            continue;
        }
        // A word longer than a row: break it by grapheme.
        for c in tok {
            if line_w + c.w > room(rows) && !line.is_empty() {
                rows.push(std::mem::take(&mut line));
                line_w = 0;
            }
            line_w += c.w;
            line.push(c);
        }
    }
    rows.push(line);
}

/// The plain text of a rendered row.
pub fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// The part of `s` between display columns `start` (inclusive) and `end`
/// (exclusive). A wide character is included when it starts inside the
/// range.
pub fn slice_cols(s: &str, start: usize, end: usize) -> String {
    let mut col = 0usize;
    let mut out = String::new();
    for g in s.graphemes(true) {
        if col >= end {
            break;
        }
        if col >= start {
            out.push_str(g);
        }
        col += width(g);
    }
    out
}

/// Truncates to `max` display columns, ending with `…` when cut.
pub fn truncate(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0;
    for g in s.graphemes(true) {
        let gw = width(g);
        if w + gw > max - 1 {
            break;
        }
        out.push_str(g);
        w += gw;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(line_text).collect()
    }

    #[test]
    fn wraps_at_word_boundaries() {
        let out = wrap(&[Span::raw("the quick brown fox jumps")], 10, &[], &[]);
        assert_eq!(texts(&out), vec!["the quick", "brown fox", "jumps"]);
    }

    #[test]
    fn hanging_prefix_applies_to_following_rows() {
        let out = wrap(
            &[Span::raw("one two three four")],
            9,
            &[Span::raw("- ")],
            &[Span::raw("  ")],
        );
        assert_eq!(texts(&out), vec!["- one two", "  three", "  four"]);
    }

    #[test]
    fn long_word_is_broken() {
        let out = wrap(&[Span::raw("abcdefghij")], 4, &[], &[]);
        assert_eq!(texts(&out), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn newline_starts_new_row_with_rest_prefix() {
        let out = wrap(
            &[Span::raw("a\nb")],
            10,
            &[Span::raw("> ")],
            &[Span::raw("| ")],
        );
        assert_eq!(texts(&out), vec!["> a", "| b"]);
    }

    #[test]
    fn empty_text_gives_one_row() {
        let out = wrap(&[Span::raw("")], 10, &[Span::raw("x")], &[]);
        assert_eq!(texts(&out), vec!["x"]);
    }

    #[test]
    fn wide_characters_count_two_columns() {
        let out = wrap(&[Span::raw("你好 世界")], 5, &[], &[]);
        assert_eq!(texts(&out), vec!["你好", "世界"]);
        assert_eq!(slice_cols("a你b", 1, 3), "你");
    }

    #[test]
    fn slice_cols_ranges() {
        assert_eq!(slice_cols("hello world", 6, 11), "world");
        assert_eq!(slice_cols("hi", 0, 10), "hi");
    }
}
