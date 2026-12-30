//! The panel of `/fleet`: the other agents that FleetOS knows, what each one
//! does, and the messages with one of them.

use serde::Deserialize;
use serde_json::Value;

use super::transcript::{Entry, ToolStatus, Transcript};
use crate::acp::mail::Letter;

/// Who came and who is gone.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Moves {
    pub joined: Vec<String>,
    pub left: Vec<String>,
}

impl Moves {
    /// Only the last thing an agent did counts.
    pub fn add(&mut self, joined: Vec<String>, left: Vec<String>) {
        let both = |name: &String| joined.contains(name) || left.contains(name);
        self.joined.retain(|name| !both(name));
        self.left.retain(|name| !both(name));
        self.joined.extend(joined);
        self.left.extend(left);
    }

    /// Such as `codex.a.1 and pi.b.1 joined · claude.c.2 left`.
    pub fn words(&self) -> String {
        const MOST: usize = 3;
        let said = |names: &[String], what: &str| {
            let (last, others) = names.split_last()?;
            let names = match (names.len(), others) {
                (1, _) => last.clone(),
                (2..=MOST, _) => format!("{} and {last}", others.join(", ")),
                (n, _) => format!("{} and {} more", names[..MOST].join(", "), n - MOST),
            };
            Some(format!("{names} {what}"))
        };
        let parts = [said(&self.joined, "joined"), said(&self.left, "left")];
        parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Agent {
    pub name: String,
    /// Only FleetOS's own workers have one.
    pub state: Option<String>,
    pub kind: Option<String>,
    pub project: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<String>,
}

impl Agent {
    /// What it does, in a word; the flag marks what needs a look.
    pub fn does(&self, transcript: &Transcript) -> (&str, bool) {
        if asks(transcript, &self.name) {
            return ("waits for you", true);
        }
        match self.state.as_deref() {
            Some("busy") => ("working", false),
            Some("approval" | "waiting") => ("needs approval", true),
            Some(state) => (state, false),
            None => ("open", false),
        }
    }

    pub fn about(&self) -> String {
        let model = self.model.as_deref();
        let model = model.map(|model| model.trim_start_matches("claude-"));
        let parts = [self.project.as_deref(), model.or(self.kind.as_deref())];
        parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
    }
}

#[derive(Default)]
pub struct Panel {
    /// `None` until FleetOS has answered.
    pub agents: Option<Result<Vec<Agent>, String>>,
    /// The name of this session among them.
    pub me: Option<String>,
    /// Looks for agents, or is the message to the open one.
    pub typed: String,
    pub selected: usize,
    /// The agent whose messages show, from this row on. `None`: the end.
    pub open: Option<(String, Option<usize>)>,
    /// The first row that shows at the end of the open messages.
    pub end: usize,
    /// The mouse went down on the chosen one.
    pub pressed: bool,
    /// Whether keys go to it, or to the input.
    pub focused: bool,
}

impl Panel {
    /// Those that match what is typed, the ones that need a look first.
    pub fn listed(&self, transcript: &Transcript) -> Vec<&Agent> {
        let wanted = self.typed.trim().to_lowercase();
        let all = self.agents.iter().flatten().flatten();
        let fits = all.filter(|agent| {
            let words = format!("{} {}", agent.name, agent.about()).to_lowercase();
            self.open.is_some() || words.contains(&wanted)
        });
        let mut fits: Vec<&Agent> = fits.collect();
        fits.sort_by_cached_key(|agent| !agent.does(transcript).1);
        fits
    }

    /// The name of the one the list is at.
    pub fn chosen(&self, transcript: &Transcript) -> Option<String> {
        let listed = self.listed(transcript);
        listed.get(self.selected).map(|agent| agent.name.clone())
    }
}

/// The messages with an agent: whether it wrote it, and the text.
pub fn letters<'a>(
    transcript: &'a Transcript,
    name: &'a str,
) -> impl Iterator<Item = (bool, &'a str)> {
    transcript.entries().filter_map(move |entry| match entry {
        Entry::Mail(mail) if mail.with == name => Some((mail.kind != SENT, &*mail.text)),
        _ => None,
    })
}

/// The `kind` of a message that the person wrote in the panel.
pub const SENT: &str = "sent";

/// Whether a question of the agent has no answer yet.
fn asks(transcript: &Transcript, name: &str) -> bool {
    let mut open: Vec<&str> = Vec::new();
    for entry in transcript.entries() {
        match entry {
            Entry::Mail(mail) if mail.with == name && mail.kind == "ask" => open.push(&mail.id),
            // The row of a call inside a script, `server.tool`, only says
            // that it was allowed; the script knows whether it worked.
            Entry::Tool(tool) if !open.is_empty() && !tool.name.contains('.') => {
                let input = tool.input.to_string();
                let output = tool.output.as_deref().unwrap_or_default();
                let worked = tool.status == ToolStatus::Done && !output.contains("\"ok\": false");
                let answers = worked && input.contains("fleetos_reply");
                open.retain(|id| !(answers && input.contains(id)));
            }
            _ => {}
        }
    }
    !open.is_empty()
}

/// A message of an agent, or to one.
#[derive(Clone, Debug, PartialEq)]
pub struct Mail {
    pub with: String,
    pub kind: String,
    pub id: String,
    pub text: String,
}

impl From<&Letter> for Mail {
    fn from(letter: &Letter) -> Self {
        Self {
            with: letter.from.clone(),
            kind: letter.kind.clone(),
            id: letter.id.clone(),
            text: letter.said().to_owned(),
        }
    }
}

impl Mail {
    /// The note in an update of the conversation.
    pub fn of(note: &Value) -> Option<Self> {
        let field = |name: &str| note[name].as_str().unwrap_or_default().to_owned();
        note.is_object().then(|| Self {
            with: field("from"),
            kind: field("kind"),
            id: field("id"),
            text: field("text"),
        })
    }

    /// Who does what, around the name.
    pub fn head(&self) -> (&'static str, &'static str) {
        match self.kind.as_str() {
            SENT => ("you wrote to ", ""),
            "ask" => ("", " asks"),
            "reply" => ("", " answers"),
            "error" => ("", " cannot answer"),
            _ => ("", " writes"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::transcript::Tool;
    use serde_json::json;

    #[test]
    fn a_question_waits_until_its_answer() {
        let note = json!({ "from": "a.1", "kind": "ask", "id": "m1", "text": "safe?" });
        let mut transcript = Transcript::default();
        transcript.push(Entry::Mail(Mail::of(&note).unwrap()));
        let agent = Agent {
            name: "a.1".into(),
            state: Some("busy".into()),
            ..Agent::default()
        };
        assert_eq!(agent.does(&transcript), ("waits for you", true));
        let code = "await mcp.call('fleetos.fleetos_reply', { message_id: 'm1', text: 'yes' })";
        let input = json!({ "code": code });
        let mut tool = Tool::new("1".into(), "mcp_execute".into(), input, ToolStatus::Done);
        tool.output = Some("{\n  \"ok\": false\n}".into());
        transcript.push(Entry::Tool(tool.clone().into()));
        assert_eq!(agent.does(&transcript), ("waits for you", true));
        tool.output = Some("{\n  \"ok\": true\n}".into());
        transcript.push(Entry::Tool(tool.into()));
        assert_eq!(agent.does(&transcript), ("working", false));
        assert_eq!(letters(&transcript, "a.1").count(), 1);
    }
}
