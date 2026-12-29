//! A local MCP server that offers one run's tools to an agent program.
//!
//! Some models are only reachable through a program that runs its own tool
//! loop. The bridge lets such a program act as a plain model: it lists the
//! tools of the model request and accepts calls, but runs nothing. Each call
//! is held open until the runtime, which decides about permissions and runs
//! the tool, hands over the result with [`McpBridge::answer`].
//!
//! The bridge knows nothing about a particular program. It listens on
//! 127.0.0.1 and answers only requests that carry its random token.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use tokio::sync::Notify;

use agentos_core::ids::ToolCallId;
use agentos_core::model::ToolDefinition;

/// Largest request body: tool arguments can hold whole files.
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// What differs between agent programs.
#[derive(Debug, Clone, Default)]
pub struct BridgeOptions {
    /// `_meta` added to every listed tool.
    pub tool_meta: Option<Value>,
    /// Key in a call's `_meta` that holds the model's tool call id. A call
    /// without it is matched by tool name and arguments, in order.
    pub call_id_key: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct Answer {
    content: String,
    is_error: bool,
}

#[derive(Debug, Clone)]
struct Expected {
    id: ToolCallId,
    name: String,
    input: Value,
}

#[derive(Default)]
struct Calls {
    /// Calls the model made in its last response.
    expected: Vec<Expected>,
    /// Expected calls already taken by a request that named no id.
    claimed: HashSet<ToolCallId>,
    answers: HashMap<ToolCallId, Answer>,
}

struct Shared {
    token: String,
    tools: Vec<Value>,
    call_id_key: Option<&'static str>,
    calls: Mutex<Calls>,
    changed: Notify,
}

impl Shared {
    fn calls(&self) -> std::sync::MutexGuard<'_, Calls> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits until `take` yields a value. It is tried again after every change.
    async fn wait_for<T>(&self, mut take: impl FnMut(&mut Calls) -> Option<T>) -> T {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Registered before the check, so a change between the check and
            // the await still wakes this waiter.
            changed.as_mut().enable();
            if let Some(value) = take(&mut self.calls()) {
                return value;
            }
            changed.await;
        }
    }

    async fn call(&self, params: &Value) -> Value {
        let named = self
            .call_id_key
            .and_then(|key| params.get("_meta")?.get(key)?.as_str())
            .map(ToOwned::to_owned);
        let id = match named {
            Some(id) => id,
            None => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let empty = json!({});
                let input = params.get("arguments").unwrap_or(&empty);
                self.wait_for(|calls| {
                    let id = calls
                        .expected
                        .iter()
                        .find(|call| {
                            call.name == name
                                && call.input == *input
                                && !calls.claimed.contains(&call.id)
                        })?
                        .id
                        .clone();
                    calls.claimed.insert(id.clone());
                    Some(id)
                })
                .await
            }
        };
        let answer = self.wait_for(|calls| calls.answers.remove(&id)).await;
        json!({
            "content": [{ "type": "text", "text": answer.content }],
            "isError": answer.is_error,
        })
    }
}

/// A running bridge. Dropping it stops the server.
pub struct McpBridge {
    url: String,
    shared: Arc<Shared>,
    server: tokio::task::JoinHandle<()>,
}

impl McpBridge {
    /// Starts a bridge that lists `tools`.
    pub async fn start(tools: &[ToolDefinition], options: BridgeOptions) -> std::io::Result<Self> {
        let listed = tools
            .iter()
            .map(|tool| {
                let mut entry = json!({
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": tool.input_schema,
                });
                if let Some(meta) = &options.tool_meta {
                    entry["_meta"] = meta.clone();
                }
                entry
            })
            .collect();
        let shared = Arc::new(Shared {
            // Two v4 UUIDs: 244 random bits from the operating system.
            token: format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            ),
            tools: listed,
            call_id_key: options.call_id_key,
            calls: Mutex::default(),
            changed: Notify::new(),
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let router = Router::new()
            .route("/mcp", post(handle))
            .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
            .with_state(shared.clone());
        let server = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                tracing::warn!(%error, "the local MCP bridge stopped");
            }
        });
        Ok(Self {
            url,
            shared,
            server,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// The bearer token every request must carry. A secret of this run.
    pub fn token(&self) -> &str {
        &self.shared.token
    }

    /// Announces the calls of a model response, so requests that do not name
    /// a call id can be matched.
    pub fn expect(&self, calls: Vec<(ToolCallId, String, Value)>) {
        let mut state = self.shared.calls();
        state.claimed.clear();
        state.expected = calls
            .into_iter()
            .map(|(id, name, input)| Expected { id, name, input })
            .collect();
        drop(state);
        self.shared.changed.notify_waiters();
    }

    /// Hands over the result of a call. The program may ask for it before or
    /// after this.
    pub fn answer(&self, id: &str, content: String, is_error: bool) {
        self.shared
            .calls()
            .answers
            .insert(id.to_owned(), Answer { content, is_error });
        self.shared.changed.notify_waiters();
    }
}

impl Drop for McpBridge {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn handle(State(shared): State<Arc<Shared>>, headers: HeaderMap, body: Bytes) -> Response {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("");
    if !same_secret(presented, &shared.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // A message without an id is a notification: nothing to answer.
    let Some(id) = request.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let null = Value::Null;
    let params = request.get("params").unwrap_or(&null);
    let result = match request.get("method").and_then(Value::as_str) {
        Some("initialize") => json!({
            "protocolVersion": params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "agentos", "version": env!("CARGO_PKG_VERSION") },
        }),
        Some("ping") => json!({}),
        Some("tools/list") => json!({ "tools": shared.tools }),
        Some("tools/call") => shared.call(params).await,
        _ => {
            return axum::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "method not found" },
            }))
            .into_response();
        }
    };
    axum::Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

