//! Gateway failures. Every variant is safe to render back to an
//! external operator: no secrets, no internal stack details.

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("invalid command: {0}")]
    Invalid(String),
    #[error("confirmation expired or already used")]
    ConfirmationExpired,
    #[error("duplicate command")]
    Duplicate,
    #[error("agentos service unavailable: {0}")]
    Upstream(String),
    #[error("delivery failed: {0}")]
    Delivery(String),
    /// The platform throttled the request. `retry_after` is the wait the
    /// platform asked for; durable senders reschedule on exactly this.
    #[error("delivery rate limited; retry after {:.3}s", retry_after.as_secs_f64())]
    RateLimited { retry_after: std::time::Duration },
    /// The platform refused the request itself (a 4xx other than a rate
    /// limit): resending the same message cannot succeed.
    #[error("delivery rejected ({status}): {detail}")]
    Rejected { status: u16, detail: String },
}

impl GatewayError {
    /// Whether resending the identical message may succeed later.
    pub fn is_permanent(&self) -> bool {
        matches!(self, Self::Rejected { .. })
    }
}
