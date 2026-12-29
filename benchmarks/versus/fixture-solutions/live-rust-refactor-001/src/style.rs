//! The template of each kind.

use crate::{Entry, Kind};

/// Text and fields in turn: `before[0] field[0] before[1] field[1] ... after`.
pub struct StyleSpec {
    parts: &'static [(&'static str, &'static str)],
    after: &'static str,
}

pub fn spec_for(kind: Kind) -> StyleSpec {
    let (parts, after): (&'static [(&str, &str)], &str) = match kind {
        Kind::Commit => (&[("* commit ", "sha"), (" ", "title")], ""),
        Kind::Pull => (
            &[("+ pull #", "number"), (" ", "title"), (" (@", "author")],
            ")",
        ),
        Kind::Incident => (&[("! incident ", "code"), (": ", "note")], ""),
        Kind::Meta => (&[("  meta ", "key"), (" = ", "value")], ""),
        Kind::Blank => (&[], ""),
    };
    StyleSpec { parts, after }
}

pub fn render_by_spec(entry: &Entry) -> String {
    let spec = spec_for(entry.kind);
    let mut line = String::new();
    for (before, field) in spec.parts {
        let Some(value) = entry.value(field) else {
            return format!("? {:?}", entry.kind).to_lowercase();
        };
        line.push_str(before);
        line.push_str(value);
    }
    line + spec.after
}
