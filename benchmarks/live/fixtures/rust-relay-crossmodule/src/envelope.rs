//! Envelope shape: the routing slot derives from one struct field.

#[derive(Debug, Clone)]
pub struct Envelope {
    pub id: String,
    /// This field selects the routing slot in `queue::route`: "high"
    /// takes the direct lane, everything else the batched lane.
    pub priority: String,
    pub payload: String,
    pub hp_mark: String,
}

pub fn new(id: &str, priority: &str, payload: &str) -> Envelope {
    Envelope {
        id: id.to_owned(),
        priority: priority.to_owned(),
        payload: payload.to_owned(),
        hp_mark: format!("mark:{id}"),
    }
}
