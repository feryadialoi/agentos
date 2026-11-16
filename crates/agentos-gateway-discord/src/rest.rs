//! Discord REST delivery. Bot-token bearer goes in this module only;
//! secrets stay here, never in gateways, embeds, or logs.

use std::sync::Arc;

use agentos_gateway::domain::{ConversationAddress, MessageProvider};
use agentos_gateway::error::GatewayError;
use async_trait::async_trait;
use serde_json::{Value, json};

/// Platform delivery surface (injected; tests supply a fake).
#[async_trait]
pub trait DiscordApi: Send + Sync {
    /// `POST /channels/{channel_id}/messages` (message create; threads
    /// use the thread's channel id).
    async fn create_message(
        &self,
        channel_id: &str,
        payload: &Value,
    ) -> Result<Value, GatewayError>;

    /// `POST /channels/{channel}/messages/{message}/threads` — starts
    /// a task thread anchored to the triggering message.
    async fn start_thread_from_message(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
    ) -> Result<Value, GatewayError> {
        let _ = (channel_id, message_id, name);
        Err(GatewayError::Delivery(
            "thread creation unsupported by this DiscordApi".into(),
        ))
    }

    /// `PUT /channels/{thread}/thread-members/@me` — joins a thread so
    /// its MESSAGE_CREATE events dispatch to the gateway socket. Not
    /// reliably implicit for REST-created threads.
    async fn join_thread(&self, thread_id: &str) -> Result<(), GatewayError> {
        let _ = thread_id;
        Err(GatewayError::Delivery(
            "thread joining unsupported by this DiscordApi".into(),
        ))
    }

    /// `PATCH /channels/{channel_id}/messages/{message_id}`.
    async fn edit_message(
        &self,
        channel_id: &str,
        message_id: &str,
        payload: &Value,
    ) -> Result<Value, GatewayError>;

    /// Registered gateway messages: id + conversation location, so
    /// follow-up updates can edit in place.
    fn conversation_of(&self, payload: &Value) -> Option<ConversationAddress> {
        let _ = payload;
        None
    }
    /// API base URL override (test + self-hosted compatibility).
    fn base_url(&self) -> String {
        "https://discord.com/api/v10".into()
    }

    /// Discord gateway WebSocket transport (v0.13 phase 2): responder
    /// for interactions that arrive over the gateway socket instead of
    /// the public HTTP endpoint. Default refuses (fake APIs and tests
    /// that never exercise the WS path keep compiling unchanged).
    async fn interaction_callback(
        &self,
        interaction_id: &str,
        token: &str,
        payload: &Value,
    ) -> Result<Value, GatewayError> {
        let _ = (interaction_id, token, payload);
        Err(GatewayError::Delivery(
            "interaction callback unsupported by this DiscordApi".into(),
        ))
    }

    /// `PATCH /webhooks/{application_id}/{token}/messages/@original`:
    /// delivers the answer to a deferred interaction by editing its
    /// original response (the placeholder of a deferred command, or the
    /// message a deferred component sits on). Default refuses.
    async fn edit_original_interaction_response(
        &self,
        application_id: &str,
        token: &str,
        payload: &Value,
    ) -> Result<Value, GatewayError> {
        let _ = (application_id, token, payload);
        Err(GatewayError::Delivery(
            "interaction follow-ups unsupported by this DiscordApi".into(),
        ))
    }

    /// `POST /webhooks/{application_id}/{token}`: a follow-up message to
    /// an interaction (ephemeral when `flags` carries 64). Default refuses.
    async fn create_followup_message(
        &self,
        application_id: &str,
        token: &str,
        payload: &Value,
    ) -> Result<Value, GatewayError> {
        let _ = (application_id, token, payload);
        Err(GatewayError::Delivery(
            "interaction follow-ups unsupported by this DiscordApi".into(),
        ))
    }

    /// Best-effort guild-scoped slash-command registration so
    /// commands exist without serving a public interactions URL.
    /// Default refuses (same reasoning as `interaction_callback`).
    async fn register_guild_commands(
        &self,
        guild_id: &str,
        application_id: &str,
        commands: &[Value],
    ) -> Result<Value, GatewayError> {
        let _ = (guild_id, application_id, commands);
        Err(GatewayError::Delivery(
            "command registration unsupported by this DiscordApi".into(),
        ))
    }

