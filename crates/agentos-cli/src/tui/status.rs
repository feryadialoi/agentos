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

/// Longest part of a title that names the conversation, in characters.
const MOST_OF_TITLE: usize = 60;

/// The title of the tab or window. The conversation comes first, because a
/// narrow tab cuts the end.
fn title(conversation: Option<&str>) -> String {
    let mut name = one_line(conversation.unwrap_or_default());
    if name.is_empty() {
        return "AgentOS".to_owned();
    }
    if let Some((end, _)) = name.char_indices().nth(MOST_OF_TITLE) {
        name.truncate(end);
        name.truncate(name.trim_end().len());
        name.push('…');
    }
    format!("{name} · AgentOS")
}

/// What the terminal was told last.
#[derive(Default)]
pub struct Told {
    status: Option<Status>,
    /// The conversation that the title names, once there is a title.
    title: Option<Option<String>>,
}

impl Told {
    /// Tells it when it is something new.
    pub fn tell(&mut self, now: Status) {
        if self.status.as_ref() == Some(&now) {
            return;
        }
        write(&now.sequence());
        self.status = Some(now);
    }

    /// Names the tab after the open conversation. Only a new one changes the
    /// title, so one that a hook wrote stays until then.
    pub fn name(&mut self, conversation: Option<&str>) {
        if self.title.as_ref().map(Option::as_deref) == Some(conversation) {
            return;
        }
        if self.title.is_none() {
            // The terminal keeps the title it had, for the end.
            write("\x1b[22;0t");
        }
        write(&format!("\x1b]0;{}\x07", title(conversation)));
        self.title = Some(conversation.map(str::to_owned));
    }
}

/// Takes back everything that was told: the chat is over. A terminal that
/// kept no title is left without one and names the tab itself.
pub fn clear() {
    write("\x1b]7501;state=clear\x1b\\\x1b]0;\x07\x1b[23;0t");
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

    // spec: agentos-code.R-029
    #[test]
    fn the_title_names_the_conversation_and_cannot_steer_the_terminal() {
        assert_eq!(title(None), "AgentOS");
        assert_eq!(title(Some(" ")), "AgentOS");
        assert_eq!(title(Some("fix the login")), "fix the login · AgentOS");
        let evil = title(Some("a\u{1b}]0;b\u{7}c\u{9c}d"));
        assert!(!evil.chars().any(char::is_control), "{evil:?}");
        let long = title(Some(&"word ".repeat(40)));
        assert!(long.ends_with("word… · AgentOS"), "{long}");
        assert!(long.chars().count() <= MOST_OF_TITLE + 11, "{long}");
    }
}
