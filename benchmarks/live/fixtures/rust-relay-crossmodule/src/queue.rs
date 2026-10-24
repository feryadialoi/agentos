//! Queue routing. On routing failure the envelope is parked by `dlq`.

use crate::envelope::Envelope;
use crate::journal::append;

#[derive(Debug, Clone, Copy)]
pub enum RouterDecision {
    Direct,
    Batched,
}

/// Route one envelope by its priority field. Nothing is parked here;
/// parking belongs to the caller's failure path.
pub fn route(envelope: &Envelope, decision: RouterDecision) -> String {
    let slot = match (envelope.priority.as_str(), decision) {
        ("high", RouterDecision::Direct) => "direct",
        (_, RouterDecision::Batched) => "batched",
        (other, RouterDecision::Direct) => other,
    };
    let _ = append(envelope.hp_mark.as_str());
    format!("routed:{slot}")
}
