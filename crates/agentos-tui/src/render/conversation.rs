//! Conversation viewport: item -> styled lines with a width-keyed cache.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::state::AppState;
use crate::theme::{Theme, Tone};
use crate::transcript::{BlockKind, RunOutcome, ToolBlock};

/// One cached item: its wrapped lines at a given render width.
#[derive(Debug, Clone)]
pub struct LineCache {
    pub width: u16,
    pub lines: Vec<Line<'static>>,
}

impl LineCache {
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }
}

/// Renders the visible window of the transcript.
///
/// Only the lines intersecting the viewport are materialized: per-item
/// line caches sum to the total; items wholly outside the window are
/// skipped without touching their spans.
pub fn render_viewport(frame: &mut Frame, area: Rect, state: &mut AppState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let width = area.width;
    if !state.cache_valid_for(width) {
        state.invalidate_layout();
        state.cache_width_mut(width);
    }

    // (Re)wrap only items whose cache is missing.
    let count = state.blocks.len();
    for index in 0..count {
        let missing = state
            .line_cache()
            .get(index)
            .is_none_or(|slot| slot.is_none());
        if !missing {
            continue;
        }
        let block = state.blocks[index].clone();
        let theme = state.theme;
        let mut slot = None;
        let _ = item_lines(&block, width, &theme, &mut slot);
        let cache = state.line_cache_mut();
        if cache.len() <= index {
            cache.resize(index + 1, None);
        }
        cache[index] = slot;
    }

    let total_lines: usize = state
        .line_cache()
        .iter()
        .filter_map(|c| c.as_ref())
        .map(|c| c.line_count())
        .sum();

    let height = area.height as usize;
    let offset = state.scroll_from_tail.unwrap_or(0) as usize;
    let offset = offset.min(total_lines.saturating_sub(height));
    let window_start = total_lines.saturating_sub(offset + height);

    // Materialize the window: skip cached items fully outside it.
    let theme = state.theme;
    let _ = theme;
    let mut images: Vec<Line<'static>> = Vec::with_capacity(height);
    let mut consumed = 0usize;
    for slot in state.line_cache().iter() {
        let Some(cache) = slot else { continue };
        let item_count = cache.line_count();
        let item_start = consumed;
        consumed += item_count;
        if consumed <= window_start || item_start >= window_start + height {
            continue;
        }
        let from = window_start.saturating_sub(item_start);
        let upto = (window_start + height - item_start).min(item_count);
        images.extend(cache.lines[from..upto].to_vec());
    }
    while images.len() < height {
        images.push(Line::default());
    }
    images.truncate(height);

    frame.render_widget(Paragraph::new(images), area);
}

/// Builds (and caches) the wrapped lines of one block at `width`.
pub fn item_lines<'a>(
    item: &BlockKind,
    width: u16,
    theme: &Theme,
    cache: &'a mut Option<LineCache>,
) -> &'a [Line<'static>] {
    let valid = cache.as_ref().is_some_and(|c| c.width == width);
    if !valid {
        let lines = encode_item(item, width, theme);
        *cache = Some(LineCache { width, lines });
    }
    cache
        .as_ref()
        .map(|c| c.lines.as_slice())
        .expect("cache present after fill")
}

fn wrap_width(width: u16) -> u16 {
    width.max(20)
}

