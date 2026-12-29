//! Anthropic Messages API streaming provider.

use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;
use serde_json::{Value, json};

use crate::sse;

use agentos_core::ids::ToolCallId;
use agentos_core::message::{ContentBlock, Message, Role};
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, StopReason, Usage};
use agentos_core::provider::{Capabilities, ModelStream, Provider, ProviderError};
use base64::Engine as _;

const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Wrapper that keeps API credentials out of logs and debug output.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Exposes the secret to the HTTP client only.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

/// Configuration for [`AnthropicProvider`].
#[derive(Debug, Clone)]
pub struct AnthropicConfig {
    /// Registered-instance name used in `<name>/<model>` model specs.
    pub name: String,
    pub api_key: Secret,
    /// API root, overridable for proxies and local gateways.
    pub base_url: String,
    pub connect_timeout: Duration,
    /// Maximum wait between stream chunks; a provider that stops sending
    /// bytes ends the run with a `Network` error instead of hanging.
    /// Zero disables the deadline (equivalent to the previous behavior).
    pub stream_idle_timeout: Duration,
    /// Operator-declared capability overrides; `None` uses the verified
    /// protocol defaults for this first-party implementation.
    pub capabilities: Option<Capabilities>,
    /// Extra HTTP headers attached to every request (e.g. gateway
    /// routing/session headers).
    pub extra_headers: Vec<(String, String)>,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            name: "anthropic".to_owned(),
            api_key: Secret::new(String::new()),
            base_url: DEFAULT_BASE_URL.to_owned(),
            connect_timeout: Duration::from_secs(10),
            stream_idle_timeout: Duration::from_secs(600),
            capabilities: None,
            extra_headers: Vec::new(),
        }
    }
}

/// Streaming provider for the Anthropic Messages API.
pub struct AnthropicProvider {
    client: reqwest::Client,
    config: AnthropicConfig,
    capabilities: Capabilities,
}

impl std::fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("name", &self.config.name)
            .field("base_url", &self.config.base_url)
            .field("api_key", &self.config.api_key)
            .finish()
    }
}

impl AnthropicProvider {
    /// Creates a provider from its configuration.
    pub fn new(config: AnthropicConfig) -> Result<Self, ProviderError> {
        let capabilities = config
            .capabilities
            .unwrap_or_else(Capabilities::verified_protocol_defaults);
        let client = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .user_agent(concat!("agentos/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ProviderError::Network(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            client,
            config,
            capabilities,
        })
    }

