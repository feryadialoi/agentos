//! Markdown rendering into Ratatui lines.
//!
//! Parses with `pulldown-cmark` and emits styled spans using theme
//! colors. Streaming-safe: the input is the *whole* message text so
//! partial markdown degrades gracefully (an unclosed fence renders as
//! code).

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::text::Span;

use crate::highlight::{Highlighter, detect_lang};
use crate::theme::Theme;

/// Renders markdown text into wrapped-ready lines. Line wrapping happens
/// later at draw time — here we produce logical lines with exact spans.
pub fn render_markdown(text: &str, theme: &Theme) -> Vec<ratatui::text::Line<'static>> {
    let mut lines: Vec<ratatui::text::Line<'static>> = Vec::new();
    let highlighter = Highlighter::new(code_palette(theme));

    let parser = Parser::new_ext(text, Options::ENABLE_STRIKETHROUGH);
    let mut spans: Vec<ratatui::text::Span<'static>> = Vec::new();
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut list_depth = 1usize;
    let mut strong_stack: Vec<usize> = Vec::new();

    for event in parser {
        match event {
            Event::Start(tag) => match &tag {
                Tag::Paragraph if !spans.is_empty() => {
                    lines.push(ratatui::text::Line::from(std::mem::take(&mut spans)));
                    lines.push(ratatui::text::Line::default());
                }
                Tag::Heading { level, .. } => {
                    if !spans.is_empty() {
                        lines.push(ratatui::text::Line::from(std::mem::take(&mut spans)));
                    }
                    let rank = heading_rank(level);
                    lines.extend(heading_prefix(rank));
                    spans.push(ratatui::text::Span::styled(
                        String::new(),
                        heading_style(*level, theme),
                    ));
                }
                Tag::CodeBlock(kind) => {
                    in_code = true;
                    code_lang = match kind {
                        CodeBlockKind::Indented => String::new(),
                        CodeBlockKind::Fenced(lang) => lang.to_string(),
                    };
                    if !spans.is_empty() {
                        lines.push(ratatui::text::Line::from(std::mem::take(&mut spans)));
                    }
                }
                Tag::Strong | Tag::Emphasis => {
                    strong_stack.push(spans.len());
                }
                Tag::Strikethrough => {}
                Tag::List(_) => list_depth += 1,
                Tag::Item => {
                    if !spans.is_empty() {
                        lines.push(ratatui::text::Line::from(std::mem::take(&mut spans)));
                    }
                    spans.push(ratatui::text::Span::raw(
                        "  ".repeat(list_depth.saturating_sub(1)),
                    ));
                    spans.push(ratatui::text::Span::styled(
                        "• ".to_owned(),
                        ratatui::style::Style::new().fg(theme.tokens.accent),
                    ));
                }
                Tag::BlockQuote(_) => {
                    spans.push(ratatui::text::Span::styled(
                        "▏ ".to_owned(),
                        ratatui::style::Style::new().fg(theme.tokens.foreground_muted),
                    ));
                }
                Tag::TableCell => {}
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph if !spans.is_empty() => {
                    lines.push(ratatui::text::Line::from(std::mem::take(&mut spans)));
                    lines.push(ratatui::text::Line::default());
                }
                TagEnd::Heading(_) => {
                    lines.push(ratatui::text::Line::from(std::mem::take(&mut spans)));
                    lines.push(ratatui::text::Line::default());
                }
                TagEnd::CodeBlock => {
                    in_code = false;
                    code_lang.clear();
                }
                TagEnd::Strong | TagEnd::Emphasis => {
                    // Apply the emphasis retroactively from the marker
                    // index to the end of the pending spans.
                    let Some(start) = strong_stack.pop() else {
                        continue;
                    };
                    let bold = ratatui::style::Modifier::BOLD;
                    let italic = ratatui::style::Modifier::ITALIC;
                    let modifier = match tag {
                        TagEnd::Strong => bold,
                        _ => italic,
                    };
                    for span in spans.iter_mut().skip(start) {
                        *span = Span::styled(
                            span.content.to_string(),
                            span.style.add_modifier(modifier),
                        );
                    }
                }
                TagEnd::List(_) => list_depth = list_depth.saturating_sub(1),
                TagEnd::Item => {}
                TagEnd::BlockQuote(_) => {}
                _ => {}
            },
            Event::Text(t) => {
                if in_code {
                    let lang = detect_lang(&code_lang);
                    for code_line in t.lines() {
                        let mut row = vec![ratatui::text::Span::raw("  ".to_owned())];
                        row.extend(highlighter.line(lang, code_line));
                        lines.push(ratatui::text::Line::from(row));
                    }
                } else {
                    spans.push(ratatui::text::Span::raw(t.to_string()));
                }
            }
            Event::Code(c) => {
                spans.push(ratatui::text::Span::styled(
                    format!(" {c} "),
                    ratatui::style::Style::new()
                        .fg(theme.tokens.accent)
                        .bg(theme.tokens.code_background),
                ));
            }
            Event::Html(h) | Event::InlineHtml(h) => {
                spans.push(ratatui::text::Span::styled(
                    h.to_string(),
                    ratatui::style::Style::new().fg(theme.tokens.foreground_muted),
                ));
            }
            Event::SoftBreak | Event::HardBreak => {
                spans.push(ratatui::text::Span::raw(" ".to_owned()));
            }
            Event::FootnoteReference(rr) => {
                spans.push(ratatui::text::Span::styled(
                    format!("[{rr}]"),
                    ratatui::style::Style::new().fg(theme.tokens.primary),
                ));
            }
            Event::TaskListMarker(_) => {}
            _ => {}
        }
    }
    if !spans.is_empty() {
        lines.push(ratatui::text::Line::from(spans));
    }
    lines
}

