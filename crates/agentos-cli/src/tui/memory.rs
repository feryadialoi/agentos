//! The panel of `/memory`: what MemoryOS gave the model for the last
//! message, what this session saved, and a search in all of it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

use super::app::{ago, now_ms};
use super::transcript::{EXECUTE, Entry, Tool, ToolStatus, Transcript, called};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Memory {
    pub statement: String,
    /// `fact` or `insight`.
    pub kind: &'static str,
    /// Since when it is true, in ms since 1970.
    pub since: Option<u64>,
    pub id: String,
    pub scope: String,
    pub trust: String,
}

impl Memory {
    /// Short, for a list.
    pub fn when(&self) -> String {
        let now = now_ms();
        match self.since {
            Some(since) if now.saturating_sub(since) < 86_400_000 => ago(now, since),
            Some(since) => local(since).map_or(String::new(), |(day, _)| day),
            None => String::new(),
        }
    }

    /// Where it came from, by name.
    pub fn origin(&self) -> Vec<(&'static str, String)> {
        let since = self.since.and_then(local).map(|(_, full)| full);
        let all = [
            ("since", since.unwrap_or_default()),
            ("scope", self.scope.clone()),
            ("trust", self.trust.clone()),
            ("id", self.id.clone()),
        ];
        all.into_iter().filter(|(_, is)| !is.is_empty()).collect()
    }
}

#[derive(Default)]
pub struct Panel {
    pub query: String,
    /// What the search found; `None` while it runs.
    pub found: Option<Result<Vec<Memory>, String>>,
    pub selected: usize,
    /// The one whose whole text shows, from this row on.
    pub open: Option<(Memory, usize)>,
    /// The mouse went down on the chosen one.
    pub pressed: bool,
    /// Whether keys go to it, or to the input.
    pub focused: bool,
}

pub struct Group {
    pub title: &'static str,
    pub memories: Vec<Memory>,
}

impl Panel {
    pub fn groups(&self, transcript: &Transcript) -> Vec<Group> {
        let groups = match (&self.found, self.query.trim().is_empty()) {
            (_, true) => vec![
                Group {
                    title: "read for your last message",
                    memories: read(transcript),
                },
                Group {
                    title: "saved in this session",
                    memories: saved(transcript),
                },
            ],
            (Some(Ok(found)), false) => vec![Group {
                title: "found",
                memories: found.clone(),
            }],
            _ => Vec::new(),
        };
        let some = |group: &Group| !group.memories.is_empty();
        groups.into_iter().filter(some).collect()
    }

    /// The memory at a place in the list, counted through all groups.
    pub fn at(&self, transcript: &Transcript, place: usize) -> Option<Memory> {
        let groups = self.groups(transcript).into_iter();
        groups.flat_map(|group| group.memories).nth(place)
    }
}

/// Waits until nothing more is typed, and says whether this is still the
/// newest search. Its turn counts from the call, not from the first poll:
/// tasks do not start in the order in which they were made.
pub fn typed_out() -> impl Future<Output = bool> + Send {
    static NEWEST: AtomicU64 = AtomicU64::new(0);
    let mine = NEWEST.fetch_add(1, Ordering::Relaxed) + 1;
    async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        NEWEST.load(Ordering::Relaxed) == mine
    }
}

fn tools_from(transcript: &Transcript, first: usize) -> impl Iterator<Item = &Tool> {
    transcript
        .entries()
        .skip(first)
        .filter_map(|entry| match entry {
            Entry::Tool(tool) if tool.status == ToolStatus::Done => Some(&**tool),
            _ => None,
        })
}

/// Whether the call is one of `name`, itself or in a script.
fn calls(tool: &Tool, name: &str) -> bool {
    let is = |id: &str| id.rsplit_once('.').is_some_and(|(_, tool)| tool == name);
    match tool.name.as_str() {
        EXECUTE => {
            let script = tool.input["code"].as_str().unwrap_or_default();
            called(script).into_iter().any(is)
        }
        own => is(own),
    }
}

/// What the model got since the last message of the person.
fn read(transcript: &Transcript) -> Vec<Memory> {
    let last = transcript
        .entries()
        .enumerate()
        .filter(|(_, entry)| matches!(entry, Entry::User(_)))
        .last();
    let mut all: Vec<Memory> = Vec::new();
    for tool in tools_from(transcript, last.map_or(0, |(at, _)| at)) {
        for memory in recalled_by(tool).unwrap_or_default() {
            if !all.iter().any(|known| known.id == memory.id) {
                all.push(memory);
            }
        }
    }
    all
}

