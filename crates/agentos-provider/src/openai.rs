//! OpenAI-compatible Chat Completions provider (also covers Ollama and
//! compatible gateways that expose `/chat/completions`).

use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;
use serde_json::{Value, json};

use crate::idle;
use crate::sse;

use agentos_core::ids::ToolCallId;
use agentos_core::message::{ContentBlock, Message, Role};
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, StopReason, Usage};
use agentos_core::provider::{Capabilities, ModelStream, Provider, ProviderError};
use base64::Engine as _;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const COMPLETIONS_PATH: &str = "/chat/completions";

/// Configuration for [`OpenAiProvider`].
///
/// One configuration describes one *registered provider instance*
/// (`name`): the first-party `openai` type or any OpenAI-compatible
/// chat-completions gateway (OpenRouter, Ollama, vLLM, LiteLLM, ...).
/// Transport is shared; capabilities differ by `base_url` and may be
/// overridden per instance.
#[derive(Debug, Clone)]
pub struct OpenAiConfig {
    /// Registered-instance name used in `<name>/<model>` model specs.
    pub name: String,
    /// Bearer token; empty disables the `Authorization` header (local
    /// servers such as Ollama).
    pub api_key: String,
    /// API root; must expose `POST {base}/chat/completions`.
    pub base_url: String,
    pub connect_timeout: Duration,
    /// Maximum wait between stream chunks; a provider that stops sending
    /// bytes ends the run with a `Network` error instead of hanging.
    /// Zero disables the deadline (equivalent to the previous behavior).
    pub stream_idle_timeout: Duration,
    /// Operator-declared capability overrides; `None` derives a set from
    /// `base_url` (verified for the first-party endpoint, conservative
    /// assumptions elsewhere).
    pub capabilities: Option<Capabilities>,
    /// Extra HTTP headers attached to every request (chat completions
    /// and model discovery). Gateways such as OpenCode Go require a
    /// routing/session header (`x-opencode-session`).
    pub extra_headers: Vec<(String, String)>,
}

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            name: "openai".to_owned(),
            api_key: String::new(),
            base_url: DEFAULT_BASE_URL.to_owned(),
            connect_timeout: Duration::from_secs(10),
            stream_idle_timeout: Duration::from_secs(600),
            capabilities: None,
            extra_headers: Vec::new(),
        }
    }
}

fn derive_capabilities(config: &OpenAiConfig) -> Capabilities {
    let derived = if config
        .base_url
        .trim_end_matches('/')
        .ends_with("api.openai.com/v1")
    {
        Capabilities::verified_protocol_defaults()
    } else {
        Capabilities::compatible_gateway_assumptions()
    };
    config.capabilities.unwrap_or(derived)
}

/// An adapter dialect of the OpenAI Chat Completions wire, streaming.
pub struct OpenAiProvider {
    client: reqwest::Client,
    config: OpenAiConfig,
    capabilities: Capabilities,
}

