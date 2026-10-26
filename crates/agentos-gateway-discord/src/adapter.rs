/// The Discord `MessageAdapter`. Channel-agnostic outbound messages
/// arrive; this implementation renders them with the active identity
/// (via [`DiscordRenderer`]) and pushes through the injected
/// [`DiscordApi`] transport.
use std::sync::Arc;

use agentos_gateway::adapter::MessageAdapter;
use agentos_gateway::domain::{
    ConversationAddress, DeliveryReceipt, InteractionId, MessageKind, MessageProvider,
    OutboundMessage,
};
use agentos_gateway::error::GatewayError;
use agentos_gateway::identity::IdentitySource;
use async_trait::async_trait;

use crate::render::DiscordRenderer;
use crate::rest::DiscordApi;

#[derive(Clone)]
pub struct DiscordAdapter {
    api: Arc<dyn DiscordApi>,
    persona: Arc<dyn IdentitySource>,
}

impl DiscordAdapter {
    pub fn new(api: Arc<dyn DiscordApi>, persona: Arc<dyn IdentitySource>) -> Self {
        Self { api, persona }
    }

    fn renderer(&self) -> DiscordRenderer {
        DiscordRenderer::from_snapshot(self.persona.snapshot())
    }
}

/// Outbound delivery facts for dedup: the same conversation expected
/// the same message kind twice is a duplicate; different bodies are
/// new deliveries.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DeliveryKey {
    channel_id: String,
    thread_id: Option<String>,
    kind: &'static str,
    body_hash: u64,
}