/// The memories in the result of a call that looks for some.
pub fn recalled_by(tool: &Tool) -> Option<Vec<Memory>> {
    let output = tool.output.as_deref().filter(|_| calls(tool, "recall"))?;
    let memories = recalled(output);
    (!memories.is_empty()).then_some(memories)
}

/// What the model saved, the newest first.
fn saved(transcript: &Transcript) -> Vec<Memory> {
    let mut all = Vec::new();
    for tool in tools_from(transcript, 0).filter(|tool| calls(tool, "commit_facts")) {
        let since = tool
            .started
            .map(|at| now_ms() - at.elapsed().as_millis() as u64);
        let statements: Vec<String> = match tool.name.as_str() {
            EXECUTE => written_in(tool.input["code"].as_str().unwrap_or_default()),
            _ => {
                let facts = tool.input["facts"].as_array().into_iter().flatten();
                facts.filter_map(|fact| text(fact, "statement")).collect()
            }
        };
        all.extend(statements.into_iter().map(|statement| Memory {
            statement,
            kind: "fact",
            since,
            ..Memory::default()
        }));
    }
    all.reverse();
    all
}

/// The statements a script has as plain text.
fn written_in(script: &str) -> Vec<String> {
    let mut all = Vec::new();
    for part in script.split("statement").skip(1) {
        let part = part.trim_start_matches(['"', '\'']).trim_start();
        let Some(part) = part.strip_prefix(':').map(str::trim_start) else {
            continue;
        };
        let Some(quote) = part.chars().next().filter(|c| "\"'`".contains(*c)) else {
            continue;
        };
        let mut statement = String::new();
        let mut rest = part[1..].chars();
        while let Some(c) = rest.next().filter(|c| *c != quote) {
            match c {
                '\\' => statement.extend(rest.next().map(|c| if c == 'n' { ' ' } else { c })),
                c => statement.push(c),
            }
        }
        all.push(statement);
    }
    all
}

/// The memories in an answer of `recall`, also in one that was cut off.
pub fn recalled(answer: &str) -> Vec<Memory> {
    let mut all = Vec::new();
    match serde_json::from_str::<Value>(answer) {
        Ok(value) => collect(&value, &mut all),
        Err(_) => {
            for (list, kind) in [("\"facts\":[", "fact"), ("\"insights\":[", "insight")] {
                let mut rest = answer.split_once(list).map_or("", |(_, rest)| rest);
                loop {
                    let mut items = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
                    let Some(Ok(item)) = items.next() else { break };
                    all.extend(memory(&item, kind));
                    rest = &rest[items.byte_offset()..];
                    let Some(next) = rest.strip_prefix(',') else {
                        break;
                    };
                    rest = next;
                }
            }
        }
    }
    all
}

/// A script puts the answer somewhere in its result, as a value or as text.
fn collect(value: &Value, all: &mut Vec<Memory>) {
    match value {
        Value::Object(fields) => {
            for (name, kind) in [("facts", "fact"), ("insights", "insight")] {
                let items = fields.get(name).and_then(Value::as_array);
                all.extend(items.into_iter().flatten().filter_map(|i| memory(i, kind)));
            }
            let others = fields.iter().filter(|(name, _)| {
                // Those are done.
                !matches!(name.as_str(), "facts" | "insights")
            });
            others.for_each(|(_, value)| collect(value, all));
        }
        Value::Array(items) => items.iter().for_each(|item| collect(item, all)),
        Value::String(text) if text.starts_with('{') => {
            if let Ok(value) = serde_json::from_str::<Value>(text) {
                collect(&value, all);
            }
        }
        _ => {}
    }
}

fn text(value: &Value, name: &str) -> Option<String> {
    value[name].as_str().map(str::to_owned)
}

fn memory(item: &Value, kind: &'static str) -> Option<Memory> {
    let is = &item[kind];
    Some(Memory {
        statement: text(is, "statement")?,
        kind,
        since: is["valid_from"].as_str().and_then(millis),
        id: text(is, "id").unwrap_or_default(),
        scope: text(is, "scope").unwrap_or_default(),
        trust: text(is, "trust").unwrap_or_default(),
    })
}

