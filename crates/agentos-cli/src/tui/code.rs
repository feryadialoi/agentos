//! Syntax colors for code in answers and diffs, with tree-sitter. The
//! colors are the terminal's own palette, as in CodeOS, where this comes
//! from. Code that has no grammar here stays plain.

use std::path::Path;
use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Language {
    Rust,
    Go,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Json,
    Shell,
    Toml,
    Yaml,
    Html,
    Css,
}

/// Larger texts stay plain, so that drawing never waits for a parser.
const MAX_BYTES: usize = 200_000;

const NAMES: &[&str] = &[
    "attribute",
    "boolean",
    "comment",
    "constant",
    "constant.builtin",
    "constructor",
    "escape",
    "function",
    "function.builtin",
    "function.macro",
    "function.method",
    "keyword",
    "label",
    "module",
    "number",
    "property",
    "string",
    "string.special",
    "tag",
    "type",
    "type.builtin",
    "variable.builtin",
    "variable.parameter",
];

impl Language {
    pub fn of_path(path: &str) -> Option<Self> {
        Self::named(Path::new(path).extension()?.to_str()?)
    }

    /// The language of a file extension or of a Markdown code fence.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "rs" | "rust" => Self::Rust,
            "go" | "golang" => Self::Go,
            "py" | "pyi" | "python" => Self::Python,
            "js" | "mjs" | "cjs" | "jsx" | "javascript" => Self::JavaScript,
            "ts" | "mts" | "cts" | "typescript" => Self::TypeScript,
            "tsx" => Self::Tsx,
            "json" | "jsonc" => Self::Json,
            "sh" | "bash" | "zsh" | "shell" => Self::Shell,
            "toml" => Self::Toml,
            "yaml" | "yml" => Self::Yaml,
            "html" | "htm" | "xml" | "svg" => Self::Html,
            "css" => Self::Css,
            _ => return None,
        })
    }

    fn config(self) -> Option<&'static HighlightConfiguration> {
        static CONFIGS: [OnceLock<Option<HighlightConfiguration>>; 12] =
            [const { OnceLock::new() }; 12];
        CONFIGS[self as usize]
            .get_or_init(|| {
                let ts = || {
                    format!(
                        "{}\n{}",
                        tree_sitter_typescript::HIGHLIGHTS_QUERY,
                        tree_sitter_javascript::HIGHLIGHT_QUERY
                    )
                };
                let (grammar, query): (tree_sitter::Language, String) = match self {
                    Self::Rust => (
                        tree_sitter_rust::LANGUAGE.into(),
                        tree_sitter_rust::HIGHLIGHTS_QUERY.into(),
                    ),
                    Self::Go => (
                        tree_sitter_go::LANGUAGE.into(),
                        tree_sitter_go::HIGHLIGHTS_QUERY.into(),
                    ),
                    Self::Python => (
                        tree_sitter_python::LANGUAGE.into(),
                        tree_sitter_python::HIGHLIGHTS_QUERY.into(),
                    ),
                    Self::JavaScript => (
                        tree_sitter_javascript::LANGUAGE.into(),
                        tree_sitter_javascript::HIGHLIGHT_QUERY.into(),
                    ),
                    Self::TypeScript => (tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(), ts()),
                    Self::Tsx => (tree_sitter_typescript::LANGUAGE_TSX.into(), ts()),
                    Self::Json => (
                        tree_sitter_json::LANGUAGE.into(),
                        tree_sitter_json::HIGHLIGHTS_QUERY.into(),
                    ),
                    Self::Shell => (
                        tree_sitter_bash::LANGUAGE.into(),
                        tree_sitter_bash::HIGHLIGHT_QUERY.into(),
                    ),
                    Self::Toml => (
                        tree_sitter_toml_ng::LANGUAGE.into(),
                        tree_sitter_toml_ng::HIGHLIGHTS_QUERY.into(),
                    ),
                    Self::Yaml => (
                        tree_sitter_yaml::LANGUAGE.into(),
                        tree_sitter_yaml::HIGHLIGHTS_QUERY.into(),
                    ),
                    Self::Html => (
                        tree_sitter_html::LANGUAGE.into(),
                        tree_sitter_html::HIGHLIGHTS_QUERY.into(),
                    ),
                    Self::Css => (
                        tree_sitter_css::LANGUAGE.into(),
                        tree_sitter_css::HIGHLIGHTS_QUERY.into(),
                    ),
                };
                let mut config =
                    HighlightConfiguration::new(grammar, "code", &query, "", "").ok()?;
                config.configure(NAMES);
                Some(config)
            })
            .as_ref()
    }
}

