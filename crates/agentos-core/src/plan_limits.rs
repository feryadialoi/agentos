//! How much of a subscription is used, as its provider last said.
//!
//! The limits belong to the account and not to a run, and they can arrive
//! after the answer they come with. So they are not an event of a run: the
//! provider reports them here, and who shows them watches.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

/// A stretch of time in which the plan allows so much.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanWindow {
    /// As the provider names it, such as `five_hour` or `seven_day`.
    pub name: String,
    /// The used part: 0 is nothing and 1 is all of it.
    pub used: f64,
    /// Unix epoch milliseconds.
    pub resets_at_ms: Option<u64>,
}

/// The windows of a plan at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanLimits {
    pub windows: Vec<PlanWindow>,
    /// When the provider said so, in Unix epoch milliseconds.
    pub at_ms: u64,
}

fn latest() -> &'static watch::Sender<Option<PlanLimits>> {
    static LATEST: OnceLock<watch::Sender<Option<PlanLimits>>> = OnceLock::new();
    LATEST.get_or_init(|| watch::channel(None).0)
}

/// Keeps `limits` as the latest of this process and wakes who watches.
pub fn report(limits: PlanLimits) {
    latest().send_replace(Some(limits));
}

/// Follows the limits. The receiver begins with the latest ones.
pub fn watch() -> watch::Receiver<Option<PlanLimits>> {
    latest().subscribe()
}