impl OpenAiProvider {
    pub fn new(config: OpenAiConfig) -> Result<Self, ProviderError> {
        let capabilities = derive_capabilities(&config);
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
}

fn model_listing_error(status: u16) -> ProviderError {
    if status == reqwest::StatusCode::NOT_FOUND.as_u16() {
        ProviderError::Protocol(
            "endpoint does not expose a model inventory (/models returned 404); \
             consult the provider documentation and reference models explicitly"
                .into(),
        )
    } else if matches!(status, 401 | 403) {
        ProviderError::Auth(format!("listing the models gave status {status}"))
    } else {
        ProviderError::Protocol(format!(
            "model inventory request failed with status {status}"
        ))
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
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

    async fn list_models(&self) -> Result<Vec<String>, ProviderError> {
        let url = format!("{}/models", self.config.base_url.trim_end_matches('/'));
        let mut call = self.client.get(&url);
        if !self.config.api_key.is_empty() {
            call = call.bearer_auth(&self.config.api_key);
        }
        for (name, value) in &self.config.extra_headers {
            call = call.header(name, value);
        }
        let response = call.send().await.map_err(map_request_error)?;
        let status = response.status().as_u16();
        if status >= 400 {
            return Err(model_listing_error(status));
        }
        let payload: Value = response.json().await.map_err(map_request_error)?;
        payload
            .get("data")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(Value::as_str))
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .ok_or_else(|| {
                ProviderError::Protocol("model inventory response missing data[].id".into())
            })
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let body = build_request_body(&request);
        let url = format!(
            "{}{}",
            self.config.base_url.trim_end_matches('/'),
            COMPLETIONS_PATH
        );

        let mut call = self.client.post(&url).json(&body);
        if !self.config.api_key.is_empty() {
            call = call.bearer_auth(&self.config.api_key);
        }
        for (name, value) in &self.config.extra_headers {
            call = call.header(name, value);
        }
        let response = idle::send_within(self.config.stream_idle_timeout, async {
            call.send().await.map_err(map_request_error)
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
            bytes: idle::ByteStream::new(byte_stream, self.config.stream_idle_timeout),
            decoder: sse::SseDecoder::new(),
            pending: VecDeque::new(),
            ready: VecDeque::new(),
            acc: ResponseAccumulator::default(),
            saw_completed: false,
            done: false,
        };
        let stream = futures::stream::unfold(state, unfold_loop);
        Ok(Box::pin(stream))
    }
}

/// Human-readable cause for a failed stream read: transport error or an
/// idle window the provider never refreshed.
fn stream_fail_text(e: idle::ByteFail) -> String {
    match e {
        idle::ByteFail::Read(e) => format!("stream read failed: {e}"),
        idle::ByteFail::Idle(window) => {
            format!("stream idle for {window:?}; the provider stopped sending data")
        }
    }
}

/// Event pump for the stream: read SSE blocks, map them to provider events;
/// the terminal event is a fully assembled `Completed` after `[DONE]`.
async fn unfold_loop(
    mut st: StreamState,
) -> Option<(Result<ProviderEvent, ProviderError>, StreamState)> {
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
                        Err(ProviderError::Protocol(format!("bad SSE data: {e}"))),
                        st,
                    ));
                }
            },
            Some(Err(e)) => {
                st.done = true;
                return Some((Err(ProviderError::Network(stream_fail_text(e))), st));
            }
            None => {
                // `[DONE]` controls termination; reaching the end without it
                // only closes after the accumulator supplied a completion.
                match st.decoder.finish() {
                    Ok(events) => st.pending.extend(events),
                    Err(e) => {
                        st.done = true;
                        return Some((
                            Err(ProviderError::Protocol(format!("bad SSE data: {e}"))),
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
                if st.acc.finish_reason.is_some() {
                    let response = match st.acc.build_response() {
                        Ok(response) => response,
                        Err(e) => {
                            st.done = true;
                            return Some((Err(e), st));
                        }
                    };
                    st.done = true;
                    st.saw_completed = true;
                    return Some((Ok(ProviderEvent::Completed(Box::new(response))), st));
                }
                st.done = true;
                return Some((
                    Err(ProviderError::Protocol(
                        "stream ended before completion".into(),
                    )),
                    st,
                ));
            }
        }
    }
}

#[derive(Debug, Default)]
struct ResponseAccumulator {
    blocks: Vec<BlockBuilder>,
    usage: Usage,
    finish_reason: Option<StopReason>,
    indices_chat: std::collections::HashMap<usize, usize>,
    /// Slots whose call id is the fabricated `call_{index}` fallback
    /// (the opening entry carried no id); a real id may still arrive on
    /// a later entry and replace them.
    fallback_ids: std::collections::HashSet<usize>,
}

#[derive(Debug)]
enum BlockBuilder {
    Text(String),
    ToolUse {
        id: ToolCallId,
        name: String,
        json: String,
    },
}

struct StreamState {
    bytes: idle::ByteStream,
    decoder: sse::SseDecoder,
    pending: VecDeque<sse::SseEvent>,
    /// Provider events decoded but not yet handed to the stream; one
    /// SSE chunk can carry several tool-call entries, so an event
    /// mapping may produce many events at once.
    ready: VecDeque<ProviderEvent>,
    acc: ResponseAccumulator,
    saw_completed: bool,
    done: bool,
}

impl StreamState {
    fn pop_event(&mut self) -> Option<Result<ProviderEvent, ProviderError>> {
        if let Some(ev) = self.ready.pop_front() {
            self.saw_completed = matches!(ev, ProviderEvent::Completed(_));
            return Some(Ok(ev));
        }
        while let Some(event) = self.pending.pop_front() {
            match handle_event(&mut self.acc, &event) {
                Ok(mut events) => {
                    if let Some(first) = events.pop_front() {
                        self.ready.extend(events);
                        self.saw_completed = matches!(first, ProviderEvent::Completed(_));
                        return Some(Ok(first));
                    }
                }
                Err(e) => return Some(Err(e)),
            }
        }
        None
    }
}

fn handle_event(
    acc: &mut ResponseAccumulator,
    event: &sse::SseEvent,
) -> Result<VecDeque<ProviderEvent>, ProviderError> {
    let data = event.data.trim();
    if data == "[DONE]" {
        // Nothing remains: the stream assembly finishes here.
        let response = acc.build_response()?;
        return Ok(VecDeque::from([ProviderEvent::Completed(Box::new(
            response,
        ))]));
    }
    if data.is_empty() {
        // An empty payload carries nothing decodable (some gateways end
        // a block with a bare `data:` line). Skip instead of failing.
        return Ok(VecDeque::new());
    }
    let value: Value = serde_json::from_str(data)
        .map_err(|e| ProviderError::Protocol(format!("bad SSE data: {e}")))?;

    if let Some(usage) = value.get("usage") {
        acc.usage.input_tokens = usage
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(acc.usage.input_tokens);
        acc.usage.output_tokens = usage
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(acc.usage.output_tokens);
        acc.usage.cached_input_tokens = usage
            .pointer("/prompt_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(acc.usage.cached_input_tokens);
    }
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        return Err(
            error_kind(&value).map_or(ProviderError::Protocol(message.clone()), |kind| {
                kind(message)
            }),
        );
    }

    let choice = value.pointer("/choices/0").cloned().unwrap_or(Value::Null);
    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
        acc.finish_reason = Some(map_finish_reason(reason));
    }
    let delta = choice.get("delta").cloned().unwrap_or(Value::Null);

    // A single delta may carry BOTH `content` and `tool_calls` (and
    // tool_calls entries); every piece must produce its event. An early
    // return in the text branch used to drop the whole tool_calls array
    // of such events.
    let mut events = VecDeque::new();

    // Two names are in use for it; it comes before the text it leads to.
    let thinking = ["reasoning_content", "reasoning"]
        .iter()
        .find_map(|name| delta.get(*name).and_then(Value::as_str));
    if let Some(text) = thinking.filter(|text| !text.is_empty()) {
        events.push_back(ProviderEvent::ThinkingDelta {
            text: text.to_owned(),
        });
    }

    if let Some(text) = delta.get("content").and_then(Value::as_str) {
        if !text.is_empty() {
            if !matches!(acc.blocks.last(), Some(BlockBuilder::Text(_))) {
                acc.blocks.push(BlockBuilder::Text(String::new()));
            }
            if let Some(BlockBuilder::Text(buffer)) = acc.blocks.last_mut() {
                buffer.push_str(text);
            }
            events.push_back(ProviderEvent::TextDelta {
                text: text.to_owned(),
            });
        }
    }

    if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
        // One chunk can carry several tool-call entries (parallel
        // calls, or args for an already-opened call). Every entry must
        // produce its event; dropping later entries here corrupted
        // argument assembly (empty-name calls, fragment garbage).
        let single_entry_in_frame = tool_calls.len() == 1;
        for call in tool_calls {
            let index = match call.get("index").and_then(Value::as_u64) {
                Some(index) => index as usize,
                None => {
                    // An entry that opens a new call (it carries its id
                    // or function name) and is alone in the chunk owns
                    // the next free provider index; defaulting it to 0
                    // collapsed unindexed opening calls into slot 0.
                    // Anything else keeps the wire default of 0 — with
                    // a diagnostic so the ambiguity is visible.
                    let opens_new_call = has_own_call_identity(call);
                    if single_entry_in_frame && opens_new_call {
                        next_provider_index(acc)
                    } else {
                        tracing::debug!("stream: tool call entry missing `index`; defaulting to 0");
                        0
                    }
                }
            };
            let slot = match acc.indices_chat.get(&index) {
                Some(&slot) => slot,
                None => {
                    // New tool call: open a block and emit its start.
                    let provided_id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(|s| s.to_owned());
                    let fallback = provided_id.is_none();
                    let id = provided_id.unwrap_or_else(|| format!("call_{index}"));
                    let name = call
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    acc.blocks.push(BlockBuilder::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        json: String::new(),
                    });
                    let slot = acc.blocks.len() - 1;
                    if fallback {
                        acc.fallback_ids.insert(slot);
                    }
                    acc.indices_chat.insert(index, slot);
                    tracing::debug!(
                        tool = %name,
                        call_id = %id,
                        index,
                        "stream: tool call opened"
                    );
                    events.push_back(ProviderEvent::ToolUseStarted {
                        index: slot,
                        id,
                        name,
                    });
                    // The opening entry may already carry fragments of
                    // its arguments (complete calls arrive unsplit on
                    // some gateways); dropping them lost whole inputs.
                    let arguments = call
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !arguments.is_empty() {
                        if let Some(BlockBuilder::ToolUse { json, name, .. }) =
                            acc.blocks.get_mut(slot)
                        {
                            json.push_str(arguments);
                            tracing::debug!(tool = %name, "stream: tool call args in opening entry");
                        }
                        events.push_back(ProviderEvent::ToolUseInputDelta {
                            index: slot,
                            delta: arguments.to_owned(),
                        });
                    }
                    continue;
                }
            };
            // Some gateways open a call without an id and send the real
            // one on a later entry. The fallback `call_{index}` id was
            // already emitted in ToolUseStarted (acceptable), but the
            // FINAL tool use must carry the provider's real id.
            let late_id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(ToOwned::to_owned);
            if let Some(late_id) = late_id {
                if acc.fallback_ids.remove(&slot) {
                    if let Some(BlockBuilder::ToolUse { id, .. }) = acc.blocks.get_mut(slot) {
                        tracing::debug!(
                            call_slot = slot,
                            from = %id,
                            to = %late_id,
                            "stream: late provider id replaced fallback call id"
                        );
                        *id = late_id;
                    }
                }
            }
            let arguments = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !arguments.is_empty() {
                if let Some(BlockBuilder::ToolUse { json, .. }) = acc.blocks.get_mut(slot) {
                    json.push_str(arguments);
                }
                events.push_back(ProviderEvent::ToolUseInputDelta {
                    index: slot,
                    delta: arguments.to_owned(),
                });
            }
        }
    }
    Ok(events)
}