fn style(name: &str) -> Style {
    let fg = |c| Style::default().fg(c);
    match name {
        "keyword" => fg(Color::Magenta),
        "function" | "function.builtin" | "function.method" | "tag" => fg(Color::Blue),
        "function.macro" => fg(Color::LightMagenta),
        "type" | "type.builtin" | "constructor" => fg(Color::Yellow),
        "string" | "string.special" => fg(Color::Green),
        "escape" => fg(Color::LightCyan),
        "comment" => fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
        "number" | "boolean" | "constant" | "constant.builtin" => fg(Color::Cyan),
        "property" => fg(Color::LightBlue),
        "attribute" | "label" => fg(Color::LightYellow),
        "module" | "variable.builtin" => fg(Color::LightRed),
        "variable.parameter" => fg(Color::LightCyan),
        _ => Style::default(),
    }
}

/// The lines of `source` in color. Always as many as `source.lines()`.
pub fn lines(language: Option<Language>, source: &str) -> Vec<Vec<Span<'static>>> {
    colored(language, source).unwrap_or_else(|| {
        source
            .lines()
            .map(|l| vec![Span::raw(l.to_owned())])
            .collect()
    })
}

fn colored(language: Option<Language>, source: &str) -> Option<Vec<Vec<Span<'static>>>> {
    if source.len() > MAX_BYTES {
        return None;
    }
    let config = language?.config()?;
    let mut highlighter = Highlighter::new();
    let events = highlighter
        .highlight(config, source.as_bytes(), None, None, |_| None)
        .ok()?;
    let mut out = vec![Vec::new()];
    let mut names: Vec<usize> = Vec::new();
    for event in events {
        match event.ok()? {
            HighlightEvent::HighlightStart(h) => names.push(h.0),
            HighlightEvent::HighlightEnd => {
                names.pop();
            }
            HighlightEvent::Source { start, end } => {
                let style = names.last().map(|n| style(NAMES[*n])).unwrap_or_default();
                for (i, part) in source.get(start..end)?.split('\n').enumerate() {
                    if i > 0 {
                        out.push(Vec::new());
                    }
                    let part = part.trim_end_matches('\r');
                    if !part.is_empty() {
                        out.last_mut()?.push(Span::styled(part.to_owned(), style));
                    }
                }
            }
        }
    }
    out.resize(source.lines().count(), Vec::new());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_language_has_its_colors() {
        for language in [
            Language::Rust,
            Language::Go,
            Language::Python,
            Language::JavaScript,
            Language::TypeScript,
            Language::Tsx,
            Language::Json,
            Language::Shell,
            Language::Toml,
            Language::Yaml,
            Language::Html,
            Language::Css,
        ] {
            assert!(language.config().is_some(), "{language:?}");
        }
    }

    #[test]
    fn colors_keep_the_text_and_its_lines() {
        let source = "def total(prices):\n\n    return \"é\"  # sum\n";
        let colored = lines(Language::of_path("a/prices.py"), source);
        let text: Vec<String> = colored
            .iter()
            .map(|l| l.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(text, source.lines().collect::<Vec<_>>());
        assert_eq!(colored[0][0].content, "def");
        assert_eq!(colored[0][0].style.fg, Some(Color::Magenta));
        assert_eq!(lines(None, source).len(), 3);
    }
}
