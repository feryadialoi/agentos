//! # agentos-gateway
//!
//! Provider-neutral message gateway for AgentOS: external principals,
//! conversation addresses, typed commands, authorization coordination,
//! confirmation state, idempotency, audit metadata, and channel-agnostic
//! rendering of the active identity ([`agentos_identity`]).
//!
//! Messaging-provider specifics (Discord payloads, signatures, REST
//! shapes) live in adapter crates and must not appear here. The gateway
//! core is a pipeline over ports:
//!
//! ```text
//! inbound (provider-neutral InboundCommand)
//!    -> dedup -> resolve principal -> authorize
//!    -> execute through AgentOS ports (WorkflowActions)
//!    -> render channel-agnostic OutboundMessage
//!    -> audit metadata
//! ```
//!
//! Identity is presentation only (`IdentitySource` snapshot); it can
//! change prose but never operational meaning, identifiers, or policy.

pub mod actions;
pub mod adapter;
pub mod audit;
pub mod authorize;
pub mod commands_spec;
pub mod confirmation;
pub mod domain;
pub mod error;
pub mod i18n;
pub mod identity;
pub mod pipeline;
pub mod render;

pub use actions::{
    ApprovalSummary, CancelPreview, LinkKind, ProviderReadiness, StatusReport, TaskSummary,
    WorkflowActions, WorkflowDetail, WorkflowSummary,
};
pub use adapter::MessageAdapter;
pub use audit::{GatewayAudit, GatewayAuditRecord};
pub use authorize::{AuthorizationDecision, AuthorizationService, BindingTable};
pub use confirmation::{ConfirmationRegistry, ExpiringConfirmation};
pub use domain::DeliveryReceipt;
pub use domain::{
    ConversationAddress, ExternalPrincipal, GatewayCommand, InboundCommand, InteractionId,
    MessageAction, MessageField, MessageKind, MessageProvider, OutboundMessage, Severity,
};
pub use error::GatewayError;
pub use i18n::{Catalog, CatalogError};
pub use identity::{DiscordPresentation, IdentitySnapshot, IdentitySource};
pub use pipeline::{GatewayCore, GatewayOutcome};