/// Whether a tool-call entry identifies its own call (real id or named
/// function) rather than being a bare argument fragment for an open one.
fn has_own_call_identity(call: &Value) -> bool {
    let id = call.get("id").and_then(Value::as_str);
    let name = call.pointer("/function/name").and_then(Value::as_str);
    id.is_some_and(|id| !id.trim().is_empty()) || name.is_some_and(|name| !name.trim().is_empty())
}

/// The next free provider index: `max(index)+1`, or 0 when none opened yet.
fn next_provider_index(acc: &ResponseAccumulator) -> usize {
    acc.indices_chat
        .keys()
        .copied()
        .max()
        .map_or(0, |max| max + 1)
}

impl ResponseAccumulator {
    fn build_response(&mut self) -> Result<ModelResponse, ProviderError> {
        let mut content = Vec::with_capacity(self.blocks.len());
        let mut truncated = false;
        for block in self.blocks.drain(..) {
            match block {
                BlockBuilder::Text(text) => content.push(ContentBlock::Text { text }),
                BlockBuilder::ToolUse { id, name, json } => {
                    let (input, recovery) =
                        match crate::tool_input::parse_tool_input_reported(&json) {
                            Ok(reported) => reported,
                            Err(e) => {
                                tracing::debug!(
                                    tool = %name,
                                    call_id = %id,
                                    raw_len = json.len(),
                                    raw = %json,
                                    "tool input assembly failed"
                                );
                                return Err(ProviderError::Protocol(e));
                            }
                        };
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
        // Arguments that ended early mean the output was cut, whatever
        // finish reason the stream reported; the executor does not run a
        // cut call.
        let stop_reason = if truncated {
            StopReason::MaxTokens
        } else {
            self.finish_reason.unwrap_or(StopReason::EndTurn)
        };
        Ok(ModelResponse {
            content,
            stop_reason,
            usage: self.usage,
        })
    }
}

fn map_finish_reason(reason: &str) -> StopReason {
    match reason {
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "stop" => StopReason::EndTurn,
        "length" => StopReason::MaxTokens,
        _ => StopReason::Other,
    }
}

fn error_kind(value: &Value) -> Option<fn(String) -> ProviderError> {
    match value.pointer("/error/type").and_then(Value::as_str) {
        Some("rate_limit_error") => Some(|_m| ProviderError::RateLimited { retry_after: None }),
        Some("authentication_error") | Some("permission_error") => Some(ProviderError::Auth),
        Some("invalid_request_error") => Some(ProviderError::InvalidRequest),
        Some("api_error") => Some(|m| ProviderError::Network(format!("api_error: {m}"))),
        _ => None,
    }
}

fn map_request_error(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() || error.is_connect() {
        ProviderError::Network(error.to_string())
    } else {
        ProviderError::Network(format!("request failed: {error}"))
    }
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get("retry-after")?.to_str().ok()?;
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

fn error_from_status(status: u16, retry_after: Option<Duration>, body: &str) -> ProviderError {
    let detail = match serde_json::from_str::<Value>(body) {
        Ok(value) => value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or(body)
            .to_owned(),
        Err(_) => body.to_owned(),
    };
    match status {
        // 402: the account cannot pay (expired plan, no credit). Like a bad
        // key it belongs to the account, not to the request.
        401..=403 => ProviderError::Auth(detail),
        400 | 404 | 405 | 422 => ProviderError::InvalidRequest(detail),
        429 => ProviderError::RateLimited { retry_after },
        500..=599 => ProviderError::Network(format!("server error {status}: {detail}")),
        other => ProviderError::Protocol(format!("unexpected status {other}: {detail}")),
    }
}

fn build_request_body(request: &ModelRequest) -> Value {
    // Built as an explicit map (no JSON-shape assumptions that could panic).
    let mut obj = serde_json::Map::new();
    obj.insert("model".into(), Value::String(request.model.clone()));
    if let Some(tokens) = request.max_output_tokens.checked_add(0) {
        obj.insert("max_tokens".into(), json!(tokens));
    }
    obj.insert("stream".into(), Value::Bool(true));
    if let Some(effort) = request.effort {
        obj.insert("reasoning_effort".into(), json!(effort.as_str()));
    }
    let mut messages: Vec<Value> = Vec::with_capacity(request.messages.len() + 1);
    if let Some(system) = request.system.as_deref().filter(|s| !s.is_empty()) {
        messages.push(json!({"role": "system", "content": system}));
    }
    for message in &request.messages {
        messages.extend(message_to_api(message));
    }
    obj.insert("messages".into(), Value::Array(messages));
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    },
                })
            })
            .collect();
        obj.insert("tools".into(), Value::Array(tools));
        obj.insert("tool_choice".into(), json!("auto"));
    }
    if let Some(temp) = request.temperature {
        obj.insert("temperature".into(), json!(temp));
    }
    Value::Object(obj)
}

