//! Minimal Discord interaction parsing: only the fields the gateway
//! core needs are read; everything else is ignored. Rust types here
//! exist purely to extract provider-neutral inputs.

use serde_json::Value;

/// Discord interaction types implemented (subset the gateway uses).
pub const TYPE_PING: u8 = 1;
pub const TYPE_APPLICATION_COMMAND: u8 = 2;
pub const TYPE_MESSAGE_COMPONENT: u8 = 3;
pub const TYPE_AUTOCOMPLETE: u8 = 4;
pub const TYPE_MODAL_SUBMIT: u8 = 5;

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

/// Flatten a possibly-grouped command payload: `/mcp show` arrives as
/// top-level name `mcp` plus one SUB_COMMAND option. Returns the root
/// name, the effective (sub)command name, and resolved option values.
fn resolve_command(data: &Value, depth: usize) -> (String, String, Vec<(String, String)>) {
    let command = data
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let options = data
        .get("options")
        .and_then(Value::as_array)
        .map(|list| option_values(list))
        .unwrap_or_default();
    if let Some(sub) = data
        .get("options")
        .and_then(Value::as_array)
        .and_then(|list| {
            list.iter()
                .find(|option| option.get("type").and_then(Value::as_u64) == Some(1))
        })
    {
        // The recursion resolves the deepest subcommand's own values;
        // the root of the effective command is *this* level's name.
        let (_sub_root, sub_name, sub_options) = resolve_command(sub, depth + 1);
        // A bare group (no subcommand typed yet) keeps its own name so
        // the caller can answer with help text instead of failing.
        if depth == 0 && (sub_name.is_empty() || sub_options.is_empty()) {
            return (command.clone(), command.clone(), options);
        }
        return (command.clone(), sub_name, sub_options);
    }
    (command.clone(), command, options)
}

fn option_values(options: &[Value]) -> Vec<(String, String)> {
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
}

/// The focused (autocomplete-in-progress) option: `(name, current text)`.
fn focused_option(data: &Value, depth: usize) -> Option<(String, String)> {
    if depth > 4 {
        return None; // malformed nesting; give up rather than loop
    }
    let options = data.get("options")?.as_array()?;
    for option in options {
        if option.get("focused").and_then(Value::as_bool) == Some(true) {
            return Some((
                option.get("name")?.as_str()?.to_owned(),
                option
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ));
        }
    }
    // A group passes the focus down to its SUB_COMMAND payload.
    options
        .iter()
        .find(|option| option.get("type").and_then(Value::as_u64) == Some(1))
        .and_then(|sub| focused_option(sub, depth + 1))
}

/// Resolved slash-command focus: the command surface name, its resolved
/// `(name, value)` options, and the autocomplete-focused option.
type ResolvedFocus = (String, Vec<(String, String)>, Option<(String, String)>);

fn resolve_command_focused(data: &Value) -> ResolvedFocus {
    let command = data
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let subcommands = data
        .get("options")
        .and_then(Value::as_array)
        .and_then(|list| {
            list.iter()
                .find(|option| option.get("type").and_then(Value::as_u64) == Some(1))
        });
    let options = data
        .get("options")
        .and_then(Value::as_array)
        .map(|list| option_values(list))
        .unwrap_or_default();
    if let Some(sub) = subcommands {
        // The focused option resolves inside the SUB_COMMAND payload;
        // the command key stays this level's root name (`mcp`), which
        // is what the autocomplete routing matches on.
        let (_, _sub_name, sub_options) = resolve_command(sub, 0);
        return (command.clone(), sub_options, focused_option(sub, 0));
    }
    (command, options, focused_option(data, 0))
}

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
    /// An autocomplete request: `command` names the invoking subcommand,
    /// `option` the focused option, `value` the partial text so far.
    Autocomplete {
        command: String,
        option: String,
        value: String,
    },
    /// A submitted modal form: the modal's `custom_id` plus every text
    /// input as `(input custom_id, submitted value)`.
    ModalSubmit {
        custom_id: String,
        fields: Vec<(String, String)>,
    },
}