    /// `PUT /applications/{app}/commands` — application-global bulk
    /// upsert (same replace semantics as the guild-scoped variant).
    async fn register_global_commands(
        &self,
        application_id: &str,
        commands: &[Value],
    ) -> Result<Value, GatewayError> {
        let _ = (application_id, commands);
        Err(GatewayError::Delivery(
            "command registration unsupported by this DiscordApi".into(),
        ))
    }

    /// `GET /applications/{app}/guilds/{guild}/commands` — the current
    /// registered command set (registration diff-sync).
    async fn list_guild_commands(
        &self,
        application_id: &str,
        guild_id: &str,
    ) -> Result<Vec<Value>, GatewayError> {
        let _ = (application_id, guild_id);
        Err(GatewayError::Delivery(
            "command registration unsupported by this DiscordApi".into(),
        ))
    }

    /// `POST /channels/{id}/typing` — the chat "typing…" indicator;
    /// the bubble lasts ~10 s, refreshed by repeated calls.
    async fn trigger_typing(&self, channel_id: &str) -> Result<(), GatewayError> {
        let _ = channel_id;
        Err(GatewayError::Delivery(
            "typing indicator unsupported by this DiscordApi".into(),
        ))
    }

    /// `DELETE /channels/{id}/messages/{id}` — removes a bot message
    /// (the status card is retired once the real answer lands).
    async fn delete_message(&self, channel_id: &str, message_id: &str) -> Result<(), GatewayError> {
        let _ = (channel_id, message_id);
        Err(GatewayError::Delivery(
            "message deletion unsupported by this DiscordApi".into(),
        ))
    }

    /// `GET` a Discord CDN attachment URL (§13): host-allowlisted
    /// (Discord's CDNs only — caller URLs are untrusted), bounded; the
    /// HTTP impl caps response size rather than buffering blind.
    /// Default refuses; the gateway's host check is independent.
    async fn fetch_cdn(&self, url: &str) -> Result<Vec<u8>, GatewayError> {
        let _ = url;
        Err(GatewayError::Delivery(
            "CDN fetch unsupported by this DiscordApi".into(),
        ))
    }

    /// `PUT /channels/{c}/messages/{m}/reactions/{emoji}/@me` — the
    /// bot's own reaction (unicode emoji, e.g. "👀").
    async fn add_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), GatewayError> {
        let _ = (channel_id, message_id, emoji);
        Err(GatewayError::Delivery(
            "reactions unsupported by this DiscordApi".into(),
        ))
    }

    /// `DELETE /channels/{c}/messages/{m}/reactions/{emoji}/@me` —
    /// removes the bot's own reaction (lifecycle choreography).
    async fn remove_own_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), GatewayError> {
        let _ = (channel_id, message_id, emoji);
        Err(GatewayError::Delivery(
            "reactions unsupported by this DiscordApi".into(),
        ))
    }

    /// `GET /channels/{id}` — thread resolution: type 11/12 channels
    /// carry the `parent_id` this transport needs for allowlists.
    async fn channel_info(&self, channel_id: &str) -> Result<Value, GatewayError> {
        let _ = channel_id;
        Err(GatewayError::Delivery(
            "channel info unsupported by this DiscordApi".into(),
        ))
    }

    /// `GET /channels/{id}/messages?after={id}&limit={n}`: messages
    /// posted after `after` (all of the newest `limit` when `None`), in
    /// the order Discord returns them (newest first).
    async fn messages_after(
        &self,
        channel_id: &str,
        after: Option<&str>,
        limit: u8,
    ) -> Result<Vec<Value>, GatewayError> {
        let _ = (channel_id, after, limit);
        Err(GatewayError::Delivery(
            "message listing unsupported by this DiscordApi".into(),
        ))
    }

    /// `GET /users/@me`: the bot's own user (token check).
    async fn current_user(&self) -> Result<Value, GatewayError> {
        Err(GatewayError::Delivery(
            "current user unsupported by this DiscordApi".into(),
        ))
    }
}

/// Percent-encodes a path segment past the ASCII unreserved set, so
/// unicode emoji survive in reaction URLs.
pub fn percent_encode(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.extend(format!("%{byte:02X}").chars()),
        }
    }
    out
}

/// HTTP implementation of [`DiscordApi`]. Never logs payloads or
/// tokens; only method, route, and status.
#[derive(Debug, Clone)]
pub struct HttpDiscordApi {
    http: reqwest::Client,
    base_url: String,
    bot_token: Option<String>,
}

