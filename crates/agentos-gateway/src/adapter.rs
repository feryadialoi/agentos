//! The adapter contract every messaging platform implements. All calls
//! are durably retryable from the caller's side; implementations must
//! be idempotent for identical messages (equal identity, equal body).

use async_trait::async_trait;

use crate::domain::{DeliveryReceipt, InteractionId, OutboundMessage};
use crate::error::GatewayError;

#[async_trait]
pub trait MessageAdapter: Send + Sync {
    /// Acknowledges a platform interaction within its deadline
    /// (Discord: under 3 s). Receiving after the deadline is a failure.
    async fn acknowledge(&self, interaction: &InteractionId) -> Result<(), GatewayError>;

    /// Sends a new message and returns durable proof of delivery.
    async fn send(&self, message: OutboundMessage) -> Result<DeliveryReceipt, GatewayError>;

    /// Updates an existing message in place (one status message per
    /// workflow thread is preferred over repeat posts).
    async fn update(&self, message: OutboundMessage) -> Result<DeliveryReceipt, GatewayError>;
}