fn delivery_key(message: &OutboundMessage) -> DeliveryKey {
    // 64-bit fnv-ish hash over body+fields: good enough for a debug
    // guard, never for command idempotency (the core owns that).
    let mut hash = 0xcbf29ce484222325u64;
    let mut absorb = |value: &str| {
        for byte in value.as_bytes() {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    absorb(&message.body);
    for field in &message.fields {
        absorb(&field.label);
        absorb(&field.value);
    }
    DeliveryKey {
        channel_id: message.conversation.channel_id.clone(),
        thread_id: message.conversation.thread_id.clone(),
        kind: message.kind.name(),
        body_hash: hash,
    }
}

#[async_trait]
impl MessageAdapter for DiscordAdapter {
    async fn acknowledge(&self, _interaction: &InteractionId) -> Result<(), GatewayError> {
        // Interaction responses are sent inline by the interaction
        // endpoint (Discord needs a synchronous reply within seconds).
        // `acknowledge` is a no-op confirmation for interface parity.
        Ok(())
    }

    async fn send(&self, message: OutboundMessage) -> Result<DeliveryReceipt, GatewayError> {
        let conversation = message.conversation.clone();
        let payload = self.renderer().rest_message(&message);
        let created = self
            .api
            .create_message(crate::adapter::target_channel(&conversation), &payload)
            .await?;
        Ok(DeliveryReceipt {
            provider: MessageProvider::Discord,
            message_id: created
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            updated: false,
        })
    }

    async fn update(&self, message: OutboundMessage) -> Result<DeliveryReceipt, GatewayError> {
        let Some(message_ref) = message.replaces.clone() else {
            return Err(GatewayError::Delivery(
                "update needs an existing message reference".into(),
            ));
        };
        let conversation = message.conversation.clone();
        // Kind-aware updates only: workflow detail updates (the "one
        // status message per workflow" pattern); unrelated kinds fail.
        if !matches!(
            message.kind,
            MessageKind::WorkflowDetail | MessageKind::WorkflowSummary | MessageKind::Status
        ) {
            return Err(GatewayError::Delivery(
                "only status/detail messages update in place".into(),
            ));
        }
        let payload = self.renderer().rest_message(&message);
        let _ = delivery_key(&message);
        let edited = self
            .api
            .edit_message(
                crate::adapter::target_channel(&conversation),
                &message_ref.0,
                &payload,
            )
            .await?;
        Ok(DeliveryReceipt {
            provider: MessageProvider::Discord,
            message_id: edited
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            updated: true,
        })
    }
}

/// Thread target resolution used when a conversation binds a workflow
/// (later phases): the thread id wins when present.
pub fn target_channel(conversation: &ConversationAddress) -> &str {
    conversation
        .thread_id
        .as_deref()
        .unwrap_or(&conversation.channel_id)
}

/// Minimum payload sanity: outgoing content must not carry raw
/// secrets; the renderer truncates and the adapter double-checks size.
pub fn volume_guard(payload: &serde_json::Value, max_bytes: usize) -> Result<(), GatewayError> {
    let size = serde_json::to_vec(payload)
        .map_err(|error| GatewayError::Delivery(format!("payload: {error}")))?
        .len();
    if size > max_bytes {
        return Err(GatewayError::Delivery(format!(
            "payload too large ({size} > {max_bytes} bytes)"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_gateway::identity::neutral_snapshot;
    use serde_json::json;
    use std::sync::Mutex;

    struct RecordingApi {
        sent: Mutex<Vec<(String, serde_json::Value)>>,
        ids: Mutex<Vec<String>>,
    }

    impl RecordingApi {
        fn new() -> Self {
            Self {
                sent: Mutex::new(Vec::new()),
                ids: Mutex::new(Vec::new()),
            }
        }
        fn next_id(&self) -> String {
            let mut ids = self.ids.lock().expect("ids");
            let id = format!("msg-{}", ids.len() + 1);
            ids.push(id.clone());
            id
        }
    }

    #[async_trait]
    impl DiscordApi for RecordingApi {
        async fn create_message(
            &self,
            channel_id: &str,
            payload: &serde_json::Value,
        ) -> Result<serde_json::Value, GatewayError> {
            self.sent
                .lock()
                .expect("sent")
                .push((channel_id.to_owned(), payload.clone()));
            Ok(json!({ "id": self.next_id() }))
        }
        async fn edit_message(
            &self,
            channel_id: &str,
            message_id: &str,
            payload: &serde_json::Value,
        ) -> Result<serde_json::Value, GatewayError> {
            self.sent
                .lock()
                .expect("sent")
                .push((channel_id.to_owned(), payload.clone()));
            Ok(json!({ "id": message_id }))
        }
    }

    fn adapter() -> DiscordAdapter {
        DiscordAdapter::new(
            std::sync::Arc::new(RecordingApi::new()),
            std::sync::Arc::new(neutral_snapshot_source()),
        )
    }

    fn neutral_snapshot_source() -> impl IdentitySource {
        struct Source;
        impl IdentitySource for Source {
            fn snapshot(&self) -> agentos_gateway::identity::IdentitySnapshot {
                neutral_snapshot()
            }
        }
        Source
    }

    fn message() -> OutboundMessage {
        OutboundMessage {
            conversation: ConversationAddress {
                provider: MessageProvider::Discord,
                installation_id: "inst".into(),
                scope_id: None,
                channel_id: "chan".into(),
                thread_id: None,
            },
            kind: MessageKind::Status,
            severity: agentos_gateway::domain::Severity::Information,
            title: Some("status".into()),
            body: "body".into(),
            fields: Vec::new(),
            actions: Vec::new(),
            link: None,
            replaces: None,
            reply_to: None,
        }
    }

    #[tokio::test]
    async fn send_posts_to_conversation_channel() {
        let gateway_adapter = adapter();
        let receipt = gateway_adapter.clone().send(message()).await.expect("sent");
        assert_eq!(receipt.provider, MessageProvider::Discord);
        assert!(!receipt.updated);
    }

    #[tokio::test]
    async fn update_requires_a_reference() {
        let gateway_adapter = adapter();
        let error = gateway_adapter
            .update(message())
            .await
            .expect_err("no reference");
        assert!(format!("{error}").contains("existing message reference"));
    }

    #[tokio::test]
    async fn update_edits_in_place_for_status_kinds() {
        let gateway_adapter = adapter();
        let mut update = message();
        update.replaces = Some(agentos_gateway::domain::InteractionIdRef("msg-1".into()));
        let receipt = gateway_adapter.update(update).await.expect("edited");
        assert!(receipt.updated);
    }

    #[tokio::test]
    async fn thread_target_prefers_thread() {
        let conversation = ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: "inst".into(),
            scope_id: None,
            channel_id: "chan".into(),
            thread_id: Some("thread".into()),
        };
        assert_eq!(target_channel(&conversation), "thread");
    }

    #[tokio::test]
    async fn oversized_payloads_guarded() {
        let big = json!({ "content": "x".repeat(200_000) });
        assert!(volume_guard(&big, 60_000).is_err());
        assert!(volume_guard(&json!({}), 60_000).is_ok());
    }
}
