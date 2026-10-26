//! Minimal Discord interaction parsing: only the fields the gateway
//! core needs are read; everything else is ignored. Rust types here
//! exist purely to extract provider-neutral inputs.

use serde_json::Value;

/// Discord interaction types implemented (subset the gateway uses).
pub const TYPE_PING: u8 = 1;
pub const TYPE_APPLICATION_COMMAND: u8 = 2;
pub const TYPE_MESSAGE_COMPONENT: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractionError {
    /// JSON parse failure — safe to answer with a generic error.
    MalformedPayload,
    /// Unknown interaction type (webhook events arrive later).
    UnsupportedType,
    /// Command/form data missing required pieces.
    MissingFields(&'static str),
}

impl std::fmt::Display for InteractionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MalformedPayload => write!(formatter, "malformed interaction payload"),
            Self::UnsupportedType => write!(formatter, "interaction type not handled"),
            Self::MissingFields(fields) => write!(formatter, "missing fields: {fields}"),
        }
    }
}

impl std::error::Error for InteractionError {}

/// Parsed interaction context. Every field stays an opaque string.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscordInteraction {
    pub interaction_id: String,
    pub guild_id: Option<String>,
    pub channel_id: String,
    /// Present for threads: the message target id within the channel.
    pub thread_id: Option<String>,
    pub kind: u8,
    pub user_id: String,
    pub username: String,
    pub token: String,
    pub request: ParsedRequest,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParsedRequest {
    /// Application health handshake when registering the URL.
    Ping,
    /// `data.name` + resolved option values.
    SlashCommand {
        command: String,
        options: Vec<(String, String)>,
    },
    /// Button/select custom id (gateway action token format decided in
    /// later phases).
    ComponentClick { custom_id: String },
}

