//! Reads a sample file of entries and prints one pinned line each.

use std::path::Path;

fn parse(line: &str) -> Option<fmtkv::Entry> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let raw = match line.split_once('\t') {
        Some((kind, rest)) => {
            let fields: Vec<(String, String)> = rest
                .split('\t')
                .filter_map(|pair| pair.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
            (kind, fields)
        }
        None => (line, Vec::new()),
    };
    let kind = match raw.0 {
        "commit" => fmtkv::Kind::Commit,
        "pull" => fmtkv::Kind::Pull,
        "incident" => fmtkv::Kind::Incident,
        "meta" => fmtkv::Kind::Meta,
        "blank" => fmtkv::Kind::Blank,
        _ => return None,
    };
    Some(fmtkv::Entry { kind, fields: raw.1 })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = args.first().cloned().unwrap_or_else(|| "entries.txt".to_owned());
    let text = if Path::new(&path).exists() {
        std::fs::read_to_string(&path).expect("read entries")
    } else {
        String::new()
    };
    for line in text.lines() {
        if let Some(entry) = parse(line) {
            println!("{}", fmtkv::render(&entry));
        }
    }
}