    /// Convenience constructor from a plaintext API key.
    pub fn from_key(api_key: impl Into<String>) -> Result<Self, ProviderError> {
        Self::new(AnthropicConfig {
            api_key: Secret::new(api_key),
            ..AnthropicConfig::default()
        })
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    fn validate_model(&self, model: &str) -> Result<(), ProviderError> {
        if model.trim().is_empty() {
            return Err(ProviderError::InvalidRequest(
                "empty model id for provider".into(),
            ));
        }
        Ok(())
    }

    /// Anthropic exposes `GET /v1/models`; inventory enumeration needs
    /// a valid credential.
    async fn list_models(&self) -> Result<Vec<String>, ProviderError> {
        let url = format!("{}/v1/models", self.config.base_url.trim_end_matches('/'));
        let response = self
            .client
            .get(&url)
            .header("x-api-key", self.config.api_key.expose())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .send()
            .await
            .map_err(map_request_error)?;
        if response.status().as_u16() == 404 {
            return Err(ProviderError::Protocol(
                "endpoint does not expose a model inventory (/v1/models returned 404); \
                 consult the provider documentation and reference models explicitly"
                    .into(),
            ));
        }
        let status = response.status();
        if !status.is_success() {
            return Err(error_from_status(
                status.as_u16(),
                parse_retry_after(response.headers()),
                &response.text().await.unwrap_or_default(),
            ));
        }
        let payload: serde_json::Value = response
            .json()
            .await
            .map_err(|e| ProviderError::Protocol(format!("model inventory response: {e}")))?;
        payload
            .get("data")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(serde_json::Value::as_str))
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .ok_or_else(|| {
                ProviderError::Protocol("model inventory response missing data[].id".into())
            })
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let body = build_request_body(&request);
        let url = format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'));

        let mut call = self
            .client
            .post(&url)
            .header("x-api-key", self.config.api_key.expose())
            .header("anthropic-version", ANTHROPIC_VERSION);
        for (name, value) in &self.config.extra_headers {
            call = call.header(name, value);
        }
        let response = crate::idle::send_within(self.config.stream_idle_timeout, async {
            call.json(&body).send().await.map_err(map_request_error)
        })
        .await?;

        let status = response.status();
        if !status.is_success() {
            let retry_after = parse_retry_after(response.headers());
            let text = response.text().await.unwrap_or_default();
            return Err(error_from_status(status.as_u16(), retry_after, &text));
        }

        let byte_stream: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>> =
            Box::pin(response.bytes_stream());
        let state = StreamState {
            bytes: crate::idle::ByteStream::new(byte_stream, self.config.stream_idle_timeout),
            decoder: sse::SseDecoder::new(),
            pending: VecDeque::new(),
            acc: ResponseAccumulator::default(),
            saw_completed: false,
            done: false,
        };

        let stream = futures::stream::unfold(state, |mut st| async move {
            if st.done {
                return None;
            }
            loop {
                if let Some(item) = st.pop_event() {
                    if st.saw_completed || item.is_err() {
                        st.done = true;
                    }
                    return Some((item, st));
                }

                match st.bytes.next().await {
                    Some(Ok(chunk)) => match st.decoder.push(&chunk) {
                        Ok(events) => st.pending.extend(events),
                        Err(e) => {
                            st.done = true;
                            return Some((
                                Err(ProviderError::Protocol(format!("malformed SSE data: {e}"))),
                                st,
                            ));
                        }
                    },
                    Some(Err(e)) => {
                        st.done = true;
                        return Some((Err(ProviderError::Network(stream_fail_text(e))), st));
                    }
                    None => {
                        // Flush any trailing partial block, then surface a
                        // protocol error if the stream ended without a
                        // terminal `message_stop`.
                        match st.decoder.finish() {
                            Ok(events) => st.pending.extend(events),
                            Err(e) => {
                                st.done = true;
                                return Some((
                                    Err(ProviderError::Protocol(format!(
                                        "malformed SSE data: {e}"
                                    ))),
                                    st,
                                ));
                            }
                        }
                        if let Some(item) = st.pop_event() {
                            if st.saw_completed || item.is_err() {
                                st.done = true;
                            }
                            return Some((item, st));
                        }
                        st.done = true;
                        return Some((
                            Err(ProviderError::Protocol(
                                "stream ended before message_stop".into(),
                            )),
                            st,
                        ));
                    }
                }
            }
        });

        Ok(Box::pin(stream))
    }
}

#[derive(Default)]
pub(crate) struct ResponseAccumulator {
    blocks: Vec<BlockBuilder>,
    usage: Usage,
    stop_reason: Option<StopReason>,
}

enum BlockBuilder {
    /// A block this adapter does not carry (thinking, server tools). It
    /// holds the index, and leaves nothing in the response.
    Skipped,
    Text(String),
    ToolUse {
        id: ToolCallId,
        name: String,
        json: String,
    },
}

struct StreamState {
    bytes: crate::idle::ByteStream,
    decoder: sse::SseDecoder,
    pending: VecDeque<sse::SseEvent>,
    acc: ResponseAccumulator,
    saw_completed: bool,
    done: bool,
}