impl HttpDiscordApi {
    pub fn new(bot_token: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(format!(
                "agentos-gateway (discord) v{}",
                env!("CARGO_PKG_VERSION")
            ))
            // One hung request must not block the outbox worker every bot shares.
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .expect("static client configuration");
        Self {
            http,
            base_url: "https://discord.com/api/v10".into(),
            bot_token,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// The same client without the bot token, for interaction webhooks.
    fn interaction_webhook(&self) -> Self {
        Self {
            bot_token: None,
            ..self.clone()
        }
    }

    async fn call(
        &self,
        method: reqwest::Method,
        url: String,
        json: Value,
    ) -> Result<Value, GatewayError> {
        self.send_bounded(method.clone(), url.clone(), json, 0)
            .await
    }

    /// Sends one request; 5xx responses retry (bounded).
    async fn send_bounded(
        &self,
        method: reqwest::Method,
        url: String,
        json: Value,
        _attempt: u8,
    ) -> Result<Value, GatewayError> {
        // Bounded 5xx retry loop: Discord blips 502s occasionally; a
        // single retry keeps that from surfacing as a user-visible
        // failure. GETs and `null` bodies go body-less (Discord
        // rejects JSON bodies on GETs).
        let mut warned = false;
        for attempt in 0..3u8 {
            let mut request = self.http.request(method.clone(), &url);
            if let Some(token) = &self.bot_token {
                // Bot tokens authenticate with the `Bot` scheme;
                // Discord's REST API rejects `Bearer` bot tokens (401).
                request = request.header(reqwest::header::AUTHORIZATION, format!("Bot {token}"));
            }
            if !json.is_null() {
                request = request
                    .header("Content-Type", "application/json")
                    .json(&json);
            }
            let response = request
                .send()
                .await
                .map_err(|error| GatewayError::Delivery(format!("discord transport: {error}")))?;
            let status = response.status();
            if status.is_server_error() && attempt < 2 {
                if !warned {
                    tracing::warn!(
                        %status,
                        url = %redact_url(&url),
                        "discord rest 5xx; retrying"
                    );
                    warned = true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
            // Rate limitation: surfaced as a structured wait so the
            // durable outbound queue reschedules on exactly what Discord
            // asked for (body `retry_after`, else the `Retry-After`
            // header, both in seconds).
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let header = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<f64>().ok());
                let body = response
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|body| body.get("retry_after").and_then(Value::as_f64));
                let seconds = body
                    .or(header)
                    .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                    .unwrap_or(1.0);
                return Err(GatewayError::RateLimited {
                    retry_after: std::time::Duration::from_secs_f64(seconds),
                });
            }
            if !status.is_success() {
                // Method+route+status is logged; for 4xx the body names
                // the offending field exactly, which is the difference
                // between guessing and fixing a malformed payload. The
                // body never contains secrets (it echoes the rejected
                // fields Discord parsed).
                let detail = if status.is_client_error() {
                    response
                        .text()
                        .await
                        .map(|body| format!(" {body}"))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                tracing::warn!(%status, url = %redact_url(&url), "discord rest failed{detail}");
                if status.is_client_error() {
                    return Err(GatewayError::Rejected {
                        status: status.as_u16(),
                        detail: format!("discord rest status {status}"),
                    });
                }
                return Err(GatewayError::Delivery(format!(
                    "discord rest status {status}"
                )));
            }
            // Success bodies decode as JSON, but no-body responses
            // (204 typing, no-content replies) decode to `Value::Null`.
            let text = response
                .text()
                .await
                .map_err(|error| GatewayError::Delivery(format!("discord transport: {error}")))?;
            if text.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_str(&text).map_err(|error| {
                GatewayError::Delivery(format!("discord response shape: {error}"))
            });
        }
        Err(GatewayError::Delivery(
            "discord rest exhausted retries (5xx)".into(),
        ))
    }
}

fn redact_url(url: &str) -> String {
    // Strip query strings: Discord embeds nothing sensitive there, but
    // the gateway never gambles.
    url.split('?').next().unwrap_or(url).to_owned()
}

/// Message text comes from a model, so it may contain `@everyone`,
/// `@here` or a role mention. Unless the caller chose its own
/// `allowed_mentions`, only user mentions notify anyone: a bot can still
/// address a person or a sibling bot, and can never ping a whole server.
fn with_safe_mentions(payload: &Value) -> Value {
    let mut payload = payload.clone();
    if let Some(fields) = payload.as_object_mut() {
        fields
            .entry("allowed_mentions")
            .or_insert_with(|| json!({ "parse": ["users"] }));
    }
    payload
}

#[async_trait]
impl DiscordApi for HttpDiscordApi {
    async fn create_message(
        &self,
        channel_id: &str,
        payload: &Value,
    ) -> Result<Value, GatewayError> {
        self.call(
            reqwest::Method::POST,
            format!("{}/channels/{channel_id}/messages", self.base_url),
            with_safe_mentions(payload),
        )
        .await
    }

    async fn start_thread_from_message(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
    ) -> Result<Value, GatewayError> {
        self.call(
            reqwest::Method::POST,
            format!(
                "{}/channels/{channel_id}/messages/{message_id}/threads",
                self.base_url
            ),
            json!({
                "name": name,
                "auto_archive_duration": 1440,
            }),
        )
        .await
    }

    async fn join_thread(&self, thread_id: &str) -> Result<(), GatewayError> {
        self.call(
            reqwest::Method::PUT,
            format!(
                "{self_base}/channels/{thread_id}/thread-members/@me",
                self_base = self.base_url
            ),
            Value::Null,
        )
        .await?;
        Ok(())
    }

    async fn edit_message(
        &self,
        channel_id: &str,
        message_id: &str,
        payload: &Value,
    ) -> Result<Value, GatewayError> {
        self.call(
            reqwest::Method::PATCH,
            format!(
                "{}/channels/{channel_id}/messages/{message_id}",
                self.base_url
            ),
            with_safe_mentions(payload),
        )
        .await
    }

    /// `POST /interactions/{id}/{token}/callback` — the WebSocket-side
    /// reply path: type-4 (content) responses within the interaction
    /// window, no public HTTP endpoint involved.
    async fn interaction_callback(
        &self,
        interaction_id: &str,
        token: &str,
        payload: &Value,
    ) -> Result<Value, GatewayError> {
        self.call(
            reqwest::Method::POST,
            format!(
                "{}/interactions/{interaction_id}/{token}/callback",
                self.base_url
            ),
            payload.clone(),
        )
        .await
    }

    /// Interaction webhooks authenticate by the interaction token in the
    /// path, so the bot token is not sent.
    async fn edit_original_interaction_response(
        &self,
        application_id: &str,
        token: &str,
        payload: &Value,
    ) -> Result<Value, GatewayError> {
        self.interaction_webhook()
            .call(
                reqwest::Method::PATCH,
                format!(
                    "{}/webhooks/{application_id}/{token}/messages/@original",
                    self.base_url
                ),
                with_safe_mentions(payload),
            )
            .await
    }

    async fn create_followup_message(
        &self,
        application_id: &str,
        token: &str,
        payload: &Value,
    ) -> Result<Value, GatewayError> {
        self.interaction_webhook()
            .call(
                reqwest::Method::POST,
                format!("{}/webhooks/{application_id}/{token}", self.base_url),
                with_safe_mentions(payload),
            )
            .await
    }

    /// `PUT /applications/{app}/guilds/{guild}/commands` — guild-scoped
    /// upsert; bulk replaces the command set for that guild.
    async fn register_guild_commands(
        &self,
        guild_id: &str,
        application_id: &str,
        commands: &[Value],
    ) -> Result<Value, GatewayError> {
        self.call(
            reqwest::Method::PUT,
            format!(
                "{}/applications/{application_id}/guilds/{guild_id}/commands",
                self.base_url
            ),
            serde_json::Value::Array(commands.to_vec()),
        )
        .await
    }

    async fn register_global_commands(
        &self,
        application_id: &str,
        commands: &[Value],
    ) -> Result<Value, GatewayError> {
        self.call(
            reqwest::Method::PUT,
            format!("{}/applications/{application_id}/commands", self.base_url),
            serde_json::Value::Array(commands.to_vec()),
        )
        .await
    }

    async fn fetch_cdn(&self, url: &str) -> Result<Vec<u8>, GatewayError> {
        // Hard host allowlist here too: the trait surface never fetches
        // anything Discord's CDN doesn't serve, whoever the caller is.
        const CDN_HOSTS: [&str; 2] = ["cdn.discordapp.com", "media.discordapp.net"];
        const LIMIT: usize = 10 * 1024 * 1024;
        let scheme_host = url
            .split_once("://")
            .ok_or_else(|| GatewayError::Delivery("attachment url malformed".into()))?;
        if scheme_host.0 != "https" && scheme_host.0 != "http" {
            return Err(GatewayError::Delivery("attachment scheme refused".into()));
        }
        let host_end = scheme_host.1.find('/').unwrap_or(scheme_host.1.len());
        let host = &scheme_host.1[..host_end];
        if !CDN_HOSTS.contains(&host) {
            return Err(GatewayError::Delivery(format!(
                "attachment host {host} refused (Discord CDN only)"
            )));
        }
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|error| GatewayError::Delivery(format!("attachment fetch: {error}")))?;
        if !response.status().is_success() {
            return Err(GatewayError::Delivery(format!(
                "attachment fetch status {}",
                response.status()
            )));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|error| GatewayError::Delivery(format!("attachment body: {error}")))?;
        if bytes.len() > LIMIT {
            return Err(GatewayError::Delivery(format!(
                "attachment oversized ({} bytes; limit is {LIMIT})",
                bytes.len()
            )));
        }
        Ok(bytes.to_vec())
    }

    async fn trigger_typing(&self, channel_id: &str) -> Result<(), GatewayError> {
        self.call(
            reqwest::Method::POST,
            format!(
                "{self_base}/channels/{channel_id}/typing",
                self_base = self.base_url
            ),
            Value::Null,
        )
        .await?;
        Ok(())
    }

    async fn delete_message(&self, channel_id: &str, message_id: &str) -> Result<(), GatewayError> {
        self.call(
            reqwest::Method::DELETE,
            format!(
                "{self_base}/channels/{channel_id}/messages/{message_id}",
                self_base = self.base_url
            ),
            Value::Null,
        )
        .await?;
        Ok(())
    }

    async fn list_guild_commands(
        &self,
        application_id: &str,
        guild_id: &str,
    ) -> Result<Vec<Value>, GatewayError> {
        let value = self
            .call(
                reqwest::Method::GET,
                format!(
                    "{self_base}/applications/{application_id}/guilds/{guild_id}/commands",
                    self_base = self.base_url
                ),
                Value::Null,
            )
            .await?;
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    async fn add_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), GatewayError> {
        self.call(
            reqwest::Method::PUT,
            format!(
                "{}/channels/{channel_id}/messages/{message_id}/reactions/{}/@me",
                self.base_url,
                percent_encode(emoji)
            ),
            Value::Null,
        )
        .await?;
        Ok(())
    }

    async fn remove_own_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), GatewayError> {
        self.call(
            reqwest::Method::DELETE,
            format!(
                "{}/channels/{channel_id}/messages/{message_id}/reactions/{}/@me",
                self.base_url,
                percent_encode(emoji)
            ),
            Value::Null,
        )
        .await?;
        Ok(())
    }

