//! Deterministic, dependency-free code highlighter.
//!
//! Rationale (see `docs/design/tui-design-system.md`): a full grammar
//! engine (syntect et al.) is heavy and its load-time cost lands directly
//! on streaming latency; a compact tokenizer tuned for the fenced
//! languages coding agents actually show keeps the UI instantly
//! responsive while still coloring the tokens that matter most.

use ratatui::style::{Color, Style};
use ratatui::text::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Rust,
    Go,
    Python,
    JavaScript,
    Json,
    Shell,
    Diff,
    Plain,
}

pub fn detect_lang(tag: &str) -> Lang {
    match tag.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => Lang::Rust,
        "go" | "golang" => Lang::Go,
        "py" | "python" => Lang::Python,
        "js" | "javascript" | "ts" | "typescript" | "tsx" | "jsx" | "node" => Lang::JavaScript,
        "json" | "jsonc" | "json5" => Lang::Json,
        "sh" | "shell" | "bash" | "zsh" | "console" | "shell-session" | "fish" => Lang::Shell,
        "diff" | "patch" => Lang::Diff,
        _ => Lang::Plain,
    }
}

/// Colors for one highlighting pass; derived from a [`crate::theme::Theme`].
#[derive(Debug, Clone, Copy)]
pub struct CodePalette {
    pub keyword: Color,
    pub string: Color,
    pub comment: Color,
    pub number: Color,
    pub function: Color,
    pub attr: Color,
    pub base: Color,
    /// Diff added lines.
    pub added: Color,
    /// Diff removed lines.
    pub removed: Color,
}

#[derive(Debug, Clone, Copy)]
pub struct Highlighter {
    palette: CodePalette,
}

impl Highlighter {
    pub fn new(palette: CodePalette) -> Self {
        Self { palette }
    }

    /// Styles one source line.
    pub fn line(&self, lang: Lang, line: &str) -> Vec<Span<'static>> {
        match lang {
            Lang::Diff => self.diff_line(line),
            Lang::Plain => vec![Span::raw(line.to_owned())],
            _ => code_line(lang, line, self.palette),
        }
    }

    fn diff_line(&self, line: &str) -> Vec<Span<'static>> {
        let p = self.palette;
        let style = if line.starts_with("+++") || line.starts_with("---") {
            Style::new().fg(p.attr)
        } else if line.starts_with('+') {
            Style::new().fg(p.added)
        } else if line.starts_with('-') {
            Style::new().fg(p.removed)
        } else if line.starts_with("@@") {
            Style::new().fg(p.keyword)
        } else {
            Style::new().fg(p.base)
        };
        vec![Span::styled(line.to_owned(), style)]
    }
}

fn code_line(lang: Lang, line: &str, p: CodePalette) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;

    // Line-comment openers per language.
    let comment_seq: &[&str] = match lang {
        Lang::Python | Lang::Shell => &["#"],
        Lang::Json => &[],
        _ => &["//"],
    };

    while i < chars.len() {
        let rest: String = chars[i..].iter().collect();
        if comment_seq.iter().any(|seq| rest.starts_with(seq)) {
            spans.push(Span::styled(rest, Style::new().fg(p.comment)));
            return spans;
        }
        let c = chars[i];
        if c.is_whitespace() {
            spans.push(Span::raw(c.to_string()));
            i += 1;
            continue;
        }
        // Strings (escape-aware, untermined strings consume to EOL)
        if c == '"' || c == '\'' || c == '`' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != c {
                if chars[j] == '\\' {
                    j += 1;
                }
                j += 1;
            }
            let end = j.min(chars.len() - 1).max(i);
            let consumed: String = chars[i..=end].iter().collect();
            spans.push(Span::styled(consumed, Style::new().fg(p.string)));
            i = end + 1;
            continue;
        }
        // Numbers
        if c.is_ascii_digit() {
            let mut j = i;
            while j < chars.len()
                && (chars[j].is_ascii_hexdigit() || chars[j] == '.' || chars[j] == 'x')
            {
                j += 1;
            }
            let num: String = chars[i..j].iter().collect();
            spans.push(Span::styled(num, Style::new().fg(p.number)));
            i = j;
            continue;
        }
        // Identifiers / keywords / function calls
        if c.is_alphabetic() || c == '_' || c == '$' || c == '@' {
            let mut j = i;
            while j < chars.len()
                && (chars[j].is_alphanumeric() || chars[j] == '_' || chars[j] == '#')
            {
                j += 1;
            }
            let ident: String = chars[i..j].iter().collect();
            let style = if is_lang_keyword(lang, &ident) {
                Style::new().fg(p.keyword)
            } else if chars.get(j).is_some_and(|n| *n == '(') {
                Style::new().fg(p.function)
            } else if matches!(lang, Lang::Json) {
                Style::new().fg(p.attr)
            } else {
                Style::new().fg(p.base)
            };
            spans.push(Span::styled(ident, style));
            i = j;
            continue;
        }
        // Punctuation/other
        spans.push(Span::raw(c.to_string()));
        i += 1;
    }
    spans
}