impl StreamState {
    /// Maps one pending SSE block into a provider event, if any.
    fn pop_event(&mut self) -> Option<Result<ProviderEvent, ProviderError>> {
        while let Some(event) = self.pending.pop_front() {
            match handle_sse_event(&mut self.acc, &event) {
                Ok(Some(ev)) => {
                    self.saw_completed = matches!(ev, ProviderEvent::Completed(_));
                    return Some(Ok(ev));
                }
                Ok(None) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
        None
    }
}

/// Human-readable cause for a failed stream read: transport error or an
/// idle window the provider never refreshed.
fn stream_fail_text(e: crate::idle::ByteFail) -> String {
    match e {
        crate::idle::ByteFail::Read(e) => format!("stream read failed: {e}"),
        crate::idle::ByteFail::Idle(window) => {
            format!("stream idle for {window:?}; the provider stopped sending data")
        }
    }
}

pub(crate) fn handle_sse_event(
    acc: &mut ResponseAccumulator,
    event: &sse::SseEvent,
) -> Result<Option<ProviderEvent>, ProviderError> {
    match event.event.as_str() {
        "ping" => Ok(None),
        _ if event.data.trim().is_empty() => {
            // Gateways can terminate a block with a bare `data:` line;
            // nothing decodable, so observe and continue.
            Ok(None)
        }
        "message_start" => {
            let data: Value = parse_data(&event.data)?;
            // The API reports what it read from and wrote to the prompt cache
            // apart from the rest; the model read all of it.
            acc.usage.input_tokens = [
                "/message/usage/input_tokens",
                "/message/usage/cache_creation_input_tokens",
                "/message/usage/cache_read_input_tokens",
            ]
            .iter()
            .filter_map(|field| data.pointer(field)?.as_u64())
            .fold(0, u64::saturating_add);
            acc.usage.cached_input_tokens = data
                .pointer("/message/usage/cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Ok(None)
        }
        "content_block_start" => {
            let data: Value = parse_data(&event.data)?;
            let index = data.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let block = data.get("content_block").cloned().unwrap_or(Value::Null);
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    ensure_len(acc, index);
                    acc.blocks[index] = BlockBuilder::Text(String::new());
                    Ok(None)
                }
                Some("tool_use") => {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    ensure_len(acc, index);
                    acc.blocks[index] = BlockBuilder::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        json: String::new(),
                    };
                    Ok(Some(ProviderEvent::ToolUseStarted { index, id, name }))
                }
                other => {
                    // thinking, redacted_thinking, server_tool_use,
                    // web_search_tool_result, ... Reasoning and server
                    // tool blocks are real Anthropic stream content;
                    // hard-failing killed the whole run on streams the
                    // API genuinely produces. Observe and continue.
                    tracing::debug!(
                        block_type = ?other,
                        index,
                        "content block type not supported by this adapter; ignored"
                    );
                    Ok(None)
                }
            }
        }
        "content_block_delta" => {
            let data: Value = parse_data(&event.data)?;
            let index = data.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let delta = data.get("delta").cloned().unwrap_or(Value::Null);
            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    let text = delta
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match acc.blocks.get_mut(index) {
                        Some(BlockBuilder::Text(buf)) => {
                            buf.push_str(text);
                            Ok(Some(ProviderEvent::TextDelta {
                                text: text.to_owned(),
                            }))
                        }
                        // A delta landing on the wrong block kind (or
                        // an index that was never started) used to be
                        // silently dropped from the accumulator while
                        // still emitted to the consumer, letting the
                        // two diverge. Emit nothing instead.
                        Some(_) => {
                            tracing::warn!(
                                index,
                                "text delta landed on a non-text block; consumer event dropped"
                            );
                            Ok(None)
                        }
                        None => {
                            tracing::warn!(
                                index,
                                "text delta references a block index that was never started; \
                                 consumer event dropped"
                            );
                            Ok(None)
                        }
                    }
                }
                Some("input_json_delta") => {
                    let partial = delta
                        .get("partial_json")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match acc.blocks.get_mut(index) {
                        Some(BlockBuilder::ToolUse { json, .. }) => {
                            json.push_str(partial);
                            Ok(Some(ProviderEvent::ToolUseInputDelta {
                                index,
                                delta: partial.to_owned(),
                            }))
                        }
                        // Same consumer/accumulator divergence guard as
                        // for text deltas above.
                        Some(_) => {
                            tracing::warn!(
                                index,
                                "input_json delta landed on a non-tool block; \
                                 consumer event dropped"
                            );
                            Ok(None)
                        }
                        None => {
                            tracing::warn!(
                                index,
                                "input_json delta references a block index that was never \
                                 started; consumer event dropped"
                            );
                            Ok(None)
                        }
                    }
                }
                Some("thinking_delta") => {
                    let text = data.pointer("/delta/thinking").and_then(Value::as_str);
                    let text = text.filter(|text| !text.is_empty());
                    Ok(text.map(|text| ProviderEvent::ThinkingDelta {
                        text: text.to_owned(),
                    }))
                }
                Some("signature_delta") => Ok(None),
                other => Err(ProviderError::Protocol(format!(
                    "unsupported delta type {other:?}"
                ))),
            }
        }
        "content_block_stop" => Ok(None),
        "message_delta" => {
            let data: Value = parse_data(&event.data)?;
            if let Some(reason) = data.pointer("/delta/stop_reason").and_then(Value::as_str) {
                acc.stop_reason = Some(map_stop_reason(reason));
            }
            if let Some(output) = data.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                acc.usage.output_tokens = output;
            }
            Ok(None)
        }
        "message_stop" => {
            let response = build_response(acc)?;
            Ok(Some(ProviderEvent::Completed(Box::new(response))))
        }
        "error" => {
            let data: Value = parse_data(&event.data)?;
            Err(error_from_payload(&data))
        }
        other => Err(ProviderError::Protocol(format!(
            "unknown SSE event {other:?}"
        ))),
    }
}