    async fn channel_info(&self, channel_id: &str) -> Result<Value, GatewayError> {
        self.call(
            reqwest::Method::GET,
            format!("{}/channels/{channel_id}", self.base_url),
            Value::Null,
        )
        .await
    }

    async fn messages_after(
        &self,
        channel_id: &str,
        after: Option<&str>,
        limit: u8,
    ) -> Result<Vec<Value>, GatewayError> {
        let mut url = format!(
            "{}/channels/{channel_id}/messages?limit={}",
            self.base_url,
            limit.clamp(1, 100)
        );
        if let Some(after) = after {
            url.push_str(&format!("&after={}", percent_encode(after)));
        }
        let value = self.call(reqwest::Method::GET, url, Value::Null).await?;
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    async fn current_user(&self) -> Result<Value, GatewayError> {
        self.call(
            reqwest::Method::GET,
            format!("{}/users/@me", self.base_url),
            Value::Null,
        )
        .await
    }
}

pub fn shared(api: impl DiscordApi + 'static) -> Arc<dyn DiscordApi> {
    Arc::new(api)
}

/// New agentos-gateway `MessageProvider` value for Discord.
pub const PROVIDER: MessageProvider = MessageProvider::Discord;

/// Builds the initial Discord create-message envelope used by the
/// gateway channel (kept here so REST shape stays adapter-private).
pub fn envelope(conversation: &ConversationAddress, content: Value) -> Value {
    json!({
        "channel_id": conversation.channel_id,
        "payload": content,
    })
}

#[cfg(test)]
mod tests {
    use super::{DiscordApi, HttpDiscordApi};
    use agentos_gateway::error::GatewayError;
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use serde_json::json;