/// One normalized message mapped to zero or more OpenAI messages
/// (assistant text and tool_calls, and tool results, and plain text).
fn message_to_api(message: &Message) -> Vec<Value> {
    match message.role {
        Role::User => {
            let mut out = Vec::new();
            for block in &message.content {
                match block {
                    ContentBlock::Text { text } => {
                        out.push(json!({"role": "user", "content": text}));
                    }
                    ContentBlock::Image { media_type, data } => {
                        let encoded = base64::engine::general_purpose::STANDARD.encode(data);
                        out.push(json!({
                            "role": "user",
                            "content": [
                                {"type": "image_url", "image_url": {
                                    "url": format!("data:{media_type};base64,{encoded}"),
                                }},
                            ],
                        }));
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => {
                        let mut entry = json!({
                            "role": "tool",
                            "tool_call_id": tool_use_id,
                            "content": content,
                        });
                        if *is_error {
                            entry["content"] = json!(format!("error: {content}"));
                        }
                        out.push(entry);
                    }
                    ContentBlock::ToolUse { .. } => {}
                }
            }
            if out.is_empty() {
                out.push(json!({"role": "user", "content": ""}));
            }
            out
        }
        Role::Assistant => {
            let mut text = String::new();
            let mut tool_calls: Vec<Value> = Vec::new();
            for block in &message.content {
                match block {
                    ContentBlock::Text { text: part } => {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(part);
                    }
                    ContentBlock::ToolUse { id, name, input } => tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": input.to_string() },
                    })),
                    ContentBlock::Image { .. } => {} // assistant arms carry no images
                    ContentBlock::ToolResult { .. } => {}
                }
            }
            let mut entry = serde_json::Map::new();
            entry.insert("role".into(), json!("assistant"));
            if !text.is_empty() {
                entry.insert("content".into(), json!(text));
            } else {
                entry.insert("content".into(), Value::Null);
            }
            if !tool_calls.is_empty() {
                entry.insert("tool_calls".into(), Value::Array(tool_calls));
            }
            vec![Value::Object(entry)]
        }
    }
}