fn build_response(acc: &mut ResponseAccumulator) -> Result<ModelResponse, ProviderError> {
    let mut content = Vec::with_capacity(acc.blocks.len());
    let mut truncated = false;
    for block in acc.blocks.drain(..) {
        match block {
            BlockBuilder::Skipped => {}
            // The API refuses a request whose history holds an empty text.
            BlockBuilder::Text(text) if text.is_empty() => {}
            BlockBuilder::Text(text) => content.push(ContentBlock::Text { text }),
            BlockBuilder::ToolUse { id, name, json } => {
                let (input, recovery) = crate::tool_input::parse_tool_input_reported(&json)
                    .map_err(ProviderError::Protocol)?;
                truncated |= recovery == crate::tool_input::Recovery::Truncated;
                if recovery != crate::tool_input::Recovery::Complete {
                    tracing::warn!(
                        tool = %name,
                        call_id = %id,
                        preview = %crate::tool_input::bounded_preview(&json),
                        "tool arguments were recovered from a malformed or truncated \
                         stream; the final tool input may be incomplete"
                    );
                }
                content.push(ContentBlock::ToolUse { id, name, input });
            }
        }
    }
    // Arguments that ended early mean the output was cut, whatever stop
    // reason the stream reported; the executor does not run a cut call.
    let stop_reason = if truncated {
        StopReason::MaxTokens
    } else {
        acc.stop_reason.unwrap_or(StopReason::EndTurn)
    };
    Ok(ModelResponse {
        content,
        stop_reason,
        usage: acc.usage,
    })
}

fn ensure_len(acc: &mut ResponseAccumulator, index: usize) {
    while acc.blocks.len() <= index {
        acc.blocks.push(BlockBuilder::Skipped);
    }
}

fn parse_data(data: &str) -> Result<Value, ProviderError> {
    serde_json::from_str(data)
        .map_err(|e| ProviderError::Protocol(format!("malformed SSE data: {e}")))
}

fn map_stop_reason(reason: &str) -> StopReason {
    match reason {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        _ => StopReason::Other,
    }
}

