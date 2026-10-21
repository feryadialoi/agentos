//! Durable identifiers for sessions, runs, messages and tool calls.
//!
//! Identifiers are UUIDv7 (time-ordered) so they sort naturally by creation
//! time in storage. `ToolCallId` is provider-defined (e.g. Anthropic's
//! `toolu_*` ids) and is kept as an opaque string.

use uuid::Uuid;

macro_rules! uuid_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// Generates a new time-ordered identifier.
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            /// Wraps an existing UUID.
            pub const fn from_uuid(value: Uuid) -> Self {
                Self(value)
            }

            /// Returns the underlying UUID.
            pub const fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

uuid_id! {
    /// Identifier of a persisted agent session.
    SessionId
}

uuid_id! {
    /// Identifier of a single agent run (one execution of the agent loop).
    RunId
}

uuid_id! {
    /// Identifier of a message in a conversation.
    MessageId
}

/// Identifier of a tool call as assigned by the model provider.
pub type ToolCallId = String;