/// Test helpers: drive frame processing without HTTP (integration tests
/// only; not part of the public API surface).
#[doc(hidden)]
pub mod frame_helpers_for_tests {
    use super::*;

    pub struct WrapInfallible;
    /// Feeds raw SSE frames to the accumulator, returning all mapped
    /// events and errors (test-only, mirrors the anthropic module).
    pub fn feed_frames(
        frames: &str,
    ) -> (
        Vec<Result<ProviderEvent, ProviderError>>,
        Vec<ProviderError>,
    ) {
        let mut decoder = sse::SseDecoder::new();
        let mut acc = ResponseAccumulator::default();
        let mut results = Vec::new();
        let mut errors = Vec::new();
        match decoder.push(frames.as_bytes()) {
            Ok(events) => {
                for event in events {
                    match handle_event(&mut acc, &event) {
                        Ok(events) => {
                            results.extend(events.into_iter().map(Ok));
                        }
                        Err(e) => errors.push(e),
                    }
                }
            }
            Err(e) => errors.push(ProviderError::Protocol(format!("bad SSE data: {e}"))),
        }
        (results, errors)
    }

    pub fn build_request_body(request: &ModelRequest) -> Value {
        super::build_request_body(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds an SSE frame split at byte offset `split` through a fresh
    /// decoder + accumulator, returning mapped events and errors. A
    /// split inside a multi-byte char exercises raw-byte chunk
    /// boundaries the transport provides.
    fn feed_chunks(frame: &str, split: usize) -> (Vec<ProviderEvent>, Vec<ProviderError>) {
        let bytes = frame.as_bytes();
        let mut decoder = sse::SseDecoder::new();
        let mut acc = ResponseAccumulator::default();
        let mut events = Vec::new();
        let mut errors = Vec::new();
        for chunk in [&bytes[..split], &bytes[split..]] {
            match decoder.push(chunk) {
                Ok(complete) => {
                    for event in complete {
                        match handle_event(&mut acc, &event) {
                            Ok(mapped) => events.extend(mapped),
                            Err(e) => errors.push(e),
                        }
                    }
                }
                Err(e) => errors.push(ProviderError::Protocol(format!("bad SSE data: {e}"))),
            }
        }
        (events, errors)
    }

    #[test]
    fn multibyte_event_split_inside_a_utf8_char_decodes() {
        // Regression guard at the wire boundary: SSE chunks are byte
        // oriented and a provider may split one inside a multibyte
        // character; nothing may truncate or replace that character.
        let frame = "data: {\"choices\":[{\"delta\":{\"content\":\"日本語ファイル\"}}]}\n\n";
        let first_multibyte = frame
            .char_indices()
            .find(|(_, ch)| ch.len_utf8() > 1)
            .expect("a multibyte char exists");
        let split = first_multibyte.0 + 1; // inside the multibyte char
        let (events, errors) = feed_chunks(frame, split);
        assert!(errors.is_empty(), "{errors:?}");
        match events.first() {
            Some(ProviderEvent::TextDelta { text }) => {
                assert_eq!(text, "日本語ファイル");
            }
            other => panic!("expected an intact text delta, got: {other:?}"),
        }
    }

    #[test]
    fn unicode_tool_arguments_split_inside_a_unicode_escape() {
        // The assembled arguments must survive an argument-fragment
        // boundary that cuts a `\uXXXX` escape in half.
        let frames = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_u","function":{"name":"read_file","arguments":"{\"path\": \"\\u65"}}]}}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"e5\\u672c\\u8a9e.md\"}"}}]}}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;
        let (results, errors) = frame_helpers_for_tests::feed_frames(frames);
        assert!(errors.is_empty(), "{errors:?}");
        let completed = results
            .into_iter()
            .filter_map(|item| item.ok())
            .find_map(|event| match event {
                ProviderEvent::Completed(response) => Some(*response),
                _ => None,
            })
            .expect("completed event");
        let uses = completed.tool_uses();
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].2, json!({"path": "日本語.md"}));
    }
}