/// Compares without stopping at the first difference, so the time it takes
/// tells nothing about the token.
fn same_secret(presented: &str, expected: &str) -> bool {
    presented.len() == expected.len()
        && presented
            .bytes()
            .zip(expected.bytes())
            .fold(0_u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: format!("does {name}"),
            input_schema: json!({ "type": "object" }),
        }
    }

    async fn rpc(
        bridge: &McpBridge,
        token: &str,
        method: &str,
        params: Value,
    ) -> reqwest::Response {
        reqwest::Client::new()
            .post(bridge.url())
            .bearer_auth(token)
            .json(&json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params }))
            .send()
            .await
            .expect("the bridge answers")
    }

    async fn text_of(response: reqwest::Response) -> String {
        let body: Value = response.json().await.expect("json");
        body["result"]["content"][0]["text"]
            .as_str()
            .expect("a text result")
            .to_owned()
    }

    // spec: claude-subscription.R-010
    #[tokio::test]
    async fn it_listens_on_loopback_and_wants_the_token_of_this_run() {
        let bridge = McpBridge::start(&[tool("a")], BridgeOptions::default())
            .await
            .unwrap();
        assert!(bridge.url().starts_with("http://127.0.0.1:"));
        for wrong in ["", "nope", &bridge.token()[1..]] {
            let response = rpc(&bridge, wrong, "tools/list", json!({})).await;
            assert_eq!(response.status(), 401, "{wrong:?}");
        }
        let listed: Value = rpc(&bridge, bridge.token(), "tools/list", json!({}))
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(listed["result"]["tools"][0]["name"], "a");

        let other = McpBridge::start(&[], BridgeOptions::default())
            .await
            .unwrap();
        assert_ne!(other.token(), bridge.token());
    }

    // spec: claude-subscription.R-008
    #[tokio::test]
    async fn each_call_gets_the_result_of_its_own_id() {
        let options = BridgeOptions {
            call_id_key: Some("test/id"),
            ..BridgeOptions::default()
        };
        let bridge = McpBridge::start(&[tool("a")], options).await.unwrap();
        let call = |id: &str| json!({ "name": "a", "arguments": {}, "_meta": { "test/id": id } });
        // The second result arrives first, and before anyone asked for it.
        bridge.answer("two", "second".into(), false);
        let (one, two, ()) = tokio::join!(
            rpc(&bridge, bridge.token(), "tools/call", call("one")),
            rpc(&bridge, bridge.token(), "tools/call", call("two")),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                bridge.answer("one", "first".into(), false);
            }
        );
        assert_eq!(text_of(one).await, "first");
        assert_eq!(text_of(two).await, "second");
    }

    // spec: claude-subscription.R-008
    #[tokio::test]
    async fn calls_without_an_id_are_matched_by_name_and_arguments_in_order() {
        let bridge = McpBridge::start(&[tool("a")], BridgeOptions::default())
            .await
            .unwrap();
        let same = json!({ "x": 1 });
        bridge.expect(vec![
            ("one".into(), "a".into(), same.clone()),
            ("two".into(), "a".into(), same.clone()),
            ("three".into(), "a".into(), json!({ "x": 3 })),
        ]);
        for id in ["one", "two", "three"] {
            bridge.answer(id, format!("result {id}"), false);
        }
        let call = |input: &Value| json!({ "name": "a", "arguments": input });
        let mut seen = Vec::new();
        for input in [&json!({ "x": 3 }), &same, &same] {
            let response = rpc(&bridge, bridge.token(), "tools/call", call(input)).await;
            seen.push(text_of(response).await);
        }
        assert_eq!(seen, ["result three", "result one", "result two"]);
    }

    // spec: claude-subscription.R-009
    #[tokio::test(start_paused = true)]
    async fn a_call_waits_as_long_as_the_person_needs() {
        let options = BridgeOptions {
            call_id_key: Some("test/id"),
            ..BridgeOptions::default()
        };
        let bridge = McpBridge::start(&[tool("a")], options).await.unwrap();
        let shared = bridge.shared.clone();
        let params = json!({ "name": "a", "_meta": { "test/id": "one" } });
        let call = tokio::spawn(async move { shared.call(&params).await });
        tokio::time::sleep(Duration::from_secs(6 * 60)).await;
        assert!(!call.is_finished());
        bridge.answer("one", "allowed at last".into(), false);
        let result = call.await.unwrap();
        assert_eq!(result["content"][0]["text"], "allowed at last");
    }

    // spec: claude-subscription.R-007
    #[tokio::test]
    async fn a_refused_call_comes_back_as_an_error_result() {
        let options = BridgeOptions {
            call_id_key: Some("test/id"),
            ..BridgeOptions::default()
        };
        let bridge = McpBridge::start(&[tool("a")], options).await.unwrap();
        bridge.answer("one", "denied by user".into(), true);
        let params = json!({ "name": "a", "_meta": { "test/id": "one" } });
        let body: Value = rpc(&bridge, bridge.token(), "tools/call", params)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(body["result"]["isError"], true);
        assert_eq!(body["result"]["content"][0]["text"], "denied by user");
    }
}
