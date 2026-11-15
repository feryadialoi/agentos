//! Discord-rendering of gateway `OutboundMessage`s, styled by the
//! AgentOS identity snapshot (Orbi) — never by hard-coded personality
//! in this crate. Operational content passes through verbatim.

use agentos_gateway::domain::{ActionStyle, OutboundMessage, Severity};
use agentos_gateway::identity::IdentitySnapshot;
use serde_json::{Value, json};

/// Payload emitted for Discord delivery (either an interaction
/// response or a REST message create/edit).
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedDiscord {
    application_json: Value,
}

impl RenderedDiscord {
    pub fn raw(&self) -> &Value {
        &self.application_json
    }
}

/// Builds Discord messages from gateway messages + identity.
#[derive(Debug, Clone)]
pub struct DiscordRenderer {
    persona: IdentitySnapshot,
}

impl DiscordRenderer {
    pub fn from_snapshot(persona: IdentitySnapshot) -> Self {
        Self { persona }
    }

    pub fn persona(&self) -> &IdentitySnapshot {
        &self.persona
    }

    /// Interaction-response envelope (`type 4`) carrying the message.
    pub fn interaction_reply(&self, message: &OutboundMessage) -> Value {
        json!({
            "type": 4,
            "data": self.embed_or_content(message),
        })
    }

    /// REST create/edit payload.
    pub fn rest_message(&self, message: &OutboundMessage) -> Value {
        self.embed_or_content(message)
    }

    fn embed_or_content(&self, message: &OutboundMessage) -> Value {
        // The identity decides embed usage via its own channel profile.
        if self.persona.discord.use_embeds {
            self.embed(message)
        } else {
            self.plain(message)
        }
    }

    fn embed(&self, message: &OutboundMessage) -> Value {
        let mut payload = json!({
            // Username is taken from the identity channels block when
            // the deployment sets one, else the manifest display name.
            "username": self
                .persona
                .discord
                .display_name
                .clone()
                .unwrap_or_else(|| self.persona.display_name.clone()),
            "embeds": [{
                "title": message.title.clone().unwrap_or_default(),
                "description": message.body,
                "color": color(message.severity, self.persona.accent_color.as_deref()),
                "fields": message
                    .fields
                    .iter()
                    .map(|field| json!({
                        "name": truncate(&field.label, 256),
                        "value": truncate(&field.value, 1024),
                        "inline": false,
                    }))
                    .collect::<Vec<_>>(),
                // Avatar stays an identity-subsystem fact; the gateway
                // only references the URL it was given.
                "footer": self
                    .persona
                    .discord
                    .status
                    .clone()
                    .map(|status| json!({ "text": status })),
            }],
        });
        // Chat-style reply linkage: answers visually quote the source
        // message (the command the operator typed).
        if let Some(reply) = &message.reply_to {
            payload["message_reference"] = json!({
                "type": 0,
                "message_id": reply.0,
            });
        }
        if let Some(url) = &self.persona.avatar_url {
            payload["embeds"][0]["thumbnail"] = json!({ "url": url });
        }
        // Message links: the embed title becomes tappable and the link
        // ships as a Discord link button (style 5) on its own row —
        // footer text is plain, never a clickable surface.
        if let Some(link) = &message.link {
            payload["embeds"][0]["url"] = json!(link.url);
        }
        let components = self.component_rows(message);
        if !components.is_empty() {
            payload["components"] = json!(components);
        }
        payload
    }