/// `2026-12-29T16:07:41.518Z` in ms since 1970. Only UTC, as MemoryOS writes.
fn millis(time: &str) -> Option<u64> {
    let part = |from: usize, to: usize| time.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (part(0, 4)?, part(5, 7)?, part(8, 10)?);
    // Years that begin in March, so that a leap day is the last one.
    let (y, m) = match month {
        1 | 2 => (year - 1, month + 9),
        _ => (year, month - 3),
    };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
    let seconds = part(11, 13)? * 3600 + part(14, 16)? * 60 + part(17, 19)?;
    u64::try_from((days * 86_400 + seconds) * 1000).ok()
}

/// The day, and the day with year and time, where the person is.
fn local(ms: u64) -> Option<(String, String)> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let seconds = libc::time_t::try_from(ms / 1000).ok()?;
    // SAFETY: `tm` is plain data, and both pointers are valid for the call.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&seconds, &mut tm).is_null() {
            return None;
        }
        tm
    };
    let day = format!("{} {}", tm.tm_mday, MONTHS.get(tm.tm_mon as usize)?);
    let year = tm.tm_year + 1900;
    let full = format!("{day} {year}, {:02}:{:02}", tm.tm_hour, tm.tm_min);
    Some((day, full))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ANSWER: &str = r#"{"facts":[{"fact":{"id":"1","scope":"agent:a","statement":"tea, not coffee","trust":"agent","valid_from":"2026-12-26T16:07:41.518348Z"},"score":0.03},{"fact":{"id":"2","statement":"two"}}],"pages":[],"insights":[{"insight":{"id":"3","statement":"three"}}]}"#;

    fn done(name: &str, input: Value, output: &str) -> Entry {
        let mut tool = Tool::new(name.into(), name.into(), input, ToolStatus::Done);
        tool.output = Some(output.into());
        Entry::Tool(tool.into())
    }

    fn statements(memories: &[Memory]) -> Vec<&str> {
        memories.iter().map(|m| m.statement.as_str()).collect()
    }

    #[test]
    fn an_answer_is_read_whole_cut_off_and_out_of_a_script() {
        let whole = recalled(ANSWER);
        assert_eq!(statements(&whole), ["tea, not coffee", "two", "three"]);
        assert_eq!(whole[0].since, Some(1_798_301_261_000));
        assert_eq!(whole[2].kind, "insight");
        let cut = &ANSWER[..ANSWER.find("three").unwrap()];
        assert_eq!(statements(&recalled(cut)), ["tea, not coffee", "two"]);
        let script = json!({"ok": true, "result": [ANSWER]}).to_string();
        assert_eq!(recalled(&script), whole);
        assert!(recalled("nothing here").is_empty());
    }

    #[tokio::test]
    async fn the_last_search_counts_whatever_starts_first() {
        let (first, last) = (typed_out(), typed_out());
        // The first one runs after the last.
        let last = tokio::spawn(last);
        tokio::task::yield_now().await;
        assert!(!first.await);
        assert!(last.await.unwrap());
    }

    #[test]
    fn the_panel_shows_what_the_last_message_read_and_the_session_saved() {
        let mut transcript = Transcript::default();
        let facts = json!({"facts": [{"statement": "likes tea"}]});
        let script = json!({"code":
            "await mcp.call('memoryos.commit_facts', {facts: [{statement: 'it\\'s green'}]})"});
        transcript.push(Entry::User("one".into()));
        transcript.push(done(
            "memoryos.recall",
            json!({}),
            &ANSWER.replace("tea", "old"),
        ));
        transcript.push(done("memoryos.commit_facts", facts, "{}"));
        transcript.push(Entry::User("two".into()));
        transcript.push(done("memoryos.recall", json!({}), ANSWER));
        transcript.push(done(EXECUTE, script, "{}"));
        let mut panel = Panel::default();
        let groups = panel.groups(&transcript);
        assert_eq!(statements(&groups[0].memories)[0], "tea, not coffee");
        assert_eq!(groups[0].memories.len(), 3);
        assert_eq!(statements(&groups[1].memories), ["it's green", "likes tea"]);
        assert_eq!(panel.at(&transcript, 4).unwrap().statement, "likes tea");

        panel.query = "x".into();
        assert!(panel.groups(&transcript).is_empty());
        panel.found = Some(Ok(recalled(ANSWER)));
        assert_eq!(panel.groups(&transcript)[0].title, "found");
    }
}
