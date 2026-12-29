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
//! - Enforcement points: JS execution budget via the engine interrupt handler;
//!   memory and stack limits via engine allocation hooks; output caps via
//!   host-side serialization; cancellation via a shared flag observed by the
//!   interrupt handler, the router, and every host call.
//! - Time contract: only JavaScript execution spends the budget. Time parked
//!   in a host call (gate authorization, which may wait on a human, and MCP
//!   calls, which carry their own deadlines) does not count, so a slow host
//!   call can never time a script out. Runaway JS still dies at its budget, and
//!   cancellation unparks the worker: a host call that does not settle within
//!   [`CANCEL_GRACE`] of the cancel is dropped.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agentos_core::hooks::{self, HookOutcome, HookedCall, RunHooks};
use agentos_core::permission::{ApprovalOutcome, PermissionRequest};
use agentos_core::{Decision, ToolContext, ToolError, ToolOutput};
use rquickjs::{Context as JsContext, Function, Runtime as JsRuntime};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::gate::{CallFailure, CodeModeError, GateRef, McpCapabilitySource, ToolSummary};

/// Default `mcp.search` result count: enough to choose from, while the
/// schemas of a broad query against a large server still fit the output cap.
const DEFAULT_SEARCH_LIMIT: usize = 20;
/// How many close matches an unknown tool id reports.
const CLOSE_MATCH_LIMIT: usize = 5;
/// Minimum bigram similarity for a tool to count as a close match.
const CLOSE_MATCH_THRESHOLD: f64 = 0.3;
/// Numbers the calls of scripts, which hooks tell apart by it.
static HOOKED_CALLS: AtomicU64 = AtomicU64::new(1);

/// Runtime budget for one code execution.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RuntimeLimits {
    /// JavaScript execution budget for a single script. Time parked in host
    /// calls does not count (see the module docs).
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
        limit: usize,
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

/// How long a cancelled host call may take to settle (and record its own
/// outcome) before the router drops it to unpark the worker.
const CANCEL_GRACE: Duration = Duration::from_secs(2);
/// Outer watchdog margin past the JS budget, for the rare native operation that
/// never reaches the engine's interrupt check.
const WATCHDOG_GRACE: Duration = Duration::from_secs(2);
const WATCHDOG_TICK: Duration = Duration::from_millis(100);

/// Measures JavaScript execution time: wall clock since the script started,
/// minus every interval the worker spent parked in a host call.
#[derive(Debug)]
struct JsClock {
    started: Instant,
    parks: Mutex<Parks>,
}

#[derive(Debug, Default)]
struct Parks {
    total: Duration,
    since: Option<Instant>,
}