    /// Component rows: custom actions (token buttons), then any message
    /// link as its own link-style button — no interaction handling, the
    /// URL opens directly from Discord.
    fn component_rows(&self, message: &OutboundMessage) -> Vec<Value> {
        if !self.persona.discord.use_buttons {
            return Vec::new();
        }
        let mut rows = Vec::new();
        if !message.actions.is_empty() {
            rows.push(json!({
                "type": 1,
                "components": message
                    .actions
                    .iter()
                    .map(|action| json!({
                        "type": 2,
                        "style": action_style(action.style),
                        "label": truncate(&action.label, 80),
                        "custom_id": action.action,
                    }))
                    .collect::<Vec<_>>(),
            }));
        }
        if let Some(link) = &message.link {
            rows.push(json!({
                "type": 1,
                "components": [{
                    "type": 2,
                    "style": 5, // LINK
                    "label": truncate(&link.label, 80),
                    "url": link.url,
                }],
            }));
        }
        rows
    }

    /// Plain-text fallback (identity asked for no embeds).
    fn plain(&self, message: &OutboundMessage) -> Value {
        let mut text = String::new();
        if let Some(title) = &message.title {
            text.push_str(&format!("**{title}**\n"));
        }
        text.push_str(&message.body);
        for field in &message.fields {
            text.push_str(&format!("\n{}: {}", field.label, field.value));
        }
        let mut payload = json!({
            "content": truncate(&text, 1900),
        });
        // Links must arrive complete: append after the body truncation,
        // so the URL can never be cut mid-line (Discord autolinks bare
        // and markdown links in plain content).
        if let Some(link) = &message.link {
            payload["content"] = json!(format!(
                "{}\n[{}]({})",
                payload["content"].as_str().unwrap_or_default(),
                link.label,
                link.url
            ));
        }
        let components = self.component_rows(message);
        if !components.is_empty() {
            payload["components"] = json!(components);
        }
        payload
    }
}
fn action_style(style: ActionStyle) -> u8 {
    match style {
        ActionStyle::Primary => 1,
        ActionStyle::Secondary => 2,
        ActionStyle::Danger => 4,
    }
}

/// Severity accents; identity accent color covers Information.
fn color(severity: Severity, accent: Option<&str>) -> i64 {
    baseline(severity, accent)
        .and_then(|hex| i64::from_str_radix(hex.trim_start_matches('#'), 16).ok())
        // Gateway-must-respond fallback color (Discord default gray).
        .unwrap_or(0)
}

/// `Severity::Information` uses the persona accent; attention/failure
/// colors stay recognizable regardless of palette, but precedence is
/// identity accent for normal traffic.
fn baseline(severity: Severity, accent: Option<&str>) -> Option<&str> {
    match severity {
        Severity::Information => accent,
        // Selected neutral warning colors: amber/red families.
        Severity::Attention => accent.or(Some("#FFA500")),
        Severity::Failure => accent.or(Some("#FF4040")),
    }
}