impl DiscordInteraction {
    /// Parses from a verified payload. Signature verification happens
    /// BEFORE this function; parsing never trusts by itself.
    pub fn parse(payload: &Value) -> Result<Self, InteractionError> {
        let object = payload
            .as_object()
            .ok_or(InteractionError::MalformedPayload)?;
        let interaction_id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or(InteractionError::MalformedPayload)?
            .to_owned();
        let kind = object
            .get("type")
            .and_then(Value::as_u64)
            .ok_or(InteractionError::MalformedPayload)? as u8;
        let token = object
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        // Users may arrive inside `member.user` (guilds) or `user` (DMs).
        // Ping interactions carry no user; the authorization layer
        // rejects empty ids, so parsing stays lenient here.
        let (user_id, username) = object
            .get("member")
            .and_then(|member| member.get("user"))
            .or_else(|| object.get("user"))
            .map(|user| {
                (
                    user.get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    user.get("username")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .unwrap_or_default();

        // Ping interactions carry no channel; commands always do.
        let channel_id = object
            .get("channel_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let guild_id = object
            .get("guild_id")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let request = match kind {
            TYPE_PING => ParsedRequest::Ping,
            TYPE_APPLICATION_COMMAND => {
                let data = object
                    .get("data")
                    .ok_or(InteractionError::MissingFields("data"))?;
                let command = data
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or(InteractionError::MissingFields("command name"))?
                    .to_owned();
                let options = data
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|options| {
                        options
                            .iter()
                            .filter_map(|option| {
                                Some((
                                    option.get("name")?.as_str()?.to_owned(),
                                    option
                                        .get("value")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_owned(),
                                ))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                ParsedRequest::SlashCommand { command, options }
            }
            TYPE_MESSAGE_COMPONENT => {
                let custom_id = object
                    .get("data")
                    .and_then(|data| data.get("custom_id"))
                    .and_then(Value::as_str)
                    .ok_or(InteractionError::MissingFields("custom_id"))?
                    .to_owned();
                ParsedRequest::ComponentClick { custom_id }
            }
            _ => return Err(InteractionError::UnsupportedType),
        };

        let thread_id = thread_for(payload, &channel_id);
        Ok(Self {
            interaction_id,
            guild_id,
            thread_id,
            // `channel_id` is reused as-is; it names the conversational
            // surface (a thread id when replying inside a thread).
            channel_id,
            kind,
            user_id,
            username,
            token,
            request,
        })
    }
}

/// Threads deliver the thread id under `channel.id` with a
/// `parent_id`; plain channels carry `id` too. The gateway thread id
/// is only present when the inbound channel is actually a thread.
fn thread_for(payload: &Value, channel_id: &str) -> Option<String> {
    let is_thread = matches!(
        payload.pointer("/channel/type").and_then(Value::as_u64),
        Some(10..=12)
    );
    if is_thread {
        Some(channel_id.to_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_block() -> Value {
        serde_json::json!({
            "id": "100",
            "username": "operator",
        })
    }

    #[test]
    fn parse_slash_command() {
        let mut payload = serde_json::json!({
            "id": "42",
            "type": 2,
            "token": "tok",
            "channel_id": "chan-1",
            "channel": { "type": 0, "id": "chan-1" },
            "guild_id": "guild-9",
            "data": {
                "name": "agentos",
                "options": [
                    { "name": "workflow", "value": "wf-abc" },
                    { "name": "detail", "type": 5, "value": true },
                ],
            },
        });
        payload["user"] = user_block();
        let interaction = DiscordInteraction::parse(&payload).expect("parsed");
        assert_eq!(interaction.channel_id, "chan-1");
        assert_eq!(interaction.guild_id.as_deref(), Some("guild-9"));
        assert_eq!(interaction.user_id, "100");
        assert_eq!(interaction.username, "operator");
        match interaction.request {
            ParsedRequest::SlashCommand { command, options } => {
                assert_eq!(command, "agentos");
                assert_eq!(options.len(), 2);
                assert!(
                    options
                        .iter()
                        .any(|(name, value)| name == "workflow" && value == "wf-abc")
                );
                assert!(
                    options
                        .iter()
                        .any(|(name, value)| name == "detail" && value.is_empty())
                );
            }
            other => panic!("wrong request kind {other:?}"),
        }
    }

    #[test]
    fn non_thread_has_no_thread_id() {
        let payload = serde_json::json!({
            "id": "43", "type": 1, "token": "txt", "channel_id": "c",
            "channel": { "type": 0, "id": "c" },
        });
        let interaction = DiscordInteraction::parse(&payload).expect("parsed");
        assert_eq!(interaction.thread_id, None);
    }

    #[test]
    fn thread_marks_thread_id() {
        // Duplicates keep parity; a thread is its own thread id.
        let payload = serde_json::json!({
            "id": "44", "type": 1, "token": "txtn", "channel_id": "threadx",
            "channel": { "type": 11, "id": "threadx", "parent_id": "chan-1" },
        });
        let interaction = DiscordInteraction::parse(&payload).expect("parsed");
        assert_eq!(interaction.thread_id.as_deref(), Some("threadx"));
    }

    #[test]
    fn member_user_resolved() {
        let payload = serde_json::json!({
            "id": "45", "type": 2, "token": "tok2", "channel_id": "c2",
            "channel": { "type": 0, "id": "c2" },
            "data": { "name": "agentos", "options": [] },
            "member": { "user": user_block() },
        });
        let interaction = DiscordInteraction::parse(&payload).expect("parsed");
        assert_eq!(interaction.user_id, "100");
    }

    #[test]
    fn ping_and_component_acknowledged() {
        let ping = serde_json::json!({
            "id": "1", "type": 1, "token": "t",
            "channel_id": "c", "channel": { "type": 0, "id": "c" },
        });
        assert!(DiscordInteraction::parse(&ping).is_ok());

        let component = serde_json::json!({
            "id": "2", "type": 3, "token": "t",
            "channel_id": "c", "channel": { "type": 0, "id": "c" },
            "data": { "custom_id": "act:tok" },
        });
        match DiscordInteraction::parse(&component)
            .expect("parsed")
            .request
        {
            ParsedRequest::ComponentClick { custom_id } => assert_eq!(custom_id, "act:tok"),
            other => panic!("wrong kind {other:?}"),
        }
    }

    #[test]
    fn unsupported_type_rejected() {
        let webhook = serde_json::json!({
            "id": "3", "type": 6, "token": "t", "channel_id": "c",
        });
        assert_eq!(
            DiscordInteraction::parse(&webhook).unwrap_err(),
            InteractionError::UnsupportedType
        );
    }
}
