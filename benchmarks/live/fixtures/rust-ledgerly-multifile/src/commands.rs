//! Command handlers. Wired by main; each returns printable output.

use crate::models::Item;
use crate::store;

pub fn add(items: &mut Vec<Item>, title: &str) -> String {
    let id = store::next_id(items);
    items.push(Item { id, title: title.to_owned(), done: false });
    format!("added {id}")
}

pub fn list(items: &[Item]) -> String {
    let mut rendered = Vec::new();
    for item in items {
        let mark = if item.done { "x" } else { " " };
        rendered.push(format!("[{mark}] {id}: {title}", id = item.id, title = item.title));
    }
    rendered.join("\n")
}

pub fn done(items: &mut Vec<Item>, id: u64) -> String {
    if let Some(position) = items.iter().position(|item| item.id == id) {
        items[position].done = true;
        format!("done {id}")
    } else {
        format!("no item {id}")
    }
}

pub fn count(items: &[Item]) -> usize {
    items.len()
}
