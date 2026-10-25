//! Sandboxed JavaScript execution runtime for Code Mode (ADR 0027).
//!
//! Security model:
//! - QuickJS (via `rquickjs`) interprets generated code on a dedicated worker
//!   thread; the host process is never reached except through one bridge.
//! - The JS context exposes no I/O: no `require`, no filesystem, no network,
//!   no `process`, no environment.
//! - The single bridge function `__code_mode_bridge(op, payload_json)` is
//!   hidden behind a bootstrap-ed `mcp` facade (`list/search/inspect/call`).
//!   Every bridge request is serviced on the host, which enforces session
//!   permissions before any MCP client call. Credentials never enter the realm.
//! - Enforcement points: wall-clock deadline via the engine interrupt handler;
//!   memory and stack limits via engine allocation hooks; output caps via
//!   host-side serialization; cancellation via a shared flag observed by the
//!   interrupt handler, the router, and every host call.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agentos_core::{Decision, ToolContext, ToolError, ToolOutput};
use rquickjs::{Context as JsContext, Function, Runtime as JsRuntime};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::gate::{CodeModeError, GateRef, McpCapabilitySource, ToolSummary};

/// Runtime budget for one code execution.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RuntimeLimits {
    /// Wall-clock deadline for a single execution.
    pub timeout_ms: u64,
    /// Engine heap cap; QuickJS raises a memory error when exceeded.
    pub memory_bytes: usize,
    /// Engine stack cap.
    pub stack_bytes: usize,
    /// Serialized final result cap; larger results are truncated and flagged.
    pub max_output_bytes: usize,
    /// Rotating `console.log` record budget surfaced as tool metadata.
    pub max_log_records: usize,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            timeout_ms: 30_000,
            memory_bytes: 64 * 1024 * 1024,
            stack_bytes: 768 * 1024,
            max_output_bytes: 65_536,
            max_log_records: 32,
        }
    }
}

/// Aggregated execution record for tracing and tests.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ExecutionSummary {
    pub duration_ms: u64,
    pub bridge_calls: u64,
    pub mcp_calls: u64,
    pub permission_denials: u64,
    pub result_truncated: bool,
}

type Wire = Result<String, String>; // always carries an {ok, ...} JSON body

enum BridgeRequest {
    List {
        resp: oneshot::Sender<Wire>,
    },
    Search {
        query: String,
        resp: oneshot::Sender<Wire>,
    },
    Inspect {
        tool: String,
        resp: oneshot::Sender<Wire>,
    },
    Call {
        tool: String,
        arguments: Value,
        resp: oneshot::Sender<Wire>,
    },
}

/// Flag bag shared by tool caller, engine interrupt handler, router, worker.
#[derive(Debug, Default)]
struct ShutdownFlags(AtomicBool);

