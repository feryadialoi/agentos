//! Links that open with a click. A link is marked where its text is styled,
//! so it stays whole when it is broken over rows or into the column of a
//! table. The mark is a number in the underline color of the text. `take`
//! reads it from the drawn screen and removes it: no terminal ever sees it.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{LazyLock, Mutex, PoisonError};

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

use super::wrap::{truncate, width};

/// The addresses, by the number of their mark.
#[derive(Default)]
struct Known {
    all: Vec<String>,
    numbers: HashMap<String, u32>,
}

static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Mutex::default);

/// The cells of the screen that belong to a link, with its number.
pub type Places = HashMap<(u16, u16), u32>;

/// The style of text that opens `address`; `None` for one that no browser or
/// mail program opens, such as a path.
pub fn style(address: &str) -> Option<Style> {
    let start = address.split_inclusive(':').next()?.to_ascii_lowercase();
    if !matches!(start.as_str(), "http:" | "https:" | "mailto:") {
        return None;
    }
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let number = match known.numbers.get(address) {
        Some(number) => *number,
        None => {
            let number = known.all.len() as u32;
            known.all.push(address.to_owned());
            known.numbers.insert(address.to_owned(), number);
            number
        }
    };
    let [_, r, g, b] = number.to_be_bytes();
    let mark = Style::default().underline_color(Color::Rgb(r, g, b));
    Some(mark.add_modifier(Modifier::UNDERLINED))
}

pub fn address(number: u32) -> Option<String> {
    let known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    known.all.get(number as usize).cloned()
}

/// `style` for text that may be part of a link: the link stays one.
pub fn keep(style: Style, before: Style) -> Style {
    match before.underline_color {
        Some(_) => Style {
            underline_color: before.underline_color,
            ..style.add_modifier(Modifier::UNDERLINED)
        },
        None => style,
    }
}

/// Takes the marks off the screen and says where they were.
pub fn take(screen: &mut Buffer) -> Places {
    let mut places = Places::new();
    let area = screen.area;
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut screen[(x, y)];
            if let Color::Rgb(r, g, b) = cell.underline_color {
                cell.underline_color = Color::Reset;
                // A wide character covers the next cell too.
                for x in x..x + width(cell.symbol()).max(1) as u16 {
                    places.insert((x, y), u32::from_be_bytes([0, r, g, b]));
                }
            }
        }
    }
    places
}

/// Marks the addresses written in `spans`. `None`: there are none.
pub fn mark(spans: &[Span<'_>]) -> Option<Vec<Span<'static>>> {
    let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
    let found: Vec<(Range<usize>, Style)> = addresses(&text)
        .into_iter()
        .filter_map(|at| Some((at.clone(), style(&text[at])?)))
        .collect();
    if found.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut start = 0;
    for span in spans {
        let end = start + span.content.len();
        let mut push = |from: usize, to: usize, style: Style| {
            if from < to {
                let text = span.content[from - start..to - start].to_owned();
                out.push(Span::styled(text, style));
            }
        };
        let mut at = start;
        // A text that is a link already goes where its writer said.
        let is_link = span.style.underline_color.is_some();
        for (range, link) in found.iter().filter(|_| !is_link) {
            let (from, to) = (range.start.max(at), range.end.min(end));
            if from < to {
                push(at, from, span.style);
                push(from, to, span.style.patch(*link));
                at = to;
            }
        }
        push(at, end, span.style);
        start = end;
    }
    Some(out)
}

/// `text` in `style`, cut to `cols` columns. A link that is cut still opens
/// the whole address.
pub fn row(text: &str, style: Style, cols: usize) -> Vec<Span<'static>> {
    let shown = truncate(text, cols);
    let whole = [Span::styled(text.to_owned(), style)];
    let Some(marked) = mark(&whole) else {
        return vec![Span::styled(shown, style)];
    };
    if shown == text {
        return marked;
    }
    let mut room = shown.strip_suffix('…').map_or(0, str::len);
    let mut out = Vec::new();
    for span in marked {
        let part = &span.content[..span.content.len().min(room)];
        room -= part.len();
        if !part.is_empty() {
            out.push(Span::styled(part.to_owned(), span.style));
        }
    }
    if !shown.is_empty() {
        out.push(Span::styled("…", style));
    }
    out
}

/// Where web addresses stand in `text`.
fn addresses(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find("://") {
        let colon = from + at;
        from = colon + 3;
        let scheme = ["https", "http"].into_iter().find(|scheme| {
            let before = &text.as_bytes()[..colon];
            before.len() >= scheme.len()
                && before[before.len() - scheme.len()..].eq_ignore_ascii_case(scheme.as_bytes())
        });
        let Some(scheme) = scheme else { continue };
        let start = colon - scheme.len();
        if text[..start].ends_with(|c: char| c.is_ascii_alphanumeric()) {
            continue;
        }
        // Only what an address may have in it: a Chinese word or a quote
        // right behind it is no part of it.
        let is_part = |c: char| c.is_ascii_graphic() && !"<>\"`{}|\\^".contains(c);
        let rest = &text[from..];
        let len = rest.find(|c| !is_part(c)).unwrap_or(rest.len());
        // Somebody cut this one: it would open another page.
        if rest[len..].starts_with('…') {
            continue;
        }
        let end = from + without_end(&rest[..len]).len();
        if rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '[') {
            found.push(start..end);
            from = end;
        }
    }
    found
}