fn code_palette(theme: &Theme) -> crate::highlight::CodePalette {
    crate::highlight::CodePalette {
        keyword: theme.tokens.secondary,
        string: theme.tokens.success,
        comment: theme.tokens.foreground_muted,
        number: theme.tokens.warning,
        function: theme.tokens.primary,
        attr: theme.tokens.secondary,
        base: theme.tokens.foreground,
        added: theme.tokens.success,
        removed: theme.tokens.error,
    }
}

fn heading_rank(level: &HeadingLevel) -> usize {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        _ => 3,
    }
}

fn heading_prefix(rank: usize) -> Vec<ratatui::text::Line<'static>> {
    match rank {
        1 => vec![ratatui::text::Line::default()],
        _ => vec![],
    }
}

fn heading_style(level: HeadingLevel, theme: &Theme) -> ratatui::style::Style {
    let bold = ratatui::style::Modifier::BOLD;
    let base = ratatui::style::Style::new()
        .fg(theme.tokens.primary)
        .add_modifier(bold);
    match level {
        HeadingLevel::H1 | HeadingLevel::H2 => base,
        _ => ratatui::style::Style::new().add_modifier(bold),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorDepth, ThemeId};

    fn theme() -> Theme {
        Theme::resolve(ThemeId::AgentosDark, ColorDepth::Palette256)
    }

    #[test]
    fn headings_and_paragraphs() {
        let lines = render_markdown("# Title\n\nHello **world**.", &theme());
        let plain: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();
        assert!(plain.contains(&"Title".to_owned()));
        assert!(plain.contains(&"Hello world.".to_owned()));
    }

    #[test]
    fn code_fences_get_styled_and_prefixed() {
        let md = "```rust\nfn main() {}\n```";
        let lines = render_markdown(md, &theme());
        let has_code = lines.iter().any(|l| {
            let joined: String = l.spans.iter().map(|s| s.content.to_string()).collect();
            joined.contains("fn main")
        });
        assert!(has_code);
    }

    #[test]
    fn inline_code_is_marked() {
        let lines = render_markdown("use the `/model` command", &theme());
        assert!(
            lines
                .iter()
                .any(|l| l.spans.iter().any(|s| s.content.contains("/model")))
        );
    }
}