impl JsClock {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            parks: Mutex::default(),
        }
    }

    fn parks(&self) -> std::sync::MutexGuard<'_, Parks> {
        // Read inside the engine's interrupt handler: never panic there.
        self.parks.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn elapsed(&self) -> Duration {
        let parks = self.parks();
        let until = parks.since.unwrap_or_else(Instant::now);
        until
            .saturating_duration_since(self.started)
            .saturating_sub(parks.total)
    }

    fn park(&self) {
        self.parks().since = Some(Instant::now());
    }

    fn unpark(&self) {
        let mut parks = self.parks();
        if let Some(since) = parks.since.take() {
            parks.total += since.elapsed();
        }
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
            hooks: hooks::current(),
        },
    ));

    // Cancelling unparks the worker: an in-flight host call gets a short window
    // to settle by itself, then dropping it closes the bridge response channel.
    let cancel_flags = flags.clone();
    let cancel_token = ctx.cancellation.clone();
    let router_handle = router.abort_handle();
    let canceller = tokio::spawn(async move {
        cancel_token.cancelled().await;
        cancel_flags.cancel();
        tokio::time::sleep(CANCEL_GRACE).await;
        router_handle.abort();
    });
    let teardown = Teardown {
        flags: flags.clone(),
        tasks: [router.abort_handle(), canceller.abort_handle()],
    };

    let clock = Arc::new(JsClock::new());
    let owned_code = code.to_string();
    let worker_flags = flags.clone();
    let worker_limits = limits.clone();
    let worker_clock = clock.clone();
    let mut worker = tokio::task::spawn_blocking(move || {
        worker(owned_code, tx, worker_limits, worker_flags, worker_clock)
    });

    // Outer watchdog on the same clock as the engine's budget, so a parked
    // host call never trips it however long the call takes.
    let overall = Duration::from_millis(limits.timeout_ms) + WATCHDOG_GRACE;
    let joined = loop {
        tokio::select! {
            joined = &mut worker => break Some(joined),
            _ = tokio::time::sleep(WATCHDOG_TICK) => {
                if clock.elapsed() > overall {
                    break None;
                }
            }
        }
    };

    drop(teardown);

    // A script may catch the error a cancelled host call raised and return
    // normally; the run was still cancelled.
    let out = match joined {
        _ if ctx.cancellation.is_cancelled() => Err(ToolError::Cancelled),
        Some(Ok(Ok((result_json, logs)))) => {
            let summary = lock_snapshot(&counters);
            assemble_result(result_json, logs, summary, started.elapsed(), &limits)
        }
        Some(Ok(Err(err))) => Err(map_code_error(&err, &limits)),
        Some(Err(join_err)) => Err(ToolError::Execution(format!(
            "code mode worker failed: {join_err}"
        ))),
        None => Err(ToolError::Timeout(Duration::from_millis(limits.timeout_ms))),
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

/// Stops the host side of an execution, also when `execute` itself is dropped
/// (the executor's tool timeout): a parked approval must not outlive the tool
/// call, or a late click would run an MCP tool nobody is waiting for.
struct Teardown {
    flags: Arc<ShutdownFlags>,
    tasks: [tokio::task::AbortHandle; 2],
}

impl Drop for Teardown {
    fn drop(&mut self) {
        self.flags.cancel();
        for task in &self.tasks {
            task.abort();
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
    hooks: Option<Arc<RunHooks>>,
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
            BridgeRequest::Search { query, limit, resp } => {
                let found = get_catalog(&state.source, &state.tool_cache).await;
                let body: Vec<Value> = rank_tools(&found, &query)
                    .into_iter()
                    .take(limit)
                    .map(json_of)
                    .collect();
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
                        let body = missing_tool_body(&tool, &found, &state.source).await;
                        let _ = resp.send(Ok(body));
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
    let catalog = get_catalog(&state.source, &state.tool_cache).await;
    let summary = match catalog.iter().find(|summary| summary.id == tool) {
        Some(s) => s.clone(),
        None => {
            let body = missing_tool_body(&tool, &catalog, &state.source).await;
            let _ = resp.send(Ok(body));
            return;
        }
    };
    let mut call = HookedCall {
        id: format!("mcp-{}", HOOKED_CALLS.fetch_add(1, Ordering::Relaxed)),
        tool: format!("mcp__{}__{}", summary.server, summary.name),
        input: arguments,
    };
    let hooked = match &state.hooks {
        Some(hooks) => hooks.before(&call).await,
        None => HookOutcome::default(),
    };
    if let Some(input) = &hooked.input {
        call.input = input.clone();
    }
    let arguments = call.input.clone();
    let decision = state
        .gate
        .authorize(&summary.id, summary.side_effect, &arguments)
        .await;
    let refusal = match (&hooked.block, hooked.decide(decision)) {
        (Some(why), _) => Some(format!("denied by a hook: {why}")),
        (None, Decision::Allow) => None,
        (None, Decision::Deny) => Some("denied by permission policy".to_owned()),
        (None, Decision::Ask) => {
            let refusal = ask_in_flight(&summary, &arguments, hooked.ask.as_deref(), state).await;
            refusal.map(str::to_owned)
        }
    };
    if let Some(reason) = refusal {
        contract_bump(&state.counters, |c| c.permission_denials += 1);
        let body = fail_json("permission_denied", &format!("{}: {reason}", summary.id));
        let _ = resp.send(Ok(body));
        return;
    }
    if state.flags.cancelled() {
        let _ = resp.send(Ok(fail_json("cancelled", "execution was cancelled")));
        return;
    }
    contract_bump(&state.counters, |c| c.mcp_calls += 1);
    let started = Instant::now();
    let mut outcome = state.source.call(&summary.id, arguments, &state.ctx).await;
    if let Some(hooks) = &state.hooks {
        let result = match &outcome {
            Ok(Value::String(text)) => Ok(text.clone()),
            Ok(value) => Ok(value.to_string()),
            Err(failure) => Err(failure.message.clone()),
        };
        let took = started.elapsed().as_millis() as u64;
        let (instead, added) = hooks.after(call, result, took).await;
        // The script reads the result; the model reads what was added.
        hooks.put_beside(added);
        if let (Some(instead), Ok(value)) = (instead, &mut outcome) {
            *value = serde_json::from_str(&instead).unwrap_or(Value::String(instead));
        }
    }
    match outcome {
        Ok(value) => {
            let body = serde_json::to_string(&json!({ "ok": true, "data": value }))
                .unwrap_or_else(|_| fail_json("internal", "result not representable"));
            let _ = resp.send(Ok(body));
        }
        Err(failure) => {
            let _ = resp.send(Ok(call_failure_json(&summary, &failure)));
        }
    }
}

/// Failure envelope naming the server and tool, so a caught error (or the
/// script's final result when uncaught) says which call failed and why.
fn call_failure_json(summary: &ToolSummary, failure: &CallFailure) -> String {
    let message = format!(
        "{} on server {} failed: {}",
        summary.name, summary.server, failure.message
    );
    serde_json::to_string(&json!({
        "ok": false,
        "code": failure.code,
        "message": message,
        "server": summary.server,
        "tool": summary.id,
    }))
    .unwrap_or_else(|_| fail_json(&failure.code, &message))
}

/// The answer for a tool id absent from the catalog. If its server is
/// configured but unavailable the real cause is reported ("unknown tool"
/// would send the model looking for a typo); otherwise the closest ids.
async fn missing_tool_body(
    tool: &str,
    catalog: &[ToolSummary],
    source: &Arc<dyn McpCapabilitySource>,
) -> String {
    let unavailable = source.unavailable().await;
    if let Some(down) = unavailable
        .iter()
        .find(|down| tool.starts_with(&format!("{}.", down.server)))
    {
        let message = format!(
            "{tool}: server {} is unavailable ({}): {}",
            down.server, down.status, down.detail
        );
        return serde_json::to_string(&json!({
            "ok": false,
            "code": down.status,
            "message": message,
            "server": down.server,
            "tool": tool,
        }))
        .unwrap_or_else(|_| fail_json(&down.status, &message));
    }
    let matches = close_matches(tool, catalog);
    let hint = if matches.is_empty() {
        "use mcp.search({query}) or mcp_discover to find tools".to_owned()
    } else {
        format!("closest ids: {}", matches.join(", "))
    };
    fail_json(
        "invalid_input",
        &format!("unknown tool id `{tool}`; ids look like `server.name`; {hint}"),
    )
}

/// Tool ids most similar to `query`, best first.
pub(crate) fn close_matches(query: &str, catalog: &[ToolSummary]) -> Vec<String> {
    let query_grams = bigrams(query);
    let mut scored: Vec<(f64, &str)> = catalog
        .iter()
        .map(|summary| {
            let score = bigram_similarity(&query_grams, &summary.id)
                .max(bigram_similarity(&query_grams, &summary.name));
            (score, summary.id.as_str())
        })
        .filter(|(score, _)| *score >= CLOSE_MATCH_THRESHOLD)
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    scored
        .into_iter()
        .take(CLOSE_MATCH_LIMIT)
        .map(|(_, id)| id.to_owned())
        .collect()
}

fn bigrams(text: &str) -> Vec<(char, char)> {
    let chars: Vec<char> = text.to_lowercase().chars().collect();
    chars.windows(2).map(|pair| (pair[0], pair[1])).collect()
}

/// Sorensen-Dice coefficient over character bigrams: tolerant of typos and
/// of a missing or wrong server prefix.
fn bigram_similarity(query_grams: &[(char, char)], candidate: &str) -> f64 {
    let mut remaining = bigrams(candidate);
    let total = query_grams.len() + remaining.len();
    if total == 0 {
        return 0.0;
    }
    let mut shared = 0usize;
    for gram in query_grams {
        if let Some(position) = remaining.iter().position(|other| other == gram) {
            remaining.swap_remove(position);
            shared += 1;
        }
    }
    2.0 * shared as f64 / total as f64
}

/// Resolves an `Ask` through the run's approval path while the script stays
/// parked on its bridge call (ADR 0037). Returns the refusal reason, or `None`
/// once approved. No approval path means no human can answer: fail closed.
async fn ask_in_flight(
    summary: &ToolSummary,
    arguments: &Value,
    hook_asks: Option<&str>,
    state: &RouterState,
) -> Option<&'static str> {
    let Some(approval) = &state.ctx.approval else {
        return Some("needs approval, but this host has no approval path");
    };
    let request = PermissionRequest {
        tool: summary.id.clone(),
        input: arguments.clone(),
        side_effect: summary.side_effect,
        workspace: Some(state.ctx.workspace.clone()),
        after_interruption: false,
        call_id: None,
    };
    let answer = async {
        match hook_asks {
            Some(why) => {
                let outcome = approval.request_from_person(&request, why).await;
                outcome == ApprovalOutcome::Approved
            }
            None => approval.request_approval(&request).await,
        }
    };
    tokio::select! {
        biased;
        _ = state.ctx.cancellation.cancelled() => Some("cancelled while awaiting approval"),
        approved = answer => {
            (!approved).then_some("approval was not granted (denied, expired, or nobody can approve)")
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
/// length, with a hit in the tool's identity worth more than one in its
/// description. Deterministic, host-side, no fancy embedding.
fn search_relevance(summary: &ToolSummary, query: &str) -> f64 {
    const IDENTITY_WEIGHT: f64 = 3.0;
    let identity = format!("{} {} {}", summary.server, summary.id, summary.name).to_lowercase();
    let description = summary.description.to_lowercase();
    query
        .to_lowercase()
        .split_whitespace()
        .filter(|token| token.len() >= 2)
        .map(|token| {
            let weight = if identity.contains(token) {
                IDENTITY_WEIGHT
            } else if description.contains(token) {
                1.0
            } else {
                0.0
            };
            weight * token.len() as f64
        })
        .sum()
}

/// Tools matching `query`, most relevant first; ties keep catalog order.
pub(crate) fn rank_tools<'a>(catalog: &'a [ToolSummary], query: &str) -> Vec<&'a ToolSummary> {
    let mut ranked: Vec<(f64, &ToolSummary)> = catalog
        .iter()
        .map(|summary| (search_relevance(summary, query), summary))
        .filter(|(score, _)| *score > 0.0)
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    ranked.into_iter().map(|(_, summary)| summary).collect()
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
    clock: Arc<JsClock>,
) -> Result<(String, String), CodeModeError> {
    let budget = Duration::from_millis(limits.timeout_ms);

    let rt = JsRuntime::new().map_err(|e| CodeModeError::Internal(e.to_string()))?;
    rt.set_memory_limit(limits.memory_bytes as _);
    rt.set_max_stack_size(limits.stack_bytes as _);
    let interrupt_flags = flags.clone();
    let interrupt_clock = clock.clone();
    rt.set_interrupt_handler(Some(Box::new(move || {
        interrupt_flags.cancelled() || interrupt_clock.elapsed() > budget
    })));

    let ctx = JsContext::full(&rt).map_err(|e| CodeModeError::Internal(e.to_string()))?;

    // Bind the single bridge function with validated op dispatch.
    let bind_flags = flags.clone();
    let bind_tx = tx.clone();
    let bind_clock = clock.clone();
    ctx.with(|js| -> Result<(), CodeModeError> {
            let bridge_fn = Function::new(js.clone(), move |op: String, payload: String| -> String {
                bridge_call(&op, &payload, &bind_flags, &bind_tx, &bind_clock)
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
                e => {{ let p; if (e && e.name === 'McpError') p = {{ok:false, code:e.code, message:String(e.message ?? e), server:e.server, tool:e.tool}}; else p = {{ok:false, code:'script_error', message:String((e && e.message) ?? e)}}; globalThis.__code_mode_result = JSON.stringify(p); }});"
        );
        js.eval::<(), _>(script)
            .map_err(|e| classify_engine_error(e, &js, &flags, &limits, &clock))
    })
    .map_err(|e: CodeModeError| e)?;

    // Drain microtasks so the promise chain settles.
    let mut jobs = 0usize;
    while let Ok(more) = rt.execute_pending_job() {
        if !more || jobs > 50_000 || flags.cancelled() || clock.elapsed() > budget {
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
            } else if clock.elapsed() > budget {
                CodeModeError::Timeout {
                    limit_ms: limits.timeout_ms,
                }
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
    clock: &JsClock,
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
                limit: parsed
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|limit| usize::try_from(limit).ok())
                    .unwrap_or(DEFAULT_SEARCH_LIMIT),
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
    clock.park();
    let response = resp_rx.blocking_recv();
    clock.unpark();
    match response {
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
/// generic `Exception`; disambiguated against the budget and cancel flag, so
/// a script that fails to compile is not misreported as a timeout.
fn classify_engine_error(
    error: rquickjs::Error,
    js: &rquickjs::Ctx<'_>,
    flags: &Arc<ShutdownFlags>,
    limits: &RuntimeLimits,
    clock: &JsClock,
) -> CodeModeError {
    match error {
        rquickjs::Error::Allocation => CodeModeError::MemoryLimit {
            limit_bytes: limits.memory_bytes,
        },
        rquickjs::Error::Exception => {
            if flags.cancelled() {
                CodeModeError::Cancelled
            } else if clock.elapsed() > Duration::from_millis(limits.timeout_ms) {
                CodeModeError::Timeout {
                    limit_ms: limits.timeout_ms,
                }
            } else {
                let thrown = js.catch();
                let detail = thrown.as_exception().and_then(|e| e.message());
                CodeModeError::Script(
                    detail.unwrap_or_else(|| "the script raised an exception".into()),
                )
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
            return format!(
                "{}\u{2026}[truncated at {} bytes; this is not valid JSON. Return less: map to the fields you need, or use mcp.inspect(id) for one schema]",
                &text[..cut],
                cut
            );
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
        this.server = payload && payload.server;
        this.tool = payload && payload.tool;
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
    /** Keyword-relevant subset, best first (array): mcp.search({query: "github issues", limit: 5}) or mcp.search("github issues") */
    search: (q) => bridgeFetch("search", typeof q === "string" ? {query: q} : q),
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
        async fn call(
            &self,
            id: &str,
            _args: Value,
            _ctx: &ToolContext,
        ) -> Result<Value, CallFailure> {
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
            approval: None,
            caller: None,
            owner: false,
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
    async fn unknown_tool_lists_close_matches() {
        let source = FakeSource {
            tools: vec![
                fake_summary("gh.list_issues", "list", json!({})),
                fake_summary("gh.get_issue", "get", json!({})),
                fake_summary("jev.health", "ping", json!({})),
            ],
            fail: vec![],
        };
        let code = r#"try { await mcp.call("gh.list_issue"); } catch (e) { return {code: e.code, message: e.message}; }"#;
        let (result, _) = run_ok(code, source, RuntimeLimits::default()).await;
        assert_eq!(result["data"]["code"], "invalid_input");
        let message = result["data"]["message"].as_str().unwrap();
        assert!(message.contains("closest ids: gh.list_issues"), "{message}");
        assert!(!message.contains("jev.health"), "{message}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn call_failure_names_server_tool_and_cause_and_script_continues() {
        struct AuthSource;
        #[async_trait::async_trait]
        impl McpCapabilitySource for AuthSource {
            async fn list(&self) -> Vec<ToolSummary> {
                vec![
                    fake_summary("gate.a", "first", json!({})),
                    fake_summary("gate.b", "second", json!({})),
                ]
            }
            async fn call(
                &self,
                id: &str,
                _args: Value,
                _ctx: &ToolContext,
            ) -> Result<Value, CallFailure> {
                match id {
                    "gate.a" => Err(CallFailure::new("needs_auth", "sign in first")),
                    _ => Ok(json!("second ok")),
                }
            }
        }
        let code = r#"
let caught;
try { await mcp.call("gate.a"); } catch (e) {
    caught = {code: e.code, server: e.server, tool: e.tool, message: e.message};
}
return {caught, next: await mcp.call("gate.b")};
"#;
        let out = execute(
            code,
            Arc::new(AuthSource),
            Arc::new(AllowAllGate),
            RuntimeLimits::default(),
            tool_ctx(),
        )
        .await
        .expect("executes");
        let result: Value = serde_json::from_str(&out.content).unwrap();
        let caught = &result["data"]["caught"];
        assert_eq!(caught["code"], "needs_auth");
        assert_eq!(caught["server"], "gate");
        assert_eq!(caught["tool"], "gate.a");
        assert!(
            caught["message"]
                .as_str()
                .unwrap()
                .contains("sign in first"),
            "{caught}"
        );
        assert_eq!(result["data"]["next"], "second ok");

        // Uncaught, the same fields reach the model in the final envelope.
        let out = execute(
            r#"await mcp.call("gate.a");"#,
            Arc::new(AuthSource),
            Arc::new(AllowAllGate),
            RuntimeLimits::default(),
            tool_ctx(),
        )
        .await
        .expect("executes");
        let result: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["code"], "needs_auth");
        assert_eq!(result["tool"], "gate.a");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_of_an_unavailable_server_reports_the_real_cause() {
        struct DownSource;
        #[async_trait::async_trait]
        impl McpCapabilitySource for DownSource {
            async fn list(&self) -> Vec<ToolSummary> {
                Vec::new()
            }
            async fn call(
                &self,
                _id: &str,
                _args: Value,
                _ctx: &ToolContext,
            ) -> Result<Value, CallFailure> {
                unreachable!("nothing is in the catalog")
            }
            async fn unavailable(&self) -> Vec<crate::gate::ServerAvailability> {
                vec![crate::gate::ServerAvailability {
                    server: "gateos".into(),
                    status: "needs_auth".into(),
                    detail: "run /mcp login gateos".into(),
                }]
            }
        }
        let code = r#"try { await mcp.call("gateos.x"); } catch (e) { return {code: e.code, server: e.server, message: e.message}; }"#;
        let out = execute(
            code,
            Arc::new(DownSource),
            Arc::new(AllowAllGate),
            RuntimeLimits::default(),
            tool_ctx(),
        )
        .await
        .expect("executes");
        let result: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(result["data"]["code"], "needs_auth");
        assert_eq!(result["data"]["server"], "gateos");
        assert!(
            result["data"]["message"]
                .as_str()
                .unwrap()
                .contains("/mcp login gateos"),
            "{result}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn search_accepts_a_string_ranks_identity_first_and_bounds_results() {
        let mut tools: Vec<ToolSummary> = (0..40)
            .map(|i| fake_summary(&format!("s.tool{i}"), "mentions issues here", json!({})))
            .collect();
        tools.push(fake_summary("s.list_issues", "lists", json!({})));
        tools.sort_by(|a, b| a.id.cmp(&b.id));
        let code = r#"
const best = await mcp.search("issues");
const few = await mcp.search({query: "issues", limit: 2});
return {first: best[0].id, count: best.length, few: few.length};
"#;
        let source = FakeSource {
            tools,
            fail: vec![],
        };
        let (result, _) = run_ok(code, source, RuntimeLimits::default()).await;
        assert_eq!(result["data"]["first"], "s.list_issues");
        assert_eq!(result["data"]["count"], DEFAULT_SEARCH_LIMIT);
        assert_eq!(result["data"]["few"], 2);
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

    /// A source whose every call parks for `delay`, ignoring cancellation.
    struct SlowSource {
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl McpCapabilitySource for SlowSource {
        async fn list(&self) -> Vec<ToolSummary> {
            vec![fake_summary("a.slow", "slow tool", json!({}))]
        }
        async fn call(
            &self,
            _id: &str,
            _args: Value,
            _ctx: &ToolContext,
        ) -> Result<Value, crate::gate::CallFailure> {
            tokio::time::sleep(self.delay).await;
            Ok(json!("done"))
        }
    }

    fn short_budget() -> RuntimeLimits {
        RuntimeLimits {
            timeout_ms: 300,
            ..RuntimeLimits::default()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn host_call_longer_than_the_budget_succeeds() {
        // The park outlasts the budget and the watchdog margin combined.
        let source = SlowSource {
            delay: Duration::from_millis(300) + WATCHDOG_GRACE + Duration::from_millis(500),
        };
        let out = execute(
            r#"return await mcp.call("a.slow");"#,
            Arc::new(source),
            Arc::new(AllowAllGate),
            short_budget(),
            tool_ctx(),
        )
        .await
        .expect("parked time must not spend the budget");
        let parsed: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(parsed["data"], "done");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn slow_gate_longer_than_the_budget_succeeds() {
        struct SlowGate;
        #[async_trait::async_trait]
        impl crate::gate::McpCallGate for SlowGate {
            async fn authorize(&self, _t: &str, _s: SideEffect, _i: &Value) -> Decision {
                tokio::time::sleep(Duration::from_millis(800)).await;
                Decision::Allow
            }
        }
        let out = execute(
            r#"return await mcp.call("a.slow");"#,
            Arc::new(SlowSource {
                delay: Duration::ZERO,
            }),
            Arc::new(SlowGate),
            short_budget(),
            tool_ctx(),
        )
        .await
        .expect("an approval wait must not spend the budget");
        let parsed: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(parsed["data"], "done");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runaway_loop_after_a_host_call_still_times_out() {
        let source = SlowSource {
            delay: Duration::from_millis(500),
        };
        let started = Instant::now();
        let err = execute(
            r#"await mcp.call("a.slow"); while (true) {} return 1;"#,
            Arc::new(source),
            Arc::new(AllowAllGate),
            short_budget(),
            tool_ctx(),
        )
        .await
        .expect_err("runaway JS must die at its budget");
        assert!(matches!(err, ToolError::Timeout(_)), "got {err:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn syntax_error_is_not_reported_as_a_timeout() {
        let source = FakeSource {
            tools: vec![],
            fail: vec![],
        };
        let err = execute(
            "this is not javascript (",
            Arc::new(source),
            Arc::new(AllowAllGate),
            RuntimeLimits::default(),
            tool_ctx(),
        )
        .await
        .expect_err("must not compile");
        assert!(matches!(err, ToolError::Execution(_)), "got {err:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_while_parked_in_a_host_call_returns_cancelled() {
        // The call ignores cancellation and would otherwise park for an hour.
        let ctx = tool_ctx();
        let token = ctx.cancellation.clone();
        let started = Instant::now();
        let handle = tokio::spawn(execute(
            r#"try { await mcp.call("a.slow"); } catch (e) {} return "swallowed";"#,
            Arc::new(SlowSource {
                delay: Duration::from_secs(3600),
            }),
            Arc::new(AllowAllGate),
            RuntimeLimits::default(),
            ctx,
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        token.cancel();
        let err = handle.await.expect("join").expect_err("must cancel");
        assert!(matches!(err, ToolError::Cancelled), "got {err:?}");
        assert!(started.elapsed() < CANCEL_GRACE + Duration::from_secs(3));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_while_parked_in_the_gate_returns_cancelled() {
        struct StuckGate;
        #[async_trait::async_trait]
        impl crate::gate::McpCallGate for StuckGate {
            async fn authorize(&self, _t: &str, _s: SideEffect, _i: &Value) -> Decision {
                std::future::pending().await
            }
        }
        let ctx = tool_ctx();
        let token = ctx.cancellation.clone();
        let handle = tokio::spawn(execute(
            r#"return await mcp.call("a.slow");"#,
            Arc::new(SlowSource {
                delay: Duration::ZERO,
            }),
            Arc::new(StuckGate),
            RuntimeLimits::default(),
            ctx,
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        token.cancel();
        let err = handle.await.expect("join").expect_err("must cancel");
        assert!(matches!(err, ToolError::Cancelled), "got {err:?}");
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

    struct AskGate;
    #[async_trait::async_trait]
    impl crate::gate::McpCallGate for AskGate {
        async fn authorize(&self, _t: &str, _s: SideEffect, _i: &Value) -> Decision {
            Decision::Ask
        }
    }

    /// Approval handler answering from a fixed verdict, recording each ask.
    struct Answering {
        approve: bool,
        asked: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait::async_trait]
    impl agentos_core::permission::ApprovalHandler for Answering {
        async fn request_approval(&self, request: &PermissionRequest) -> bool {
            self.asked
                .lock()
                .unwrap()
                .push((request.tool.clone(), request.input.clone()));
            self.approve
        }
    }

    const ASK_SCRIPT: &str = r#"
try { return { ran: (await mcp.call("a.first", {q: 1})).echo }; }
catch (e) { return { code: e.code, message: e.message }; }
"#;

    async fn run_ask(approval: Option<Arc<Answering>>) -> Value {
        let source = FakeSource {
            tools: vec![fake_summary("a.first", "widget tool", json!({}))],
            fail: vec![],
        };
        let mut ctx = tool_ctx();
        ctx.approval =
            approval.map(|handler| handler as Arc<dyn agentos_core::permission::ApprovalHandler>);
        let out = execute(
            ASK_SCRIPT,
            Arc::new(source),
            Arc::new(AskGate),
            RuntimeLimits::default(),
            ctx,
        )
        .await
        .expect("executes");
        serde_json::from_str(&out.content).expect("content parses")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn approved_ask_resumes_the_parked_script() {
        let handler = Arc::new(Answering {
            approve: true,
            asked: Mutex::new(Vec::new()),
        });
        let result = run_ask(Some(handler.clone())).await;
        assert_eq!(result["data"]["ran"], "a.first");
        assert_eq!(
            *handler.asked.lock().unwrap(),
            vec![("a.first".to_owned(), json!({"q": 1}))],
            "the ask names the inner id and its arguments"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refused_ask_is_a_catchable_permission_error() {
        let handler = Arc::new(Answering {
            approve: false,
            asked: Mutex::new(Vec::new()),
        });
        let result = run_ask(Some(handler)).await;
        assert_eq!(result["data"]["code"], "permission_denied");
        assert!(
            result["data"]["message"]
                .as_str()
                .unwrap()
                .contains("approval was not granted"),
            "{result}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ask_without_an_approval_path_fails_closed() {
        let result = run_ask(None).await;
        assert_eq!(result["data"]["code"], "permission_denied");
        assert!(
            result["data"]["message"]
                .as_str()
                .unwrap()
                .contains("no approval path"),
            "{result}"
        );
    }

    /// Dropping `execute` (the executor's tool timeout) must drop the parked
    /// approval with it, so a late answer can never run the tool.
    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_the_execution_drops_a_parked_approval() {
        struct Parked {
            dropped: Arc<std::sync::atomic::AtomicBool>,
        }
        struct OnDrop(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        #[async_trait::async_trait]
        impl agentos_core::permission::ApprovalHandler for Parked {
            async fn request_approval(&self, _request: &PermissionRequest) -> bool {
                let _on_drop = OnDrop(self.dropped.clone());
                std::future::pending::<bool>().await
            }
        }
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut ctx = tool_ctx();
        ctx.approval = Some(Arc::new(Parked {
            dropped: dropped.clone(),
        }));
        let source = FakeSource {
            tools: vec![fake_summary("a.first", "widget tool", json!({}))],
            fail: vec![],
        };
        let run = execute(
            ASK_SCRIPT,
            Arc::new(source),
            Arc::new(AskGate),
            RuntimeLimits::default(),
            ctx,
        );
        let timed_out = tokio::time::timeout(Duration::from_millis(300), run).await;
        assert!(timed_out.is_err(), "the script stays parked on the ask");
        for _ in 0..100 {
            if dropped.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the parked approval outlived the dropped execution");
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
