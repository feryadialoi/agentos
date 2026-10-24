//! fmtkv: ledger events -> pinned text lines (stdlib only).

pub mod render;
pub mod style;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Commit,
    Pull,
    Incident,
    Meta,
    Blank,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    /// Ordered key/value pairs; renderers consume them verbatim.
    pub fields: Vec<(String, String)>,
}

impl Entry {
    /// First value for `key`, if present.
    pub fn value(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

pub use render::render;
