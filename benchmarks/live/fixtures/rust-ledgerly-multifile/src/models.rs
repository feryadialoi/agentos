//! ledger model.

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Item {
    pub id: u64,
    pub title: String,
    pub done: bool,
}