fn truncate(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_owned();
    }
    // Slicing at `max` panics when it falls inside a multi-byte character,
    // so step back to the nearest boundary first.
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_gateway::domain::{
        ActionStyle, ConversationAddress, MessageField, MessageKind, MessageLink, MessageProvider,
    };
    use agentos_gateway::identity::{DiscordPresentation, neutral_snapshot};

    fn conversation() -> ConversationAddress {
        ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: "inst".into(),
            scope_id: None,
            channel_id: "chan".into(),
            thread_id: None,
        }
    }

    fn orbi() -> IdentitySnapshot {
        IdentitySnapshot {
            display_name: "Orbi".into(),
            role: "companion".into(),
            accent_color: Some("#4F46E5".into()),
            avatar_url: Some("http://127.0.0.1:4096/api/v1/identity/avatar".into()),
            version: "sha256:abc".into(),
            degraded: false,
            discord: DiscordPresentation {
                display_name: Some("orbi".into()),
                username: None,
                status: Some("watching your agents".into()),
                use_embeds: true,
                use_buttons: true,
                use_threads: true,
                maximum_detail: None,
            },
        }
    }

    fn message() -> OutboundMessage {
        OutboundMessage {
            conversation: conversation(),
            kind: MessageKind::Status,
            severity: Severity::Information,
            title: Some("Orbi — AgentOS status".into()),
            body: "everything nominal".into(),
            fields: vec![
                MessageField {
                    label: "Workflows".into(),
                    value: "3 total".into(),
                },
                MessageField {
                    label: "wf-123".into(),
                    value: "Blocked reason: rework budget exhausted".into(),
                },
            ],
            actions: Vec::new(),
            link: None,
            replaces: None,
            reply_to: None,
        }
    }

    #[test]
    fn identity_name_and_status_reach_embeds() {
        let renderer = DiscordRenderer::from_snapshot(orbi());
        let payload = renderer.interaction_reply(&message());
        assert_eq!(payload["data"]["username"], "orbi");
        assert_eq!(payload["type"], 4);
        let embed = &payload["data"]["embeds"][0];
        assert_eq!(embed["description"], "everything nominal");
        assert_eq!(embed["footer"]["text"], "watching your agents");
    }

    #[test]
    fn accent_color_sets_embed_tint() {
        let renderer = DiscordRenderer::from_snapshot(orbi());
        let payload = renderer.rest_message(&message());
        assert_eq!(payload["embeds"][0]["color"], 0x4F46E5);
    }

    #[test]
    fn neutral_fallback_has_no_pretended_avatar() {
        let renderer = DiscordRenderer::from_snapshot(neutral_snapshot());
        let payload = renderer.rest_message(&message());
        assert!(
            payload["embeds"][0].get("thumbnail").is_none(),
            "neutral fallback has no avatar"
        );
        assert_eq!(payload["username"], "Gateway");
    }

    #[test]
    fn message_links_render_as_clickable_button() {
        // The /mcp login reply: the authorize URL must open from
        // Discord, so it ships as a LINK button (never footer text).
        let mut outgoing = message();
        outgoing.link = Some(MessageLink {
            label: "Authorize".into(),
            url: "https://gateos.example.dev/auth/authorize?challenge=T".into(),
        });
        outgoing.actions = Vec::new();
        let renderer = DiscordRenderer::from_snapshot(orbi());
        let payload = renderer.rest_message(&outgoing);
        let button = &payload["components"][0]["components"][0];
        assert_eq!(button["type"], 2);
        assert_eq!(button["style"], 5, "LINK style");
        assert_eq!(button["label"], "Authorize");
        assert_eq!(
            button["url"],
            "https://gateos.example.dev/auth/authorize?challenge=T"
        );
        // No custom_id on a link button: nothing interacts server-side.
        assert!(button.get("custom_id").is_none());
    }

    #[test]
    fn buttons_render_with_action_tokens_not_payloads() {
        let mut outgoing = message();
        outgoing.actions = vec![agentos_gateway::domain::MessageAction {
            label: "Inspect".into(),
            action: "gtw:abc123".into(),
            style: ActionStyle::Primary,
        }];
        outgoing.link = Some(MessageLink {
            label: "Inspect".into(),
            url: "http://127.0.0.1:4096/workflows".into(),
        });
        let renderer = DiscordRenderer::from_snapshot(orbi());
        let payload = renderer.rest_message(&outgoing);
        let button = &payload["components"][0]["components"][0];
        assert_eq!(
            button["custom_id"], "gtw:abc123",
            "token, never payload/secret"
        );
        assert_eq!(button["label"], "Inspect");
        assert_eq!(
            payload["embeds"][0]["url"],
            "http://127.0.0.1:4096/workflows"
        );
    }

    #[test]
    fn truncate_never_cuts_inside_a_character() {
        // Every limit from 0 to the full length, over 1-, 2-, 3- and 4-byte characters.
        let value = "aé兴🙂".repeat(8);
        for max in 0..=value.len() {
            let clipped = truncate(&value, max);
            assert!(clipped.len() <= max);
            assert!(value.starts_with(&clipped));
        }
    }
}

#[cfg(test)]
#[path = "render_props.rs"]
mod props;