/// Greedy grapheme-aware wrap preserving span styles. Word preference:
/// wraps at the last breakable boundary inside the row when one exists.
fn wrap_spans(spans: &[Span<'static>], width: u16) -> Vec<Vec<Span<'static>>> {
    let max = wrap_width(width) as usize;
    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut col = 0usize;

    for span in spans {
        let style = span.style;
        let text = span.content.to_string();
        let mut chunk = String::new();
        let mut chunk_cells = 0usize;
        let mut last_space: Option<usize> = None; // grapheme index in chunk

        let flush_row = |rows: &mut Vec<Vec<Span<'static>>>,
                         chunk: &mut String,
                         col: &mut usize,
                         hard: bool| {
            if !chunk.is_empty() {
                rows.last_mut()
                    .expect("row exists")
                    .push(Span::styled(std::mem::take(chunk), style));
            }
            if hard {
                rows.push(Vec::new());
                *col = 0;
            }
        };

        let graphemes: Vec<&str> = text.graphemes(true).collect();
        let mut gi = 0;
        while gi < graphemes.len() {
            let g = graphemes[gi];
            let gw = g.width().max(1);
            let is_space = g.chars().all(char::is_whitespace) && !g.contains('\n');

            if gw > max {
                // A single glyph wider than the row: place it alone.
                chunk.clear();
                flush_row(&mut rows, &mut chunk, &mut col, false);
                rows.last_mut()
                    .expect("row exists")
                    .push(Span::styled(g.to_owned(), style));
                rows.push(Vec::new());
                col = 0;
                gi += 1;
                continue;
            }
            if chunk_cells + gw > max {
                // wrap: prefer the last space if it splits mid-word
                let split_at = last_space
                    .map(|idx| idx + 1)
                    .unwrap_or(chunk.graphemes(true).count());
                let head: String = chunk.graphemes(true).take(split_at).collect();
                let mut tail: String = chunk
                    .graphemes(true)
                    .skip(split_at)
                    .collect::<Vec<_>>()
                    .concat();
                chunk = head;
                flush_row(&mut rows, &mut chunk, &mut col, true);
                chunk = std::mem::take(&mut tail);
                chunk_cells = chunk.width();
                last_space = None;
                // the current grapheme will be appended next iteration
                if chunk_cells + gw <= max {
                    chunk.push_str(g);
                    chunk_cells += gw;
                    gi += 1;
                    continue;
                }
                continue;
            }
            if is_space && chunk_cells + gw <= max {
                last_space = Some(chunk.graphemes(true).count());
            }
            chunk.push_str(g);
            chunk_cells += gw;
            col += gw;
            gi += 1;
        }
        flush_row(&mut rows, &mut chunk, &mut col, false);
    }

    rows.into_iter().filter(|r| !r.is_empty()).collect()
}

fn label_line(label: &str, color: ratatui::style::Color, bold: bool) -> Line<'static> {
    Line::from(vec![Span::styled(
        label.to_owned(),
        Style::new().fg(color).add_modifier(if bold {
            Modifier::BOLD
        } else {
            Modifier::empty()
        }),
    )])
}

/// Encodes one block to its final display lines (before wrapping). The
/// input lines are reason-capable; wrap happens in `encode_item`.
fn encode_item(item: &BlockKind, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let width = wrap_width(width);
    match item {
        BlockKind::User { text } => {
            let mut out = vec![label_line("› you ", theme.tokens.secondary, true)];
            out.extend(
                wrap_spans(&[Span::raw(text.clone())], width.saturating_sub(2))
                    .into_iter()
                    .map(|mut row| {
                        let mut all = vec![Span::raw("  ".to_owned())];
                        all.append(&mut row);
                        Line::from(all)
                    }),
            );
            out.push(Line::default());
            out
        }
        BlockKind::Assistant { text, streaming } => {
            let mut out = vec![label_line("◆ agentos ", theme.tokens.primary, true)];
            let md = crate::markdown::render_markdown(text, theme);
            for md_line in md {
                let mut wrapped = wrap_spans(&md_line.spans, width.saturating_sub(2));
                for row in wrapped.iter_mut() {
                    row.insert(0, Span::raw("  ".to_owned()));
                }
                out.extend(wrapped.into_iter().map(Line::from));
            }
            if *streaming {
                out.push(Line::from(Span::styled(
                    "▮ ".to_owned(),
                    Style::new().fg(theme.tokens.accent),
                )));
            }
            out.push(Line::default());
            out
        }
        BlockKind::Tool(tool) => tool_lines(tool, width, theme),
        BlockKind::Notice { tone, text } => {
            let glyph = match tone {
                Tone::Error => "×",
                Tone::Warning => "!",
                _ => "•",
            };
            let mut out = vec![Line::from(Span::styled(
                format!("{glyph} {text}"),
                Style::new().fg(theme.tokens.tone(*tone)),
            ))];
            out.push(Line::default());
            out
        }
        BlockKind::RunResult {
            outcome,
            usage,
            turns,
        } => match outcome {
            RunOutcome::Completed => {
                let tail = usage
                    .map(|u| format!(" · {}", u.label()))
                    .unwrap_or_default();
                out_banner(
                    theme,
                    "✓ run completed",
                    &format!("{turns} turn(s){tail}"),
                    Tone::Success,
                )
            }
            RunOutcome::Cancelled => out_banner(
                theme,
                "⊘ run cancelled",
                "the session kept its history",
                Tone::Muted,
            ),
            RunOutcome::Failed(error) => {
                let mut out = out_banner(theme, "✗ run failed", "", Tone::Error);
                out.extend(
                    wrap_spans(&[Span::raw(error.clone())], width.saturating_sub(4))
                        .into_iter()
                        .map(|mut row| {
                            let mut all = vec![Span::raw("    ".to_owned())];
                            all.append(&mut row);
                            Line::from(all)
                        }),
                );
                out.push(Line::default());
                out
            }
        },
    }
}

fn out_banner(theme: &Theme, headline: &str, detail: &str, tone: Tone) -> Vec<Line<'static>> {
    let mut row = vec![Span::styled(
        headline.to_owned(),
        Style::new()
            .fg(theme.tokens.tone(tone))
            .add_modifier(Modifier::BOLD),
    )];
    if !detail.is_empty() {
        row.push(Span::styled(
            format!(" {detail}"),
            Style::new().fg(theme.tokens.foreground_muted),
        ));
    }
    vec![Line::from(row), Line::default()]
}