fn error_from_payload(data: &Value) -> ProviderError {
    let kind = data
        .pointer("/error/type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let message = data
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    match kind {
        "overloaded_error" => ProviderError::Overloaded,
        "rate_limit_error" => ProviderError::RateLimited { retry_after: None },
        "authentication_error" | "permission_error" => ProviderError::Auth(message),
        "invalid_request_error" => ProviderError::InvalidRequest(message),
        "api_error" => ProviderError::Network(format!("api_error: {message}")),
        other => ProviderError::Protocol(format!("{other}: {message}")),
    }
}

fn map_request_error(e: reqwest::Error) -> ProviderError {
    if e.is_timeout() || e.is_connect() {
        ProviderError::Network(e.to_string())
    } else {
        ProviderError::Network(format!("request failed: {e}"))
    }
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get("retry-after")?.to_str().ok()?;
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

fn error_from_status(status: u16, retry_after: Option<Duration>, body: &str) -> ProviderError {
    let detail = extract_error_detail(body);
    match status {
        // 402: the account cannot pay (expired plan, no credit). Like a bad
        // key it belongs to the account, not to the request.
        401..=403 => ProviderError::Auth(detail),
        400 | 404 | 405 | 422 => ProviderError::InvalidRequest(detail),
        429 => ProviderError::RateLimited { retry_after },
        529 => ProviderError::Overloaded,
        500..=599 => ProviderError::Network(format!("server error {status}: {detail}")),
        other => ProviderError::Protocol(format!("unexpected status {other}: {detail}")),
    }
}

fn extract_error_detail(body: &str) -> String {
    match serde_json::from_str::<Value>(body) {
        Ok(v) => {
            let message = v
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or(body);
            message.to_owned()
        }
        Err(_) => body.to_owned(),
    }
}

fn build_request_body(request: &ModelRequest) -> Value {
    // Built as an explicit map so no JSON-shape assumption can panic.
    let mut obj = serde_json::Map::new();
    obj.insert("model".into(), Value::String(request.model.clone()));
    obj.insert(
        "max_tokens".into(),
        Value::Number(request.max_output_tokens.into()),
    );
    obj.insert("stream".into(), Value::Bool(true));
    obj.insert(
        "messages".into(),
        Value::Array(to_api_messages(&request.messages)),
    );
    if let Some(system) = request.system.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("system".into(), Value::String(system.to_owned()));
    }
    // Only when the person chose it: older models know neither.
    if let Some(effort) = request.effort {
        obj.insert("output_config".into(), json!({ "effort": effort.as_str() }));
        obj.insert(
            "thinking".into(),
            json!({ "type": "adaptive", "display": "summarized" }),
        );
    }
    if let Some(temp) = request.temperature {
        obj.insert("temperature".into(), json!(temp));
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                })
            })
            .collect();
        obj.insert("tools".into(), Value::Array(tools));
    }
    Value::Object(obj)
}

/// Converts normalized messages to Anthropic API messages, merging
/// consecutive same-role messages as the protocol requires.
fn to_api_messages(messages: &[Message]) -> Vec<Value> {
    let mut api: Vec<(Role, Vec<Value>)> = Vec::new();
    for message in messages {
        if message.content.is_empty() {
            continue;
        }
        let blocks: Vec<Value> = message.content.iter().map(block_to_api).collect();
        match api.last_mut() {
            Some((role, buf)) if *role == message.role => buf.extend(blocks),
            _ => api.push((message.role, blocks)),
        }
    }
    api.into_iter()
        .map(|(role, content)| json!({ "role": role.as_str(), "content": content }))
        .collect()
}

fn block_to_api(block: &ContentBlock) -> Value {
    match block {
        ContentBlock::Text { text } => json!({ "type": "text", "text": text }),
        ContentBlock::Image { media_type, data } => {
            // Anthropic style: base64 image source block.
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": media_type,
                    "data": base64::engine::general_purpose::STANDARD.encode(data),
                },
            })
        }
        ContentBlock::ToolUse { id, name, input } => json!({
            "type": "tool_use",
            "id": api_tool_id(id),
            "name": name,
            "input": input,
        }),
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => json!({
            "type": "tool_result",
            "tool_use_id": api_tool_id(tool_use_id),
            "content": content,
            "is_error": is_error,
        }),
    }
}

