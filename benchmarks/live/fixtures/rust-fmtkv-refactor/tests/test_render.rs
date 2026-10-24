//! Render contract tests (README "Rendering contract").

use fmtkv::{render, Entry, Kind};

fn entry(kind: Kind, fields: &[(&str, &str)]) -> Entry {
    Entry {
        kind,
        fields: fields.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
    }
}

#[test]
fn commit_template_exact() {
    let entry = entry(Kind::Commit, &[("sha", "9f2ce41"), ("title", "fix ring wrap")]);
    assert_eq!(render(&entry), "* commit 9f2ce41 fix ring wrap");
}

#[test]
fn pull_template_exact() {
    let entry = entry(
        Kind::Pull,
        &[("number", "371"), ("title", "bounded undo"), ("author", "dave")],
    );
    assert_eq!(render(&entry), "+ pull #371 bounded undo (@dave)");
}

#[test]
fn incident_template_exact() {
    let entry = entry(Kind::Incident, &[("code", "IN-2214"), ("note", "queue stall")]);
    assert_eq!(render(&entry), "! incident IN-2214: queue stall");
}

#[test]
fn meta_is_two_space_indented() {
    let entry = entry(Kind::Meta, &[("key", "cache_dir"), ("value", "var/cache")]);
    assert_eq!(render(&entry), "  meta cache_dir = var/cache");
}

#[test]
fn missing_fields_fall_back() {
    let entry = entry(Kind::Commit, &[("sha", "9f2ce41")]);
    assert_eq!(render(&entry), "? commit");
    assert_eq!(render(&entry), "? commit");
}

#[test]
fn blank_renders_empty() {
    let entry = entry(Kind::Blank, &[]);
    assert_eq!(render(&entry), "");
}