/// Collects `(custom_id, value)` from a modal's submitted components.
/// Text inputs arrive inside action rows (`components`) or, in the newer
/// label layout, under a single `component`; both are walked.
fn modal_fields(components: &[Value], depth: usize, fields: &mut Vec<(String, String)>) {
    if depth > 4 {
        return; // malformed nesting; give up rather than loop
    }
    for component in components {
        if let (Some(id), Some(value)) = (
            component.get("custom_id").and_then(Value::as_str),
            component.get("value").and_then(Value::as_str),
        ) {
            fields.push((id.to_owned(), value.to_owned()));
        }
        if let Some(children) = component.get("components").and_then(Value::as_array) {
            modal_fields(children, depth + 1, fields);
        }
        if let Some(child) = component.get("component") {
            modal_fields(std::slice::from_ref(child), depth + 1, fields);
        }
    }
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
                let (root, sub_name, options) = resolve_command(data, 0);
                // Grouped commands name the subcommand path (`mcp show`);
                // flat commands carry just their own name.
                let command = if root != sub_name {
                    format!("{root} {sub_name}")
                } else {
                    root
                };
                ParsedRequest::SlashCommand { command, options }
            }
            TYPE_AUTOCOMPLETE => {
                let data = object
                    .get("data")
                    .ok_or(InteractionError::MissingFields("data"))?;
                let (command, options, focus) = resolve_command_focused(data);
                let (option, value) =
                    focus.ok_or(InteractionError::MissingFields("focused option"))?;
                let _ = options;
                ParsedRequest::Autocomplete {
                    command,
                    option,
                    value,
                }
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
            TYPE_MODAL_SUBMIT => {
                let data = object
                    .get("data")
                    .ok_or(InteractionError::MissingFields("data"))?;
                let custom_id = data
                    .get("custom_id")
                    .and_then(Value::as_str)
                    .ok_or(InteractionError::MissingFields("custom_id"))?
                    .to_owned();
                let mut fields = Vec::new();
                if let Some(components) = data.get("components").and_then(Value::as_array) {
                    modal_fields(components, 0, &mut fields);
                }
                ParsedRequest::ModalSubmit { custom_id, fields }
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
    fn grouped_command_names_the_subcommand_path() {
        // Discord payloads for `/mcp login gateos`: a SUB_COMMAND option
        // nested under the group, carrying the leaf argument inside.
        let mut payload = serde_json::json!({
            "id": "43",
            "type": 2,
            "token": "tok",
            "channel_id": "chan-1",
            "guild_id": "guild-9",
            "data": {
                "name": "mcp",
                "options": [
                    {
                        "name": "login",
                        "type": 1,
                        "options": [{ "name": "name", "value": "gateos" }],
                    },
                ],
            },
        });
        payload["user"] = user_block();
        let interaction = DiscordInteraction::parse(&payload).expect("parsed");
        match interaction.request {
            ParsedRequest::SlashCommand { command, options } => {
                assert_eq!(command, "mcp login");
                assert!(options.iter().any(|(k, v)| k == "name" && v == "gateos"));
            }
            other => panic!("wrong request kind {other:?}"),
        }
    }

    #[test]
    fn bare_group_without_arguments_keeps_the_group_name() {
        // `/mcp list` has no arguments: the effective command stays the
        // group (`mcp`), which the SSH surface maps to the server list.
        let mut payload = serde_json::json!({
            "id": "44",
            "type": 2,
            "token": "tok",
            "channel_id": "chan-1",
            "data": {
                "name": "mcp",
                "options": [{ "name": "list", "type": 1, "options": [] }],
            },
        });
        payload["user"] = user_block();
        let interaction = DiscordInteraction::parse(&payload).expect("parsed");
        match interaction.request {
            ParsedRequest::SlashCommand { command, .. } => {
                assert_eq!(command, "mcp");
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
    fn modal_submit_carries_the_custom_id_and_text_inputs() {
        let payload = serde_json::json!({
            "id": "6", "type": 5, "token": "t",
            "channel_id": "c", "channel": { "type": 0, "id": "c" },
            "member": { "user": user_block() },
            "message": { "id": "m-1" },
            "data": {
                "custom_id": "gw:rsn:tok",
                "components": [
                    { "type": 1, "components": [
                        { "type": 4, "custom_id": "reason", "value": "wrong branch" }
                    ] }
                ],
            },
        });
        let interaction = DiscordInteraction::parse(&payload).expect("parsed");
        assert_eq!(interaction.kind, TYPE_MODAL_SUBMIT);
        assert_eq!(interaction.user_id, "100");
        match interaction.request {
            ParsedRequest::ModalSubmit { custom_id, fields } => {
                assert_eq!(custom_id, "gw:rsn:tok");
                assert_eq!(
                    fields,
                    vec![("reason".to_owned(), "wrong branch".to_owned())]
                );
            }
            other => panic!("wrong kind {other:?}"),
        }
    }

    #[test]
    fn modal_submit_reads_label_wrapped_inputs_and_empty_forms() {
        // Newer label layout: the input sits under `component`.
        let labelled = serde_json::json!({
            "id": "7", "type": 5, "token": "t", "channel_id": "c",
            "data": {
                "custom_id": "gw:rsn:tok",
                "components": [
                    { "type": 18, "component":
                        { "type": 4, "custom_id": "reason", "value": "" } }
                ],
            },
        });
        match DiscordInteraction::parse(&labelled)
            .expect("parsed")
            .request
        {
            ParsedRequest::ModalSubmit { fields, .. } => {
                assert_eq!(fields, vec![("reason".to_owned(), String::new())]);
            }
            other => panic!("wrong kind {other:?}"),
        }

        let bare = serde_json::json!({
            "id": "8", "type": 5, "token": "t", "channel_id": "c",
            "data": { "custom_id": "gw:rsn:tok" },
        });
        match DiscordInteraction::parse(&bare).expect("parsed").request {
            ParsedRequest::ModalSubmit { custom_id, fields } => {
                assert_eq!(custom_id, "gw:rsn:tok");
                assert!(fields.is_empty());
            }
            other => panic!("wrong kind {other:?}"),
        }
    }

    #[test]
    fn modal_submit_without_custom_id_is_refused() {
        let payload = serde_json::json!({
            "id": "9", "type": 5, "token": "t", "channel_id": "c",
            "data": { "components": [] },
        });
        assert_eq!(
            DiscordInteraction::parse(&payload).unwrap_err(),
            InteractionError::MissingFields("custom_id")
        );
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

    #[test]
    fn subgroup_flattens_to_the_subcommand() {
        let payload = serde_json::json!({
            "id": "4", "type": 2, "token": "t",
            "channel_id": "c", "channel": { "type": 0, "id": "c" },
            "data": {
                "id": "c1", "name": "agentos",
                "options": [
                    {
                        "name": "workflow", "type": 1,
                        "options": [{ "name": "id", "type": 3, "value": "wf-42" }],
                    }
                ],
            },
        });
        match DiscordInteraction::parse(&payload).expect("parsed").request {
            ParsedRequest::SlashCommand { command, options } => {
                // Grouped commands name the subcommand path (`mcp show`
                // convention), not the bare subcommand.
                assert_eq!(command, "agentos workflow");
                assert_eq!(options, vec![("id".to_owned(), "wf-42".to_owned())]);
            }
            other => panic!("wrong kind {other:?}"),
        }
    }

    #[test]
    fn autocomplete_resolves_the_focused_option() {
        let payload = serde_json::json!({
            "id": "5", "type": 4, "token": "t",
            "channel_id": "c", "channel": { "type": 0, "id": "c" },
            "data": {
                "id": "c2", "name": "agentos",
                "options": [
                    {
                        "name": "approvals", "type": 1,
                        "options": [
                            { "name": "workflow", "type": 3, "value": "pass", "focused": true },
                        ],
                    }
                ],
            },
        });
        match DiscordInteraction::parse(&payload).expect("parsed").request {
            ParsedRequest::Autocomplete {
                command,
                option,
                value,
            } => {
                // Autocomplete routes on the group's root name — that
                // is the command surface the caller matched against.
                assert_eq!(command, "agentos");
                assert_eq!(option, "workflow");
                assert_eq!(value, "pass");
            }
            other => panic!("wrong kind {other:?}"),
        }
    }
}
