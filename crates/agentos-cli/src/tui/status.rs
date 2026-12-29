//! Tells the terminal what this chat is doing, so that a tab or a session
//! list can show it: the Program Status Protocol, `OSC 7501`
//! (<https://www.superlogical.com/rex/docs/build/program-status>). A terminal
//! that does not know it ignores it.

use std::io::Write;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// Longest message, in characters. A terminal shows one line.
const MOST: usize = 160;

/// What the chat is doing, with one line about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Idle,
    Working(String),
    /// A call waits for the person to allow it.
    Asks(String),
    /// The answer is there and the person has not touched the chat since.
    Done(String),
    Failed(String),
}

impl Status {
    fn sequence(&self) -> String {
        let (state, message) = match self {
            Self::Idle => ("idle", ""),
            Self::Working(what) => ("working", what.as_str()),
            Self::Asks(what) => ("blocked:kind=permission", what.as_str()),
            Self::Done(what) => ("done", what.as_str()),
            Self::Failed(why) => ("error", why.as_str()),
        };
        let mut pairs = format!("state={state}:app=agentos");
        let message = one_line(message);
        if !message.is_empty() {
            pairs.push_str(":msg=");
            pairs.push_str(&STANDARD.encode(message));
        }
        format!("\x1b]7501;{pairs}\x1b\\")
    }
}

/// The first line of `text` with something on it, without known secrets. A
/// terminal refuses a report with a control character.
fn one_line(text: &str) -> String {
    let text = agentos_core::secrets::redact(text);
    let line = text.lines().map(str::trim).find(|line| !line.is_empty());
    let line = line.unwrap_or_default();
    let line = line.trim_start_matches(['#', '>', '*', '-', ' ']);
    let spaced = line.chars().filter(|c| *c != '`').map(|c| match c {
        c if c.is_control() => ' ',
        c => c,
    });
    let mut plain: String = spaced.collect::<String>().replace("**", "");
    if let Some((end, _)) = plain.char_indices().nth(MOST) {
        plain.truncate(end);
        plain.push('…');
    }
    plain
}

/// What the terminal was told last.
#[derive(Default)]
pub struct Told(Option<Status>);

impl Told {
    /// Tells it when it is something new.
    pub fn tell(&mut self, now: Status) {
        if self.0.as_ref() == Some(&now) {
            return;
        }
        write(&now.sequence());
        self.0 = Some(now);
    }
}

/// Takes back everything that was told: the chat is over.
pub fn clear() {
    write("\x1b]7501;state=clear\x1b\\");
}

/// Writes what a hook has for the terminal, if a hook may write that. It
/// can come from another process, so it is looked at here.
pub fn pass(sequence: &str) {
    if agentos::hooks::is_terminal_sequence(sequence) {
        write(sequence);
    }
}

fn write(sequence: &str) {
    let mut out = std::io::stdout();
    let _ = out
        .write_all(sequence.as_bytes())
        .and_then(|()| out.flush());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_is_one_the_terminal_accepts() {
        assert_eq!(
            Status::Idle.sequence(),
            "\x1b]7501;state=idle:app=agentos\x1b\\"
        );
        let asks = Status::Asks("Allow shell: `rm\t-rf x`?\nmore".into()).sequence();
        let (head, message) = asks.split_once(":msg=").unwrap();
        assert_eq!(head, "\x1b]7501;state=blocked:kind=permission:app=agentos");
        let message = STANDARD.decode(message.trim_end_matches("\x1b\\")).unwrap();
        assert_eq!(
            String::from_utf8(message).unwrap(),
            "Allow shell: rm -rf x?"
        );
        let long = Status::Done("界".repeat(4000)).sequence();
        assert!(long.len() < 2732, "{}", long.len());
    }

    #[test]
    fn the_first_line_with_words_counts() {
        assert_eq!(one_line("\n\n## **Fixed** `a.rs`\nrest"), "Fixed a.rs");
        assert_eq!(one_line("  "), "");
    }
}
