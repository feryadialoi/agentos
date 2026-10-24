//! Text store: one line per ledger item, `id|state|title`.

use crate::models::Item;

pub fn save(items: &[Item]) -> String {
    let mut lines = Vec::with_capacity(items.len());
    for item in items {
        let state = if item.done { "done" } else { "open" };
        lines.push(format!("{}|{}|{}", item.id, state, item.title));
    }
    let mut lines = lines.join("\n");
    lines.push('\n');
    lines
}

pub fn load(text: &str) -> Vec<Item> {
    let mut items = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(3, '|');
        let id = match parts.next().and_then(|p| p.parse::<u64>().ok()) {
            Some(id) => id,
            None => continue,
        };
        let done = match parts.next() {
            Some("done") => true,
            Some("open") => false,
            _ => continue,
        };
        let title = match parts.next() {
            Some(title) => title.to_owned(),
            None => continue,
        };
        items.push(Item { id, title, done });
    }
    items
}

pub fn next_id(items: &[Item]) -> u64 {
    items.iter().map(|item| item.id).max().unwrap_or(0) + 1
}