fn tool_lines(tool: &ToolBlock, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let glyph = tool.status.glyph();
    let summary = truncate_to_width(&tool.summary, wrap_width(width).saturating_sub(20) as usize);
    let head = Span::styled(
        format!("  {} {} ", glyph, tool.kind.verb()),
        Style::new()
            .fg(theme.tokens.tone(tool.status.tone()))
            .add_modifier(Modifier::BOLD),
    );
    out.push(Line::from(vec![
        head,
        Span::styled(
            format!("{} ", tool.kind.glyph()),
            Style::new().fg(theme.tokens.foreground_muted),
        ),
        Span::raw(summary.to_owned()),
    ]));
    let mut meta = String::new();
    if let Some(dur) = tool.duration_ms {
        meta.push_str(&format!("{dur}ms"));
    }
    if let Some(bytes) = tool.output_bytes {
        if !meta.is_empty() {
            meta.push_str(" · ");
        }
        meta.push_str(&format!("{bytes} B"));
    }
    if !meta.is_empty() {
        out.push(Line::from(Span::styled(
            format!("    {meta}"),
            Style::new().fg(theme.tokens.foreground_muted),
        )));
    }
    if let Some(error) = &tool.error {
        out.extend(
            wrap_spans(
                &[Span::raw(error.clone())],
                wrap_width(width).saturating_sub(4),
            )
            .into_iter()
            .map(|mut row| {
                let mut all = vec![Span::styled(
                    "    ".to_owned(),
                    Style::new().fg(theme.tokens.error),
                )];
                all.append(&mut row);
                Line::from(all)
            }),
        );
    }
    if tool.expanded {
        let mut body = tool.output_preview.clone().unwrap_or_default();
        if body.is_empty() {
            body = tool.input_json.clone();
        }
        out.extend(
            wrap_spans(
                &[Span::raw(body.clone())],
                wrap_width(width).saturating_sub(4),
            )
            .into_iter()
            .map(|mut row| {
                let mut all = vec![Span::raw("    ".to_owned())];
                all.append(&mut row);
                Line::from(all)
            })
            .take(40),
        );
    }
    out.push(Line::default());
    out
}

fn truncate_to_width(s: &str, max_cells: usize) -> String {
    let mut out = String::new();
    let mut cells = 0usize;
    for g in s.graphemes(true) {
        let w = g.width();
        if cells + w > max_cells.saturating_sub(1) {
            out.push('…');
            break;
        }
        cells += w;
        out.push_str(g);
    }
    if out.is_empty() { s.to_owned() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorDepth, ThemeId};
    use crate::transcript::{ToolKind, ToolStatus, UsageView};

    fn theme() -> Theme {
        Theme::resolve(ThemeId::AgentosDark, ColorDepth::Palette256)
    }

    #[test]
    fn wraps_long_user_text() {
        let theme = theme();
        let long = "the quick brown fox jumps over the lazy dog and repeats over and over once more for width".repeat(3);
        let lines = encode_item(&BlockKind::User { text: long }, 40, &theme);
        for line in &lines {
            let w: usize = line.spans.iter().map(|s| s.width()).sum();
            assert!(w <= 40, "width {w} exceeded 40");
        }
    }

    #[test]
    fn tool_lines_show_status_glyph() {
        let theme = theme();
        let tool = ToolBlock {
            call_id: "c".into(),
            tool: "shell".into(),
            kind: ToolKind::Shell,
            summary: "cargo test".into(),
            input_json: "{}".into(),
            output_preview: None,
            detail_pages: vec![],
            status: ToolStatus::Succeeded,
            duration_ms: Some(240),
            output_bytes: Some(128),
            error: None,
            side_effect: None,
            expanded: false,
        };
        let lines = encode_item(&BlockKind::Tool(tool), 80, &theme);
        assert!(
            lines
                .iter()
                .any(|l| l.spans.iter().any(|s| s.content.contains("✓")))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.spans.iter().any(|s| s.content.contains("240ms")))
        );
    }

    #[test]
    fn streaming_body_has_cursor_line() {
        let theme = theme();
        let lines = encode_item(
            &BlockKind::Assistant {
                text: "…".into(),
                streaming: true,
            },
            80,
            &theme,
        );
        assert!(
            lines
                .iter()
                .any(|l| l.spans.iter().any(|s| s.content.contains("▮")))
        );
    }

    #[test]
    fn usage_view_label() {
        let usage = UsageView {
            input_tokens: 9,
            output_tokens: 8,
        };
        assert_eq!(usage.label(), "9 ↓ ↑ 8 tok");
    }
}
