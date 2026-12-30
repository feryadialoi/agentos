//! Normalized conversation content: roles, content blocks and messages.

use crate::ids::{MessageId, ToolCallId};

/// How a message that joined a running turn starts in the conversation. It
/// is a text block beside the tool results the model gets next.
pub const STEERED_PREFIX: &str = "<message-while-working>\n";
/// How it ends.
pub const STEERED_SUFFIX: &str = "\n</message-while-working>";

/// Author of a message.
///
/// Tool results are carried in [`Role::User`] messages, matching the
/// Anthropic protocol; the normalized model deliberately has no separate
/// `Tool` role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    /// Provider-neutral role name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// One typed block of message content.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// Plain text emitted by a participant.
    Text { text: String },
    /// An image supplied by a participant (user turns). `data` is raw
    /// bytes; serialization is base64 so durable stores stay text-safe.
    Image {
        media_type: String,
        #[serde(with = "image_bytes")]
        data: Vec<u8>,
    },
    /// A tool invocation requested by the model.
    ToolUse {
        id: ToolCallId,
        name: String,
        input: serde_json::Value,
    },
    /// The outcome of a previous [`ContentBlock::ToolUse`].
    ToolResult {
        tool_use_id: ToolCallId,
        content: String,
        is_error: bool,
    },
}

/// Base64 serde for image blocks: durable message stores serialize
/// content blocks as JSON text, so bytes go out as strings.
mod image_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        use base64::Engine as _;
        serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        use base64::Engine as _;
        let text = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(text.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

impl ContentBlock {
    /// Returns the text if this is a [`ContentBlock::Text`] block.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            ContentBlock::Text { text } => Some(text),
            _ => None,
        }
    }
}

/// A message in a conversation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

impl Message {
    /// Builds a user message containing a single text block.
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            id: MessageId::new(),
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// Builds a user turn with one text part and optional image parts
    /// (multimodal input; providers without vision degrade to their own
    /// handling of the image block).
    pub fn user_multimodal(text: String, images: Vec<ContentBlock>) -> Self {
        let mut content = Vec::with_capacity(images.len() + 1);
        content.push(ContentBlock::Text { text: text.clone() });
        content.extend(images);
        if content.len() == 1 {
            return Self::user_text(text);
        }
        Self {
            id: MessageId::new(),
            role: Role::User,
            content,
        }
    }

    /// Builds an assistant message from response content blocks.
    pub fn assistant(content: Vec<ContentBlock>) -> Self {
        Self {
            id: MessageId::new(),
            role: Role::Assistant,
            content,
        }
    }

    /// Builds a user message that answers one or more tool calls.
    pub fn tool_results(results: Vec<ContentBlock>) -> Self {
        Self {
            id: MessageId::new(),
            role: Role::User,
            content: results,
        }
    }

    /// Concatenates all text blocks of this message.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for block in &self.content {
            if let Some(text) = block.as_text() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        out
    }
}