impl ShutdownFlags {
    fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    fn cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Executes generated code end-to-end.
///
/// Runs the interpreter on a dedicated blocking thread; bridge requests are
/// serviced by a router task on the tokio runtime. Returns the model-facing
/// [`ToolOutput`] with execution metadata.
pub async fn execute(
    code: &str,
    source: Arc<dyn McpCapabilitySource>,
    gate: GateRef,
    limits: RuntimeLimits,
    ctx: ToolContext,
) -> Result<ToolOutput, ToolError> {
    let flags = Arc::new(ShutdownFlags::default());
    let counters: Arc<Mutex<ExecutionSummary>> = Arc::new(Mutex::new(ExecutionSummary::default()));
    let started = Instant::now();

    let (tx, rx) = mpsc::unbounded_channel::<BridgeRequest>();
    let router = tokio::spawn(router_loop(
        rx,
        RouterState {
            source: source.clone(),
            gate: gate.clone(),
            ctx: ctx.clone(),
            flags: flags.clone(),
            counters: counters.clone(),
            tool_cache: Arc::new(tokio::sync::RwLock::new(None)),
        },
    ));

    let cancel_flags = flags.clone();
    let cancel_token = ctx.cancellation.clone();
    let canceller = tokio::spawn(async move {
        cancel_token.cancelled().await;
        cancel_flags.cancel();
    });

    let owned_code = code.to_string();
    let worker_flags = flags.clone();
    let worker_limits = limits.clone();
    let worker =
        tokio::task::spawn_blocking(move || worker(owned_code, tx, worker_limits, worker_flags));

    // Outer deadline: engine deadline plus a short unblocking grace period.
    let overall = Duration::from_millis(limits.timeout_ms.saturating_add(2_000));
    let joined = tokio::time::timeout(overall, worker).await;

    flags.cancel();
    canceller.abort();
    router.abort();

    let out = match joined {
        Ok(Ok(Ok((result_json, logs)))) => {
            let summary = lock_snapshot(&counters);
            assemble_result(result_json, logs, summary, started.elapsed(), &limits)
        }
        Ok(Ok(Err(err))) => Err(map_code_error(&err, &limits)),
        Ok(Err(join_err)) => Err(ToolError::Execution(format!(
            "code mode worker failed: {join_err}"
        ))),
        Err(_elapsed) => Err(ToolError::Timeout(Duration::from_millis(limits.timeout_ms))),
    };
    match out {
        Ok(output) => {
            if let Ok(summary) = counters.lock() {
                tracing::debug!(
                    target: "agentos_codemode",
                    duration_ms = summary.duration_ms,
                    mcp_calls = summary.mcp_calls,
                    bridge_calls = summary.bridge_calls,
                    permission_denials = summary.permission_denials,
                    result_truncated = summary.result_truncated,
                    "code mode execution"
                );
            }
            Ok(output)
        }
        Err(err) => {
            if let Ok(summary) = counters.lock() {
                let s = summary.clone();
                tracing::debug!(target: "agentos_codemode", mcp_calls = s.mcp_calls,
                    bridge_calls = s.bridge_calls, permission_denials = s.permission_denials,
                    "code mode execution failed");
            }
            Err(err)
        }
    }
}

/// Host-handheld state shared by every router request.
#[derive(Clone)]
struct RouterState {
    source: Arc<dyn McpCapabilitySource>,
    gate: GateRef,
    ctx: ToolContext,
    flags: Arc<ShutdownFlags>,
    counters: Arc<Mutex<ExecutionSummary>>,
    tool_cache: Arc<tokio::sync::RwLock<Option<Vec<ToolSummary>>>>,
}

/// Router: the single actor that touches MCP. Generated code cannot.
async fn router_loop(mut rx: mpsc::UnboundedReceiver<BridgeRequest>, state: RouterState) {
    while let Some(request) = rx.recv().await {
        if state.flags.cancelled() {
            let body = fail_json("cancelled", "execution was cancelled");
            deliver(request, body);
            continue;
        }
        contract_bump(&state.counters, |c| c.bridge_calls += 1);
        match request {
            BridgeRequest::List { resp } => {
                let found = get_catalog(&state.source, &state.tool_cache).await;
                let _ = resp.send(Ok(success_json(Value::Array(items(&found)))));
            }
            BridgeRequest::Search { query, resp } => {
                let found = get_catalog(&state.source, &state.tool_cache).await;
                let mut ranked: Vec<(f64, Value)> = found
                    .iter()
                    .map(|summary| (search_relevance(summary, &query), summary.clone()))
                    .filter(|(score, _)| *score > 0.0)
                    .map(|(score, summary)| (score, json_of(&summary)))
                    .collect();
                ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                let body: Vec<Value> = ranked.into_iter().map(|(_, item)| item).collect();
                let _ = resp.send(Ok(success_json(Value::Array(body))));
            }
            BridgeRequest::Inspect { tool, resp } => {
                let found = get_catalog(&state.source, &state.tool_cache).await;
                match found.iter().find(|summary| {
                    summary.id == tool
                        || summary.name == tool
                        || summary.id.rsplit('.').next() == Some(tool.as_str())
                }) {
                    Some(summary) => {
                        let _ = resp.send(Ok(success_json(json_of(summary))));
                    }
                    None => {
                        let _ = resp.send(Ok(fail_json(
                            "invalid_input",
                            &format!("unknown tool id `{tool}`; ids look like `server.name` — discover via mcp.search first"),
                        )));
                    }
                }
            }
            BridgeRequest::Call {
                tool,
                arguments,
                resp,
            } => {
                handle_call(tool, arguments, resp, &state).await;
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn handle_call(
    tool: String,
    arguments: Value,
    resp: oneshot::Sender<Wire>,
    state: &RouterState,
) {
    let summary = get_catalog(&state.source, &state.tool_cache)
        .await
        .into_iter()
        .find(|summary| summary.id == tool);
    let summary = match summary {
        Some(s) => s,
        None => {
            let body = fail_json(
                "invalid_input",
                &format!(
                    "unknown tool id `{tool}`; ids look like `server.name` — discover via mcp.search first"
                ),
            );
            let _ = resp.send(Ok(body));
            return;
        }
    };
    let decision = state
        .gate
        .authorize(&summary.id, summary.side_effect, &arguments)
        .await;
    if !matches!(decision, Decision::Allow) {
        contract_bump(&state.counters, |c| c.permission_denials += 1);
        let reason = match decision {
            Decision::Ask => {
                "interactive approval is unavailable inside a code execution; add this tool to the session allow policy, or ask the user, and retry"
            }
            _ => "denied by session policy",
        };
        let body = fail_json("permission_denied", &format!("{}: {reason}", summary.id));
        let _ = resp.send(Ok(body));
        return;
    }
    if state.flags.cancelled() {
        let _ = resp.send(Ok(fail_json("cancelled", "execution was cancelled")));
        return;
    }
    contract_bump(&state.counters, |c| c.mcp_calls += 1);
    match state.source.call(&summary.id, arguments, &state.ctx).await {
        Ok(value) => {
            let body = serde_json::to_string(&json!({ "ok": true, "data": value }))
                .unwrap_or_else(|_| fail_json("internal", "result not representable"));
            let _ = resp.send(Ok(body));
        }
        Err(err) => {
            let _ = resp.send(Ok(fail_json("mcp_call_failed", &err)));
        }
    }
}

/// Builds the JSON catalog items returned over the bridge.
fn items(list: &[ToolSummary]) -> Vec<Value> {
    list.iter()
        .map(|t| {
            json!({
                "id": t.id,
                "server": t.server,
                "name": t.name,
                "description": t.description,
                "sideEffect": t.side_effect,
                "inputSchema": t.input_schema,
            })
        })
        .collect()
}

/// Lexical relevance for `mcp.search`: token containment weighted by token
/// length. Deterministic, host-side, no fancy embedding.
fn search_relevance(summary: &ToolSummary, query: &str) -> f64 {
    let haystack = format!(
        "{} {} {} {}",
        summary.server, summary.id, summary.name, summary.description
    )
    .to_lowercase();
    query
        .to_lowercase()
        .split_whitespace()
        .filter(|token| token.len() >= 2)
        .map(|token| {
            if haystack.contains(token) {
                token.len() as f64
            } else {
                0.0
            }
        })
        .sum()
}

fn success_json(data: Value) -> String {
    serde_json::to_string(&json!({ "ok": true, "data": data }))
        .unwrap_or_else(|_| fail_json("internal", "not representable"))
}

fn fail_json(code: &str, message: &str) -> String {
    serde_json::to_string(&json!({ "ok": false, "code": code, "message": message }))
        .unwrap_or_else(|_| r#"{"ok":false,"code":"internal","message":"internal"}"#.into())
}

fn deliver(request: BridgeRequest, body: String) {
    let resp = match request {
        BridgeRequest::List { resp }
        | BridgeRequest::Search { resp, .. }
        | BridgeRequest::Inspect { resp, .. }
        | BridgeRequest::Call { resp, .. } => resp,
    };
    let _ = resp.send(Ok(body));
}

fn contract_bump(summary: &Arc<Mutex<ExecutionSummary>>, f: impl FnOnce(&mut ExecutionSummary)) {
    if let Ok(mut guard) = summary.lock() {
        f(&mut guard);
    }
}

/// Cached catalog getter: serves from the memo, else fetches and stores.
async fn get_catalog(
    source: &Arc<dyn McpCapabilitySource>,
    tool_cache: &Arc<tokio::sync::RwLock<Option<Vec<ToolSummary>>>>,
) -> Vec<ToolSummary> {
    if let Some(cached) = tool_cache.read().await.clone() {
        return cached;
    }
    let list = source.list().await;
    *tool_cache.write().await = Some(list.clone());
    list
}

fn json_of(summary: &ToolSummary) -> Value {
    json!({
        "id": summary.id,
        "server": summary.server,
        "name": summary.name,
        "description": summary.description,
        "sideEffect": summary.side_effect,
        "inputSchema": summary.input_schema,
    })
}

fn lock_snapshot(summary: &Arc<Mutex<ExecutionSummary>>) -> ExecutionSummary {
    summary.lock().map(|g| g.clone()).unwrap_or_default()
}

/// Worker thread body: builds the engine, binds the bridge, evaluates the
/// script, drains microtasks, extracts the marshalled result.
#[allow(clippy::too_many_lines)]
fn worker(
    code: String,
    tx: mpsc::UnboundedSender<BridgeRequest>,
    limits: RuntimeLimits,
    flags: Arc<ShutdownFlags>,
) -> Result<(String, String), CodeModeError> {
    let deadline = Instant::now() + Duration::from_millis(limits.timeout_ms);

    let rt = JsRuntime::new().map_err(|e| CodeModeError::Internal(e.to_string()))?;
    rt.set_memory_limit(limits.memory_bytes as _);
    rt.set_max_stack_size(limits.stack_bytes as _);
    let interrupt_flags = flags.clone();
    rt.set_interrupt_handler(Some(Box::new(move || {
        interrupt_flags.cancelled() || Instant::now() > deadline
    })));

    let ctx = JsContext::full(&rt).map_err(|e| CodeModeError::Internal(e.to_string()))?;

    // Bind the single bridge function with validated op dispatch.
    let bind_flags = flags.clone();
    let bind_tx = tx.clone();
    ctx.with(|js| -> Result<(), CodeModeError> {
            let bridge_fn = Function::new(js.clone(), move |op: String, payload: String| -> String {
                bridge_call(&op, &payload, &bind_flags, &bind_tx)
            })
            .map_err(|e| CodeModeError::Internal(e.to_string()))?;
            js.globals()
                .set("__code_mode_bridge", bridge_fn)
                .map_err(|e| CodeModeError::Internal(e.to_string()))?;
            js.eval::<(), _>(BOOTSTRAP).map_err(|e| CodeModeError::Internal(e.to_string()))?;

        // `code` is interpolated inside an async runner: top-level `await
        // mcp.x` and `return value` both work; the promise marshals its own
        // success/error envelope into `__code_mode_result` so Rust never
        // pulls JS values across the GC boundary directly.
        let script = format!(
            "async function __runner(){{\n{code}\n}}\n\
            __runner().then(\
                v => {{ globalThis.__code_mode_result = JSON.stringify({{ok:true, data: v}}); }}, \
                e => {{ let p; if (e && e.name === 'McpError') p = {{ok:false, code:e.code, message:String(e.message ?? e)}}; else p = {{ok:false, code:'script_error', message:String((e && e.message) ?? e)}}; globalThis.__code_mode_result = JSON.stringify(p); }});"
        );
        js.eval::<(), _>(script)
            .map_err(|e| classify_engine_error(e, &flags, &limits))
    })
    .map_err(|e: CodeModeError| e)?;

    // Drain microtasks so the promise chain settles.
    let mut jobs = 0usize;
    while let Ok(more) = rt.execute_pending_job() {
        if !more || jobs > 50_000 || flags.cancelled() || Instant::now() > deadline {
            break;
        }
        jobs += 1;
    }

    let result_json: Option<String> =
        ctx.with(|js| -> Option<String> { js.globals().get("__code_mode_result").ok() });
    let logs = ctx.with(|js| -> String {
        js.eval::<String, _>("JSON.stringify(globalThis.__code_mode_logs ?? [])")
            .unwrap_or_else(|_| "[]".into())
    });
    let result_json = match result_json {
        Some(body) => body,
        None => {
            return Err(if flags.cancelled() {
                CodeModeError::Cancelled
            } else {
                CodeModeError::Script(
                    "code never produced a result; the promise remained pending".into(),
                )
            });
        }
    };
    Ok((result_json, logs))
}

/// Host-side dispatch executed on the JS worker thread: validates the op,
/// sends the request to the router, blocks for the response.
fn bridge_call(
    op: &str,
    payload: &str,
    flags: &Arc<ShutdownFlags>,
    tx: &mpsc::UnboundedSender<BridgeRequest>,
) -> String {
    if flags.cancelled() {
        return fail_json("cancelled", "execution was cancelled");
    }
    let parsed = match serde_json::from_str::<Value>(payload) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(_) => {
            return fail_json("invalid_input", "bridge payload must be a JSON object");
        }
        Err(e) => return fail_json("invalid_input", &format!("payload is not valid JSON: {e}")),
    };
    let (resp_tx, resp_rx) = oneshot::channel();
    let request = match op {
        "list" => BridgeRequest::List { resp: resp_tx },
        "search" => match string_field(&parsed, "query") {
            Some(query) => BridgeRequest::Search {
                query,
                resp: resp_tx,
            },
            None => return fail_json("invalid_input", "search requires { query: string }"),
        },
        "inspect" => match string_field(&parsed, "tool") {
            Some(tool) => BridgeRequest::Inspect {
                tool,
                resp: resp_tx,
            },
            None => return fail_json("invalid_input", "inspect requires { tool: string }"),
        },
        "call" => {
            let Some(tool) = string_field(&parsed, "tool") else {
                return fail_json(
                    "invalid_input",
                    "call requires { tool: string, arguments: object }",
                );
            };
            let arguments = parsed
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !arguments.is_object() {
                return fail_json("invalid_input", "ears: arguments must be a JSON object");
            }
            BridgeRequest::Call {
                tool,
                arguments,
                resp: resp_tx,
            }
        }
        other => {
            return fail_json("invalid_input", &format!("unknown bridge op `{other}`"));
        }
    };
    if tx.send(request).is_err() {
        return fail_json("internal", "bridge router unavailable");
    }
    match resp_rx.blocking_recv() {
        Ok(body) => body.unwrap_or_else(|_| fail_json("internal", "bridge response lost")),
        Err(_) => fail_json("internal", "bridge dropped"),
    }
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

/// Model-visible assembly: the raw envelope, truncated and flagged when it
/// breaches the output budget.
fn assemble_result(
    raw: String,
    logs: String,
    mut summary: ExecutionSummary,
    elapsed: std::time::Duration,
    limits: &RuntimeLimits,
) -> Result<ToolOutput, ToolError> {
    summary.duration_ms = elapsed.as_millis() as u64;
    let body: Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(decode_err) => {
            return Err(ToolError::Execution(format!(
                "code mode result decode: {decode_err}"
            )));
        }
    };
    // Engine-level memory exhaustion is host-enforced; surface it as a hard
    // failure rather than a model-facing error envelope.
    if body.get("ok").and_then(Value::as_bool) == Some(false)
        && body.get("code").and_then(Value::as_str) == Some("script_error")
        && body
            .get("message")
            .and_then(Value::as_str)
            .map(|m| m.contains("out of memory"))
            .unwrap_or(false)
    {
        return Err(ToolError::Execution(format!(
            "script exceeded the {} byte memory limit",
            limits.memory_bytes
        )));
    }
    let mut content =
        serde_json::to_string(&body).unwrap_or_else(|_| fail_json("internal", "not representable"));
    let truncated = content.len() > limits.max_output_bytes;
    if truncated {
        content = truncate_bytes(&content, limits.max_output_bytes);
    }
    summary.result_truncated = truncated;
    let metadata = serde_json::to_value(&summary).unwrap_or_else(|_| json!({}));
    let logs = truncate_logs(&logs, limits.max_log_records);
    let metadata = match logs {
        Some(trimmed) => {
            let mut metadata = metadata;
            metadata["logs"] = Value::String(trimmed);
            metadata
        }
        None => metadata,
    };
    Ok(ToolOutput {
        content,
        metadata: Some(metadata),
    })
}

/// Trims captured logs to the newest `max_records`; returns None when the
/// logs were malformed and should be omitted entirely.
fn truncate_logs(json_logs: &str, max_records: usize) -> Option<String> {
    let value: Value = serde_json::from_str(json_logs).ok()?;
    let records = value.as_array()?.len();
    let trimmed: Vec<&Value> = value
        .as_array()?
        .iter()
        .skip(records.saturating_sub(max_records))
        .collect();
    serde_json::to_string(&trimmed).ok()
}

fn map_code_error(err: &CodeModeError, limits: &RuntimeLimits) -> ToolError {
    match err {
        CodeModeError::Timeout { .. } => {
            ToolError::Timeout(Duration::from_millis(limits.timeout_ms))
        }
        CodeModeError::MemoryLimit { .. } => ToolError::Execution(format!(
            "script exceeded the {} byte memory limit",
            limits.memory_bytes
        )),
        CodeModeError::Cancelled => ToolError::Cancelled,
        other => ToolError::Execution(other.to_string()),
    }
}

/// Maps engine failures to protocol errors. QuickJS interrupts surface as a
/// generic `Exception`; disambiguated against the deadline and cancel flag.
fn classify_engine_error(
    error: rquickjs::Error,
    flags: &Arc<ShutdownFlags>,
    limits: &RuntimeLimits,
) -> CodeModeError {
    match error {
        rquickjs::Error::Allocation => CodeModeError::MemoryLimit {
            limit_bytes: limits.memory_bytes,
        },
        rquickjs::Error::Exception => {
            if flags.cancelled() {
                CodeModeError::Cancelled
            } else {
                CodeModeError::Timeout {
                    limit_ms: limits.timeout_ms,
                }
            }
        }
        other => CodeModeError::Script(other.to_string()),
    }
}

fn truncate_bytes(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    for cut in (0..=max_bytes).rev() {
        if text.is_char_boundary(cut) {
            return format!("{}\u{2026}[truncated at {} bytes]", &text[..cut], cut);
        }
    }
    String::new()
}

/// Bootstrap injected into every execution. Errors surfaced by the bridge are
/// converted into thrown `McpError` instances so generated code can use
/// ordinary try/catch. `console.log` records rotate within budget. `mcp` and
/// the internal bridge symbol are the entire `SDK` surface — nothing else is
/// added to globals or builtins.
const BOOTSTRAP: &str = r#"
globalThis.__code_mode_result = undefined;
globalThis.__code_mode_logs = [];
(function(){
    const push = (record) => {
        const logs = globalThis.__code_mode_logs;
        logs.push(record);
        while (logs.length > 32) logs.shift();
    };
const _log = (...xs) => push(xs.map(x => {
    try { return typeof x === "string" ? x : JSON.stringify(x); } catch { return String(x); }
}).join(" "));
globalThis.console = {
    log: _log, warn: _log, error: _log, info: _log,
};
})();
class McpError extends Error {
    constructor(payload) {
        super(String(payload && payload.message));
        this.name = "McpError";
        this.code = payload && payload.code;
    }
}
globalThis.McpError = McpError;
globalThis.mcpErrorPayload = (e) => {
    let p = (e && e.name === "McpError")
        ? {ok: false, code: e.code, message: String(e.message ?? e)}
        : {ok: false, code: "script_error", message: String((e && e.message) ?? e)};
    return p;
};
const bridgeFetch = (op, payload) => {
    const raw = __code_mode_bridge(op, JSON.stringify(payload == null ? {} : payload));
    const parsed = JSON.parse(raw);
    if (!parsed.ok) throw new McpError(parsed);
    return parsed.data;
};
globalThis.mcp = {
    /** All tools from all connected servers, including input schemas (array). */
    list: () => bridgeFetch("list", {}),
    /** Keyword-relevant subset (array): mcp.search({query: "github issues"}) */
    search: (q) => bridgeFetch("search", q),
    /** Input schema for one tool id: mcp.inspect("github.search") */
    inspect: (id) => bridgeFetch("inspect", {tool: id}),
    /** Execute one tool: mcp.call("server.name", {arguments...}) */
    call: (id, args) => bridgeFetch("call", {tool: id, arguments: args ?? {}}),
};
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::{AllowAllGate, ToolSummary};
    use agentos_core::SideEffect;
    use tokio_util::sync::CancellationToken;

    fn fake_summary(id: &str, description: &str, schema: Value) -> ToolSummary {
        ToolSummary {
            id: id.into(),
            server: id.split('.').next().unwrap_or("").into(),
            name: id.rsplit('.').next().unwrap_or(id).into(),
            description: description.into(),
            side_effect: SideEffect::ReadOnly,
            input_schema: schema,
        }
    }

    struct FakeSource {
        tools: Vec<ToolSummary>,
        fail: Vec<String>,
    }

    #[async_trait::async_trait]
    impl McpCapabilitySource for FakeSource {
        async fn list(&self) -> Vec<ToolSummary> {
            self.tools.clone()
        }
        async fn call(&self, id: &str, _args: Value, _ctx: &ToolContext) -> Result<Value, String> {
            if self.fail.contains(&id.to_string()) {
                return Err("deliberate failure".into());
            }
            Ok(json!({ "echo": id }))
        }
    }

    fn tool_ctx() -> ToolContext {
        ToolContext {
            workspace: std::env::temp_dir(),
            cancellation: CancellationToken::new(),
        }
    }

    async fn run_with_gate(
        code: &str,
        source: FakeSource,
        gate: crate::gate::GateRef,
        limits: RuntimeLimits,
    ) -> (Value, Option<Value>) {
        let out = execute(code, Arc::new(source), gate, limits, tool_ctx())
            .await
            .expect("execution should succeed");
        let parsed: Value = serde_json::from_str(&out.content).expect("content parses");
        (parsed, out.metadata)
    }

    async fn run_ok(
        code: &str,
        source: FakeSource,
        limits: RuntimeLimits,
    ) -> (Value, Option<Value>) {
        run_with_gate(code, source, Arc::new(AllowAllGate), limits).await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sequential_calls_and_aggregation() {
        let source = FakeSource {
            tools: vec![
                fake_summary("a.first", "does a thing", json!({"type":"object"})),
                fake_summary("b.second", "does b thing", json!({"type":"object"})),
            ],
            fail: vec![],
        };
        let code = r#"
const tools = await mcp.search({query: "thing"});
const a = await mcp.call(tools[0].id);
const b = await mcp.call("b.second", {x: 1});
return { count: tools.length, echoes: [a.echo, b.echo] };
"#;
        let (result, metadata) = run_ok(code, source, RuntimeLimits::default()).await;
        assert_eq!(result["ok"], true);
        assert_eq!(result["data"]["count"], 2);
        assert_eq!(result["data"]["echoes"][0], "a.first");
        assert_eq!(result["data"]["echoes"][1], "b.second");
        let md = metadata.unwrap();
        assert_eq!(md["mcp_calls"], 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_without_terms_returns_nothing() {
        let source = FakeSource {
            tools: vec![fake_summary("a.first", "handles widgets", json!({}))],
            fail: vec![],
        };
        let (result, _) = run_ok(
            "return await mcp.search({query: 'quux okay'});",
            source,
            RuntimeLimits::default(),
        )
        .await;
        assert_eq!(result["data"].as_array().map(|a| a.len()), Some(0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn error_handling_via_try_catch() {
        let source = FakeSource {
            tools: vec![fake_summary("a.first", "widget tool", json!({}))],
            fail: vec!["a.first".into()],
        };
        let code = r#"
try {
    await mcp.call("a.first");
    return "no error"; // should not happen
} catch (e) {
    return { caught: e.name, code: e.code };
}
"#;
        let (result, _) = run_ok(code, source, RuntimeLimits::default()).await;
        assert_eq!(result["data"]["caught"], "McpError");
        assert_eq!(result["data"]["code"], "mcp_call_failed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_tool_is_invalid_input() {
        let source = FakeSource {
            tools: vec![],
            fail: vec![],
        };
        let code = r#"try { await mcp.call("nope"); } catch (e) { return e.code; }"#;
        let (result, _) = run_ok(code, source, RuntimeLimits::default()).await;
        assert_eq!(result["ok"], true);
        assert_eq!(result["data"], "invalid_input");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn timeout_unrolls_infinite_loop() {
        let source = FakeSource {
            tools: vec![],
            fail: vec![],
        };
        let limits = RuntimeLimits {
            timeout_ms: 400,
            ..RuntimeLimits::default()
        };
        let err = execute(
            "while (true) {} return 1;",
            Arc::new(source),
            Arc::new(AllowAllGate),
            limits,
            tool_ctx(),
        )
        .await
        .expect_err("must hit the deadline");
        assert!(matches!(err, ToolError::Timeout(_)), "got {err:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn memory_limit_binds_allocations() {
        let source = FakeSource {
            tools: vec![],
            fail: vec![],
        };
        let limits = RuntimeLimits {
            memory_bytes: 2 * 1024 * 1024,
            ..RuntimeLimits::default()
        };
        let code =
            "let s = ''; for (let i = 0; i < 100; i++) s += 'x'.repeat(100_000); return s.length;";
        let err = execute(
            code,
            Arc::new(source),
            Arc::new(AllowAllGate),
            limits,
            tool_ctx(),
        )
        .await
        .expect_err("must hit the memory cap");
        assert!(err.to_string().contains("memory limit"), "got {err:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancellation_interrupts_worker() {
        let source = FakeSource {
            tools: vec![],
            fail: vec![],
        };
        let ctx = tool_ctx();
        let token = ctx.cancellation.clone();
        let handle = tokio::spawn({
            let source = Arc::new(source);
            async move {
                execute(
                    "let s = ''; for (let i = 0; i < 1e10; i++) s += i % 7; return s.length;",
                    source,
                    Arc::new(AllowAllGate),
                    RuntimeLimits::default(),
                    ctx,
                )
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        token.cancel();
        let result = handle.await.expect("join").expect_err("should cancel");
        assert!(matches!(result, ToolError::Cancelled), "got {result:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn permission_denial_is_data_not_crash() {
        struct DenyGate;
        #[async_trait::async_trait]
        impl crate::gate::McpCallGate for DenyGate {
            async fn authorize(&self, _t: &str, _s: SideEffect, _i: &Value) -> Decision {
                Decision::Deny
            }
        }
        let source = FakeSource {
            tools: vec![fake_summary("a.first", "widget tool", json!({}))],
            fail: vec![],
        };
        let code = r#"
try { await mcp.call("a.first"); return "ran"; }
catch (e) { return { code: e.code, name: e.name }; }
"#;
        let (result, metadata) =
            run_with_gate(code, source, Arc::new(DenyGate), RuntimeLimits::default()).await;
        assert_eq!(result["data"]["code"], "permission_denied");
        assert_eq!(metadata.unwrap()["permission_denials"], 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_environment_or_std_reach() {
        let source = FakeSource {
            tools: vec![],
            fail: vec![],
        };
        let code = r#"
const out = [];
for (const name of ["fetch", "require", "process", "importScripts", "navigator"]) {
    out.push([name, typeof globalThis[name]]);
}
return out;
"#;
        let (result, _) = run_ok(code, source, RuntimeLimits::default()).await;
        let entries = result["data"].as_array().unwrap();
        for e in entries {
            assert_eq!(e[1].as_str().unwrap(), "undefined", "realm leaked {e}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn output_cap_truncates_and_flags() {
        let source = FakeSource {
            tools: vec![],
            fail: vec![],
        };
        let limits = RuntimeLimits {
            max_output_bytes: 1_000,
            ..RuntimeLimits::default()
        };
        let out = execute(
            "return { blob: 'y'.repeat(50_000) };",
            Arc::new(source),
            Arc::new(AllowAllGate),
            limits,
            tool_ctx(),
        )
        .await
        .expect("executes ok");
        let md = out.metadata.expect("metadata present");
        assert_eq!(md["result_truncated"], true);
        assert!(out.content.contains("[truncated at"), "content truncated");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn console_log_is_captured_bounded() {
        let source = FakeSource {
            tools: vec![],
            fail: vec![],
        };
        let code = r#"for (let i = 0; i < 100; i++) console.log("line", i); return "done";"#;
        let (_, metadata) = run_ok(code, source, RuntimeLimits::default()).await;
        let md = metadata.unwrap();
        let logs: Value =
            serde_json::from_str(md["logs"].as_str().expect("logs are a json string")).unwrap();
        assert_eq!(logs.as_array().map(|a| a.len()), Some(32));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_bridge_calls_aggregate() {
        let source = FakeSource {
            tools: vec![
                fake_summary("a.one", "first tool", json!({})),
                fake_summary("a.two", "second tool", json!({})),
            ],
            fail: vec![],
        };
        let code = r#"
const [one, two, three] = [await mcp.call("a.one"), await mcp.call("a.two"), await mcp.call("a.one", {z: 9})];
return [one.echo, two.echo, three.echo];
"#;
        let (result, _) = run_ok(code, source, RuntimeLimits::default()).await;
        assert_eq!(result["data"].as_array().map(|a| a.len()), Some(3));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn inspect_returns_schema() {
        let source = FakeSource {
            tools: vec![fake_summary(
                "a.tool",
                "schema holder",
                json!({"type":"object","properties":{"q":{"type":"string"}}}),
            )],
            fail: vec![],
        };
        let code = "return await mcp.inspect('a.tool');";
        let (result, _) = run_ok(code, source, RuntimeLimits::default()).await;
        assert_eq!(result["data"]["id"], "a.tool");
        assert_eq!(result["data"]["inputSchema"]["type"], "object");
    }
}