/// `address` without the marks of the sentence around it.
fn without_end(mut address: &str) -> &str {
    while let Some(last) = address.chars().last() {
        let opened = |open: char| {
            let count = |c| address.chars().filter(|other| *other == c).count();
            count(open) >= count(last)
        };
        let belongs = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' => false,
            ')' => opened('('),
            ']' => opened('['),
            _ => true,
        };
        if belongs {
            break;
        }
        address = &address[..address.len() - 1];
    }
    address
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<&str> {
        addresses(text).into_iter().map(|at| &text[at]).collect()
    }

    /// The texts of `spans` with where a click on them goes.
    fn opened(spans: &[Span]) -> Vec<(String, Option<String>)> {
        let of = |span: &Span| match span.style.underline_color {
            Some(Color::Rgb(r, g, b)) => address(u32::from_be_bytes([0, r, g, b])),
            _ => None,
        };
        spans
            .iter()
            .map(|s| (s.content.to_string(), of(s)))
            .collect()
    }

    // spec: agentos-code.R-023
    #[test]
    fn an_address_ends_where_the_sentence_goes_on() {
        assert_eq!(found("see https://x.dev/a, then"), ["https://x.dev/a"]);
        assert_eq!(found("(https://x.dev)."), ["https://x.dev"]);
        let wiki = "https://en.wikipedia.org/wiki/Rust_(language)";
        assert_eq!(found(&format!("({wiki})")), [wiki]);
        assert_eq!(
            found("看https://x.dev/a?b=1&c=2#d的文档"),
            ["https://x.dev/a?b=1&c=2#d"]
        );
        assert_eq!(
            found(r#"{"url":"HTTP://x.dev/a","n":1}"#),
            ["HTTP://x.dev/a"]
        );
        assert_eq!(
            found("http://localhost:3000 and http://[::1]:80/"),
            ["http://localhost:3000", "http://[::1]:80/"]
        );
        let none = [
            "file:///etc/hosts",
            "https://",
            "https://…",
            "xhttp://a",
            "://",
        ];
        for text in none {
            assert!(found(text).is_empty(), "{text}");
        }
        // Cut off by whoever wrote it.
        assert!(found("https://x.dev/long…").is_empty());
    }

    // spec: agentos-code.R-023
    #[test]
    fn an_address_in_pieces_opens_as_a_whole() {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let spans = [
            Span::raw("at https://x.dev/a"),
            Span::styled("_b", bold),
            Span::raw(" now"),
        ];
        let whole = Some("https://x.dev/a_b".to_owned());
        assert_eq!(
            opened(&mark(&spans).unwrap()),
            [
                ("at ".to_owned(), None),
                ("https://x.dev/a".to_owned(), whole.clone()),
                ("_b".to_owned(), whole.clone()),
                (" now".to_owned(), None),
            ]
        );
        let cut = row("at https://x.dev/a_b now", Style::default(), 12);
        assert_eq!(
            opened(&cut),
            [
                ("at ".to_owned(), None),
                ("https://".to_owned(), whole),
                ("…".to_owned(), None),
            ]
        );
    }

    #[test]
    fn only_what_a_browser_or_mail_program_opens_is_a_link() {
        assert!(style("https://x.dev").is_some() && style("mailto:a@x.dev").is_some());
        for address in [
            "src/main.rs",
            "file:///etc/hosts",
            "javascript:alert(1)",
            "#top",
            "",
        ] {
            assert!(style(address).is_none(), "{address}");
        }
    }
}
