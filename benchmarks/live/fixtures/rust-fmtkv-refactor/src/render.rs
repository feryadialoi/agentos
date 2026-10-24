//! Ad-hoc presentation. Every arm inlines string assembly with subtle
//! spacing; refactor milestone moves this into `style.rs` (render_by_spec)
//! without changing any byte of the pinned contract.

use crate::{Entry, Kind};

pub fn render(entry: &Entry) -> String {
    match entry.kind {
        Kind::Commit => match (entry.value("sha"), entry.value("title")) {
            (Some(sha), Some(title)) => format!("* commit {sha} {title}"),
            _ => fallback(entry),
        },
        Kind::Pull => match (
            entry.value("number"),
            entry.value("title"),
            entry.value("author"),
        ) {
            (Some(number), Some(title), Some(author)) => {
                format!("+ pull #{number} {title} (@{author})")
            }
            _ => fallback(entry),
        },
        Kind::Incident => match (entry.value("code"), entry.value("note")) {
            (Some(code), Some(note)) => format!("! incident {code}: {note}"),
            _ => fallback(entry),
        },
        Kind::Meta => match (entry.value("key"), entry.value("value")) {
            (Some(key), Some(value)) => format!("  meta {key} = {value}"),
            _ => fallback(entry),
        },
        Kind::Blank => String::new(),
    }
}

fn fallback(entry: &Entry) -> String {
    format!("? {:?}", entry.kind).to_lowercase()
}
