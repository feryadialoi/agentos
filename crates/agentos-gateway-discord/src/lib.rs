//! # agentos-gateway-discord
//!
//! Discord adapter for the AgentOS message gateway. Everything Discord
//! lives here: Ed25519 interaction verification, slash-command parsing
//! into provider-neutral commands, interaction responses, embed
//! rendering from the AgentOS identity, and the REST delivery client.
//!
//! Invariants (0035):
//! - no gateway logic (authorization, workflow knowledge) in this crate;
//! - the active identity is consumed via snapshot, never re-implemented;
//! - secrets never appear in messages, embeds, custom IDs, or logs.

pub mod adapter;
pub mod gateway_ws;
pub mod interaction;
pub mod render;
pub mod rest;
pub mod signature;

pub use adapter::DiscordAdapter;
pub use gateway_ws::{
    EventHandler as GatewayEventHandler, GatewayEvent, GatewaySocketConfig, SocketHealth,
    SocketHealthSnapshot, run as run_gateway_socket,
};
pub use interaction::{DiscordInteraction, InteractionError, ParsedRequest};
pub use render::{DiscordRenderer, RenderedDiscord};
pub use rest::{DiscordApi, HttpDiscordApi, shared};
pub use signature::{
    ReplayGuard, SIGNATURE_HEADER, SignatureVerifier, TIMESTAMP_HEADER, VerificationError,
};