fn is_lang_keyword(lang: Lang, word: &str) -> bool {
    let set: &[&str] = match lang {
        Lang::Rust => &[
            "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
            "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod",
            "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super",
            "trait", "true", "type", "unsafe", "use", "where", "while",
        ],
        Lang::Go => &[
            "break",
            "case",
            "chan",
            "const",
            "continue",
            "default",
            "defer",
            "else",
            "fallthrough",
            "for",
            "func",
            "go",
            "goto",
            "if",
            "import",
            "interface",
            "map",
            "package",
            "range",
            "return",
            "select",
            "struct",
            "switch",
            "type",
            "var",
            "nil",
            "true",
            "false",
        ],
        Lang::Python => &[
            "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
            "elif", "else", "except", "finally", "for", "from", "global", "import", "in", "is",
            "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with",
            "yield", "True", "False", "None", "self",
        ],
        Lang::JavaScript => &[
            "async",
            "await",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "default",
            "delete",
            "do",
            "else",
            "export",
            "extends",
            "finally",
            "for",
            "from",
            "function",
            "if",
            "import",
            "in",
            "instanceof",
            "interface",
            "let",
            "new",
            "of",
            "return",
            "static",
            "super",
            "switch",
            "this",
            "throw",
            "try",
            "type",
            "typeof",
            "var",
            "void",
            "while",
            "yield",
            "true",
            "false",
            "null",
            "undefined",
        ],
        Lang::Json => &["true", "false", "null", "True", "False", "None"],
        Lang::Shell => &[
            "if", "then", "elif", "else", "fi", "for", "while", "do", "done", "case", "esac",
            "function", "return", "local", "export", "source", "echo", "exit", "cd", "set",
        ],
        Lang::Diff | Lang::Plain => &[],
    };
    set.contains(&word)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn palette() -> CodePalette {
        CodePalette {
            keyword: Color::Red,
            string: Color::Green,
            comment: Color::DarkGray,
            number: Color::Yellow,
            function: Color::Blue,
            attr: Color::Magenta,
            base: Color::White,
            added: Color::Green,
            removed: Color::Red,
        }
    }

    #[test]
    fn highlights_rust_keywords_and_strings() {
        let h = Highlighter::new(palette());
        let spans = h.line(Lang::Rust, "fn main() { let s = \"hi\"; }");
        let rendered: String = spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(rendered, "fn main() { let s = \"hi\"; }");
        assert!(
            spans
                .iter()
                .any(|s| s.style.fg == Some(Color::Red) && s.content.contains("fn"))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.style.fg == Some(Color::Blue) && s.content.contains("main"))
        );
    }

    #[test]
    fn highlights_comments_to_end_of_line() {
        let h = Highlighter::new(palette());
        let spans = h.line(Lang::Python, "x = 1  # tally");
        assert_eq!(
            spans.last().expect("comment span").style.fg,
            Some(Color::DarkGray)
        );
    }

    #[test]
    fn diff_lines_pick_sides() {
        let h = Highlighter::new(palette());
        let plus = h.line(Lang::Diff, "+added line");
        let minus = h.line(Lang::Diff, "-removed line");
        assert_ne!(plus[0].style.fg, minus[0].style.fg);
        let hunk = h.line(Lang::Diff, "@@ -1,2 +1,3 @@");
        assert_eq!(hunk[0].style.fg, Some(Color::Red));
    }

    #[test]
    fn plain_falls_back() {
        let h = Highlighter::new(palette());
        let spans = h.line(Lang::Plain, "just text 🙂");
        assert_eq!(spans[0].content, "just text 🙂");
    }

    #[test]
    fn json_strings_and_keywords() {
        let h = Highlighter::new(palette());
        let spans = h.line(Lang::Json, "{\"name\": true}");
        assert!(
            spans
                .iter()
                .any(|s| s.style.fg == Some(Color::Green) && s.content.contains("name"))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.style.fg == Some(Color::Red) && s.content.contains("true"))
        );
    }
}