    /// One-route Discord stand-in answering every create with `reply`.
    async fn stand_in(reply: fn() -> axum::response::Response) -> String {
        let router = axum::Router::new().route(
            "/channels/{channel_id}/messages",
            axum::routing::post(move || async move { reply() }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve");
        });
        format!("http://{addr}")
    }

    async fn create(base: String) -> Result<serde_json::Value, GatewayError> {
        HttpDiscordApi::new(None)
            .with_base_url(base)
            .create_message("c-1", &json!({ "content": "hi" }))
            .await
    }

    #[test]
    fn a_message_only_notifies_users_unless_the_caller_says_otherwise() {
        let defaulted = super::with_safe_mentions(&json!({ "content": "@everyone hi <@&7>" }));
        assert_eq!(defaulted["allowed_mentions"], json!({ "parse": ["users"] }));
        assert_eq!(defaulted["content"], "@everyone hi <@&7>");

        let explicit = json!({ "content": "hi", "allowed_mentions": { "parse": [] } });
        assert_eq!(super::with_safe_mentions(&explicit), explicit);
    }

    #[tokio::test]
    async fn rate_limit_carries_the_body_retry_after() {
        let base = stand_in(|| {
            (
                StatusCode::TOO_MANY_REQUESTS,
                axum::Json(json!({ "retry_after": 0.25, "global": false })),
            )
                .into_response()
        })
        .await;
        match create(base).await {
            Err(GatewayError::RateLimited { retry_after }) => {
                assert_eq!(retry_after, std::time::Duration::from_millis(250));
            }
            other => panic!("expected a structured rate limit, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rate_limit_falls_back_to_the_retry_after_header() {
        let base = stand_in(|| {
            let mut headers = HeaderMap::new();
            headers.insert("retry-after", HeaderValue::from_static("3"));
            (StatusCode::TOO_MANY_REQUESTS, headers, "slow down").into_response()
        })
        .await;
        match create(base).await {
            Err(GatewayError::RateLimited { retry_after }) => {
                assert_eq!(retry_after, std::time::Duration::from_secs(3));
            }
            other => panic!("expected a structured rate limit, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn deferred_answers_go_to_the_interaction_webhook_without_the_bot_token() {
        type Seen = std::sync::Arc<std::sync::Mutex<Vec<String>>>;
        let seen: Seen = Default::default();
        let record = |seen: Seen, method: &'static str| {
            move |uri: axum::http::Uri, headers: HeaderMap, body: String| async move {
                seen.lock().unwrap().push(format!(
                    "{method} {uri} auth={} {body}",
                    headers.contains_key("authorization")
                ));
                axum::Json(json!({ "id": "m" }))
            }
        };
        let router = axum::Router::new()
            .route(
                "/webhooks/{app}/{token}/messages/@original",
                axum::routing::patch(record(seen.clone(), "PATCH")),
            )
            .route(
                "/webhooks/{app}/{token}",
                axum::routing::post(record(seen.clone(), "POST")),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve");
        });
        let api =
            HttpDiscordApi::new(Some("secret".into())).with_base_url(format!("http://{addr}"));
        api.edit_original_interaction_response("app", "tok", &json!({ "content": "done" }))
            .await
            .expect("edit");
        api.create_followup_message("app", "tok", &json!({ "content": "no", "flags": 64 }))
            .await
            .expect("follow-up");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(
            seen[0].starts_with("PATCH /webhooks/app/tok/messages/@original auth=false"),
            "{seen:?}"
        );
        assert!(
            seen[1].starts_with("POST /webhooks/app/tok auth=false"),
            "{seen:?}"
        );
        assert!(seen[1].contains("\"flags\":64"), "{seen:?}");
    }

    #[tokio::test]
    async fn client_errors_are_permanent_rejections() {
        let base = stand_in(|| {
            (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "message": "Invalid Form Body" })),
            )
                .into_response()
        })
        .await;
        let error = create(base).await.expect_err("400 fails");
        assert!(error.is_permanent(), "400 is permanent: {error:?}");
        assert!(matches!(error, GatewayError::Rejected { status: 400, .. }));
    }
}