/// A tool-call id in the form this API accepts (`[a-zA-Z0-9_-]+`).
///
/// History written by another provider family can reach this one after a
/// model fallback, and some OpenAI-compatible gateways issue ids such as
/// `functions.read_file:0`. Every other character becomes `_`, the same
/// way for a call and its result, so the pair still matches. Ids issued
/// by this API pass through unchanged.
fn api_tool_id(id: &str) -> std::borrow::Cow<'_, str> {
    let accepted = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if !id.is_empty() && id.chars().all(accepted) {
        return std::borrow::Cow::Borrowed(id);
    }
    if id.is_empty() {
        return std::borrow::Cow::Borrowed("call_unnamed");
    }
    std::borrow::Cow::Owned(
        id.chars()
            .map(|c| if accepted(c) { c } else { '_' })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseDecoder;

    /// Feeds raw SSE frames through the decoder and event handler, returning
    /// every emitted event and error.
    fn feed_frames(
        frames: &str,
    ) -> (
        Vec<Result<ProviderEvent, ProviderError>>,
        Vec<ProviderError>,
    ) {
        let mut decoder = SseDecoder::new();
        let mut acc = ResponseAccumulator::default();
        let mut events = Vec::new();
        let mut errors = Vec::new();
        match decoder.push(frames.as_bytes()) {
            Ok(complete) => {
                for event in complete {
                    match handle_sse_event(&mut acc, &event) {
                        Ok(Some(ev)) => events.push(Ok(ev)),
                        Ok(None) => {}
                        Err(e) => errors.push(e),
                    }
                }
            }
            Err(e) => errors.push(ProviderError::Protocol(format!("malformed SSE data: {e}"))),
        }
        (events, errors)
    }

    #[test]
    fn assembles_tool_use_from_frames() {
        let frames = "event: message_start\n\
                      data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12}}}\n\n\
                      event: content_block_start\n\
                      data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"x.txt\\\"}\"}}\n\n\
                      event: content_block_stop\n\
                      data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
                      event: message_delta\n\
                      data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":7}}\n\n\
                      event: message_stop\n\
                      data: {\"type\":\"message_stop\"}\n\n";

        let (events, errors) = feed_frames(frames);
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");

        let completed = events
            .into_iter()
            .filter_map(|item| item.ok())
            .find_map(|ev| match ev {
                ProviderEvent::Completed(resp) => Some(resp),
                _ => None,
            })
            .expect("completed event");

        assert_eq!(completed.stop_reason, StopReason::ToolUse);
        assert_eq!(completed.usage.input_tokens, 12);
        assert_eq!(completed.usage.output_tokens, 7);
        let uses = completed.tool_uses();
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].0, "toolu_1");
        assert_eq!(uses[0].1, "read_file");
        assert_eq!(uses[0].2, serde_json::json!({"path": "x.txt"}));
    }

    #[test]
    fn truncated_tool_arguments_report_max_tokens() {
        // The arguments end mid-string even though the stream reported
        // `tool_use`: the response must say it was cut so the executor
        // does not run the call.
        let frames = "event: content_block_start\n\
                      data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"write_file\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a.txt\\\",\\\"content\\\":\\\"half\"}}\n\n\
                      event: message_delta\n\
                      data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n\
                      event: message_stop\n\
                      data: {\"type\":\"message_stop\"}\n\n";

        let (events, errors) = feed_frames(frames);
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        let completed = events
            .into_iter()
            .filter_map(|item| item.ok())
            .find_map(|ev| match ev {
                ProviderEvent::Completed(resp) => Some(resp),
                _ => None,
            })
            .expect("completed event");
        assert_eq!(completed.stop_reason, StopReason::MaxTokens);
    }

    #[test]
    fn assembles_text_with_usage() {
        let frames = "event: message_start\n\
                      data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3}}}\n\n\
                      event: content_block_start\n\
                      data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n\
                      event: content_block_stop\n\
                      data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
                      event: message_delta\n\
                      data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n\
                      event: message_stop\n\
                      data: {\"type\":\"message_stop\"}\n\n";

        let (events, errors) = feed_frames(frames);
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");

        let deltas: Vec<String> = events
            .iter()
            .filter_map(|item| match item {
                Ok(ProviderEvent::TextDelta { text }) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas.join(""), "Hello");

        let completed = events
            .into_iter()
            .filter_map(|item| item.ok())
            .find_map(|ev| match ev {
                ProviderEvent::Completed(resp) => Some(resp),
                _ => None,
            })
            .expect("completed event");
        assert_eq!(completed.stop_reason, StopReason::EndTurn);
        assert_eq!(completed.text(), "Hello");
    }

    #[test]
    fn maps_error_events() {
        let frames = "event: error\n\
                      data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        let (events, errors) = feed_frames(frames);
        assert!(events.is_empty());
        assert!(matches!(errors.first(), Some(ProviderError::Overloaded)));
    }

    #[test]
    fn thinking_block_start_ignores_and_stream_continues() {
        // Regression: thinking blocks hard-failed the whole stream even
        // though the API emits them on ordinary successful responses.
        let frames = "event: message_start\n\
                      data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n\
                      event: content_block_start\n\
                      data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"reasoning...\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n\
                      event: content_block_start\n\
                      data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n\
                      event: content_block_stop\n\
                      data: {\"type\":\"content_block_stop\",\"index\":1}\n\n\
                      event: message_delta\n\
                      data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n\
                      event: message_stop\n\
                      data: {\"type\":\"message_stop\"}\n\n";

        let (events, errors) = feed_frames(frames);
        assert!(
            errors.is_empty(),
            "stream must survive thinking blocks: {errors:?}"
        );
        assert!(
            matches!(&events[0], Ok(ProviderEvent::ThinkingDelta { text }) if text == "reasoning...")
        );

        let completed = events
            .into_iter()
            .filter_map(|item| item.ok())
            .find_map(|ev| match ev {
                ProviderEvent::Completed(resp) => Some(resp),
                _ => None,
            })
            .expect("completed event");
        assert_eq!(completed.text(), "Hello");
        // The skipped block used to leave an empty text block in front, and
        // the API refuses a history that holds one.
        assert_eq!(completed.content.len(), 1);
    }

    #[test]
    fn delta_on_mismatched_or_unknown_block_drops_consumer_event() {
        // Regression: text/input_json deltas landing on the wrong block
        // kind (or a never-started index) were dropped from the
        // accumulator but still emitted to the consumer — the two
        // silently diverged. The consumer event must be dropped too,
        // and the stream must keep going.
        let frames = "event: content_block_start\n\
                      data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
                      event: content_block_start\n\
                      data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"leak\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":9,\"delta\":{\"type\":\"text_delta\",\"text\":\"ghost\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":9,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\": \\\"x\\\"}\"}}\n\n\
                      event: message_delta\n\
                      data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n\
                      event: message_stop\n\
                      data: {\"type\":\"message_stop\"}\n\n";

        let (events, errors) = feed_frames(frames);
        assert!(
            errors.is_empty(),
            "mismatched deltas must not fail the stream: {errors:?}"
        );

        let committed: Vec<ProviderEvent> =
            events.into_iter().filter_map(|item| item.ok()).collect();
        // Only the internally consistent events survive.
        assert!(
            committed.iter().all(|ev| match ev {
                ProviderEvent::TextDelta { text } => text != "leak" && text != "ghost",
                ProviderEvent::ToolUseInputDelta { index, delta } => *index == 1 && delta != "{}",
                _ => true,
            }),
            "mismatched/beyond-end deltas must not reach consumers: {committed:?}"
        );

        let completed = committed
            .into_iter()
            .find_map(|ev| match ev {
                ProviderEvent::Completed(resp) => Some(resp),
                _ => None,
            })
            .expect("completed event");
        let uses = completed.tool_uses();
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].2, serde_json::json!({"path": "x"}));
    }

    #[test]
    fn malformed_tool_args_on_valid_stream_fail_as_protocol_error() {
        // The stream is protocol-valid; the assembled arguments are not
        // JSON: build_response must surface the typed protocol error.
        let frames = "event: content_block_start\n\
                      data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\"}}\n\n\
                      event: content_block_delta\n\
                      data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"not json at all\"}}\n\n\
                      event: message_stop\n\
                      data: {\"type\":\"message_stop\"}\n\n";

        let (events, errors) = feed_frames(frames);
        assert!(
            !events
                .iter()
                .any(|item| matches!(item, Ok(ProviderEvent::Completed(_))))
        );
        match errors.first() {
            Some(ProviderError::Protocol(message)) => {
                assert!(
                    message.starts_with("malformed tool input JSON"),
                    "{message}"
                );
            }
            other => panic!("expected a typed protocol error, got: {other:?}"),
        }
    }

    #[test]
    fn merges_consecutive_same_role_messages() {
        let messages = vec![
            Message::user_text("first"),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: "r".into(),
                is_error: false,
            }]),
        ];
        // user + user(tool results) -> single API message with 2 blocks.
        let api = to_api_messages(&messages);
        assert_eq!(api.len(), 1);
        assert_eq!(api[0]["role"], "user");
        assert_eq!(api[0]["content"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn history_from_another_provider_family_keeps_tool_calls_paired() {
        // Ids as an OpenAI-compatible gateway issues them; the second one
        // is outside what this API accepts.
        let foreign = ["call_Ab12", "functions.read_file:0"];
        let messages = vec![
            Message::user_text("read both"),
            Message::assistant(
                foreign
                    .iter()
                    .map(|id| ContentBlock::ToolUse {
                        id: (*id).into(),
                        name: "read_file".into(),
                        input: serde_json::json!({"path": "a"}),
                    })
                    .collect(),
            ),
            Message::tool_results(
                foreign
                    .iter()
                    .map(|id| ContentBlock::ToolResult {
                        tool_use_id: (*id).into(),
                        content: "r".into(),
                        is_error: false,
                    })
                    .collect(),
            ),
        ];
        let api = to_api_messages(&messages);
        assert_eq!(api.len(), 3);
        let calls = api[1]["content"].as_array().expect("tool calls");
        let results = api[2]["content"].as_array().expect("tool results");
        assert_eq!((calls.len(), results.len()), (2, 2));
        for (call, result) in calls.iter().zip(results) {
            let call = call["id"].as_str().expect("call id");
            let result = result["tool_use_id"].as_str().expect("result id");
            assert_eq!(call, result, "a call and its result share one id");
            assert!(
                call.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "{call:?} is in the accepted form"
            );
        }
        assert_eq!(api[1]["content"][0]["id"], "call_Ab12", "valid ids pass");
        assert_eq!(api[1]["content"][1]["id"], "functions_read_file_0");
        assert_eq!(
            api_tool_id("toolu_01A09q90qw90lq917835lq9"),
            "toolu_01A09q90qw90lq917835lq9"
        );
    }

    #[test]
    fn a_payment_failure_is_an_account_error() {
        assert!(matches!(
            error_from_status(402, None, "Payment Required"),
            ProviderError::Auth(_)
        ));
    }

    #[test]
    fn request_body_includes_tools_and_system() {
        let request = ModelRequest {
            model: "claude-sonnet-4-5".into(),
            system: Some("sys".into()),
            messages: vec![Message::user_text("hi")],
            tools: vec![agentos_core::model::ToolDefinition {
                name: "t".into(),
                description: "d".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }],
            max_output_tokens: 99,
            temperature: Some(0.5),
            effort: Some(agentos_core::model::Effort::Low),
        };
        let body = build_request_body(&request);
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["max_tokens"], 99);
        assert_eq!(body["system"], "sys");
        assert_eq!(body["temperature"], 0.5);
        assert_eq!(body["output_config"]["effort"], "low");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["stream"], true);
        assert_eq!(body["tools"][0]["name"], "t");
        assert_eq!(body["messages"][0]["role"], "user");
    }
}
