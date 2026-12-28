//! What happens when something happens to an order.

pub mod audit;
pub mod email;
pub mod event;
pub mod export;
pub mod ledger;
pub mod metrics;
pub mod permissions;
pub mod replay;
pub mod status;
pub mod stock;
pub mod timeline;
pub mod webhook;

pub use event::Event;

/// `1234` as `12.34`.
pub fn money(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    format!("{sign}{}.{:02}", cents.abs() / 100, cents.abs() % 100)
}
