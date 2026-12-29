//! Live MCP connections for a long-running agent (ADR 0027).
//!
//! Serve mode builds one agent at startup, so a catalog fixed at build time
//! would leave a server that failed at boot, was signed into later, or was
//! toggled at runtime out of sync until a restart. The hub is the Code Mode
//! capability source instead: `mcp_discover` and `mcp.call` read current
//! connections, every server is retried on its own bounded backoff, and the
//! operator surfaces (`/mcp reconnect`, `/mcp toggle`, `/mcp logout`) act on
//! the same state the running agent uses.
//!
//! Per-connection recovery lives in [`agentos_mcp::Client`]; the hub adds
//! what a client cannot do alone: connecting a server that never came up,
//! re-listing tools after a reconnect, and enable/disable.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use agentos_codemode::{
    BridgeEntry, CallFailure, McpCapabilitySource, ServerAvailability, ToolSource, ToolSummary,
};
use agentos_core::{Tool as _, ToolContext};
use agentos_mcp::client::{Client, NoticeSender};
use agentos_mcp::tool::McpToolAdapter;
use serde_json::Value;
use tokio::time::Instant;

use crate::config::McpServerEntry;
use crate::mcp_registration::{oauth_runtime_for, transport_for};

/// How long a catalog read waits for background reconnects. A slow server
/// finishes in the background and shows up on the next read; it never
/// stalls a tool listing for the healthy ones.
const REFRESH_WAIT: Duration = Duration::from_secs(5);
/// Bounds on the retry delay for a server that will not connect.
const RETRY_BASE: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// Availability status values reported to generated code.
const STATUS_NEEDS_AUTH: &str = "needs_auth";
const STATUS_DISCONNECTED: &str = "disconnected";
const STATUS_DISABLED: &str = "disabled";

/// One server's health for the operator surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerHealth {
    Connected { tools: usize },
    NeedsAuth(String),
    Disconnected(String),
    Disabled,
}

/// Outcome of one explicit connection attempt.
#[derive(Debug, Clone)]
pub enum ConnectOutcome {
    Connected {
        tools: usize,
        protocol: Option<String>,
    },
    NeedsAuth(String),
    Failed(String),
}

struct Connection {
    client: Arc<Client>,
    source: Arc<ToolSource>,
    /// [`Client::connection_epoch`] the catalog was listed under.
    epoch: u64,
    /// The tools that the server marks as read-only, by its own names.
    reading: std::collections::HashSet<String>,
}

/// The names of the tools in `descriptors` that are marked as read-only.
fn reading(descriptors: &[Value]) -> std::collections::HashSet<String> {
    descriptors
        .iter()
        .filter(|tool| tool.pointer("/annotations/readOnlyHint") == Some(&Value::Bool(true)))
        .filter_map(|tool| tool["name"].as_str())
        .map(str::to_owned)
        .collect()
}

struct Retry {
    failures: u32,
    next_attempt: Instant,
}

/// Why the last attempt or call failed: `kind` is an availability status.
#[derive(Clone)]
struct Failure {
    status: &'static str,
    detail: String,
}

struct SlotState {
    entry: McpServerEntry,
    enabled: bool,
    connection: Option<Connection>,
    failure: Option<Failure>,
    retry: Option<Retry>,
    /// A background attempt is running; no second one is started.
    connecting: bool,
    channel: Option<Channel>,
}

/// How a server that brings messages by itself is started.
#[derive(Clone)]
struct Channel {
    /// On top of its own environment.
    env: Vec<(String, String)>,
    notices: NoticeSender,
}

struct Slot {
    name: String,
    state: RwLock<SlotState>,
    /// Serializes connection attempts for this server.
    connect_lock: tokio::sync::Mutex<()>,
}

/// Every configured MCP server of one agent, kept current for its lifetime.
pub struct McpHub {
    workspace: PathBuf,
    slots: RwLock<BTreeMap<String, Arc<Slot>>>,
}

impl McpHub {
    /// A hub over `servers`; nothing connects until
    /// [`McpHub::connect_all`] or the first catalog read.
    pub fn new(workspace: &Path, servers: BTreeMap<String, McpServerEntry>) -> Arc<Self> {
        let slots = servers
            .into_iter()
            .map(|(name, entry)| (name.clone(), Slot::new(name, entry)))
            .collect();
        Arc::new(Self {
            workspace: workspace.to_path_buf(),
            slots: RwLock::new(slots),
        })
    }

    fn slot(&self, name: &str) -> Option<Arc<Slot>> {
        self.slots.read().expect("hub lock").get(name).cloned()
    }

    fn all_slots(&self) -> Vec<Arc<Slot>> {
        self.slots
            .read()
            .expect("hub lock")
            .values()
            .cloned()
            .collect()
    }

    /// Connects `name` now, skipping any retry delay, and replaces its
    /// current connection (a failure drops the old one too, so status and
    /// behavior agree). `entry` is the current configuration, so a config
    /// edit lands here without a restart.
    pub async fn reconnect(self: &Arc<Self>, name: &str, entry: &McpServerEntry) -> ConnectOutcome {
        let slot = self
            .slots
            .write()
            .expect("hub lock")
            .entry(name.to_owned())
            .or_insert_with(|| Slot::new(name.to_owned(), entry.clone()))
            .clone();
        {
            let mut state = slot.state.write().expect("slot lock");
            state.entry = entry.clone();
            state.connection = None;
            state.retry = None;
        }
        slot.connect(&self.workspace).await
    }

    /// Whether an extension brought this server.
    pub fn is_of_extension(&self, name: &str) -> bool {
        self.slot(name)
            .is_some_and(|slot| slot.state.read().expect("slot lock").entry.of_extension)
    }

    /// From its next start on, `server` runs with `env` and what it says
    /// unasked goes to `notices`.
    pub fn listen(&self, server: &str, env: Vec<(String, String)>, notices: NoticeSender) {
        if let Some(slot) = self.slot(server) {
            slot.state.write().expect("slot lock").channel = Some(Channel { env, notices });
        }
    }

    /// Calls `server.tool` for an extension, without a question to anybody:
    /// only when the server marks the tool as read-only.
    pub async fn call_reading(
        self: &Arc<Self>,
        id: &str,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<String, String> {
        self.call(id, arguments, context, true).await
    }

    /// Calls `server.tool` because the person did something on the screen
    /// that means this call. Never for the model.
    pub async fn call_for_person(
        self: &Arc<Self>,
        id: &str,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<String, String> {
        self.call(id, arguments, context, false).await
    }

    async fn call(
        self: &Arc<Self>,
        id: &str,
        arguments: Value,
        context: &ToolContext,
        only_reading: bool,
    ) -> Result<String, String> {
        let (server, tool) = id.split_once('.').unwrap_or((id, ""));
        let slot = self
            .slot(server)
            .ok_or_else(|| format!("there is no MCP server {server:?}"))?;
        let source = {
            let state = slot.state.read().expect("slot lock");
            let connection = state.connection.as_ref().filter(|_| state.enabled);
            match connection {
                Some(connection) if !connection.source.contains(id) => {
                    return Err(format!("{server} has no tool {tool:?}"));
                }
                Some(connection) if only_reading && !connection.reading.contains(tool) => {
                    return Err(format!(
                        "{id} may change things, so it is not called by itself"
                    ));
                }
                Some(connection) => Some(connection.source.clone()),
                None => None,
            }
        };
        let Some(source) = source else {
            // For the next time.
            let hub = self.clone();
            tokio::spawn(async move { hub.refresh().await });
            return Err(match slot.health() {
                ServerHealth::Disabled => format!("{server} is switched off"),
                ServerHealth::NeedsAuth(_) => format!("{server} needs a sign-in"),
                _ => format!("{server} is not connected"),
            });
        };
        let outcome = source.call(id, arguments, context).await;
        slot.note_call(&outcome);
        match outcome {
            Ok(Value::String(text)) => Ok(text),
            Ok(other) => Ok(other.to_string()),
            Err(failure) => Err(failure.message),
        }
    }

    /// Connects every enabled server concurrently and waits for all of
    /// them (startup path: a slow server delays boot as it always has).
    pub async fn connect_all(self: &Arc<Self>) -> Vec<(String, ConnectOutcome)> {
        let attempts = self.all_slots().into_iter().map(|slot| {
            let workspace = self.workspace.clone();
            async move {
                let outcome = slot.connect(&workspace).await;
                (slot.name.clone(), outcome)
            }
        });
        futures::future::join_all(attempts).await
    }

    /// Turns a server on or off for the running agent. Off removes its
    /// tools from the catalog at once, refuses calls, and drops the
    /// connection; on makes it eligible for an immediate reconnect.
    pub fn set_enabled(&self, name: &str, enabled: bool) {
        let Some(slot) = self.slot(name) else {
            return;
        };
        let mut state = slot.state.write().expect("slot lock");
        state.enabled = enabled;
        state.retry = None;
        state.failure = None;
        if !enabled {
            state.connection = None;
        }
    }

    /// Drops the connection after a sign-out: the live session must not
    /// keep serving calls on tokens the operator just cleared.
    pub fn signed_out(&self, name: &str) {
        let Some(slot) = self.slot(name) else {
            return;
        };
        let mut state = slot.state.write().expect("slot lock");
        state.connection = None;
        state.retry = None;
        state.failure = Some(Failure {
            status: STATUS_NEEDS_AUTH,
            detail: "signed out; an operator can run /mcp login".to_owned(),
        });
    }

    /// Current health of one server; `None` when the hub does not know it.
    pub fn health(&self, name: &str) -> Option<ServerHealth> {
        Some(self.slot(name)?.health())
    }

    /// Whether the running agent considers this server enabled; unknown
    /// servers read as enabled.
    pub fn is_enabled(&self, name: &str) -> bool {
        self.slot(name)
            .is_none_or(|slot| slot.state.read().expect("slot lock").enabled)
    }

    /// Live clients, for callers that hold them across the agent's life.
    pub fn clients(&self) -> Vec<Arc<Client>> {
        self.all_slots()
            .iter()
            .filter_map(|slot| {
                let state = slot.state.read().expect("slot lock");
                state.connection.as_ref().map(|c| c.client.clone())
            })
            .collect()
    }

    /// Adapters of everything connected right now: the startup snapshot
    /// for `executionMode: "direct"`, whose tool list is fixed at build.
    pub fn snapshot_tools(&self) -> Vec<Arc<dyn agentos_core::Tool>> {
        self.all_slots()
            .iter()
            .flat_map(|slot| {
                let state = slot.state.read().expect("slot lock");
                state
                    .connection
                    .as_ref()
                    .map(|connection| connection.source.tools())
                    .unwrap_or_default()
            })
            .collect()
    }

    /// Starts what the catalog needs (a reconnect that is due, a re-list
    /// after a restart) and waits briefly; whatever is slower continues in
    /// the background.
    async fn refresh(self: &Arc<Self>) {
        let due: Vec<Arc<Slot>> = self
            .all_slots()
            .into_iter()
            .filter(|slot| slot.claim_refresh())
            .collect();
        if due.is_empty() {
            return;
        }
        let deadline = Instant::now() + REFRESH_WAIT;
        let handles: Vec<_> = due
            .into_iter()
            .map(|slot| {
                let workspace = self.workspace.clone();
                tokio::spawn(async move {
                    slot.refresh_connection(&workspace).await;
                    slot.state.write().expect("slot lock").connecting = false;
                })
            })
            .collect();
        for handle in handles {
            let _ = tokio::time::timeout_at(deadline, handle).await;
        }
    }
}

impl Slot {
    fn new(name: String, entry: McpServerEntry) -> Arc<Self> {
        Arc::new(Self {
            name,
            state: RwLock::new(SlotState {
                entry,
                enabled: true,
                connection: None,
                failure: None,
                retry: None,
                connecting: false,
                channel: None,
            }),
            connect_lock: tokio::sync::Mutex::new(()),
        })
    }

    fn health(&self) -> ServerHealth {
        let state = self.state.read().expect("slot lock");
        if !state.enabled {
            return ServerHealth::Disabled;
        }
        // A rejected sign-in outranks a connection object that still exists.
        if let Some(Failure { status, detail }) = &state.failure {
            if *status == STATUS_NEEDS_AUTH {
                return ServerHealth::NeedsAuth(detail.clone());
            }
        }
        match &state.connection {
            Some(connection) if connection.client.is_connected() => ServerHealth::Connected {
                tools: connection.source.len(),
            },
            Some(_) => ServerHealth::Disconnected(
                "connection lost; it reconnects on the next call".to_owned(),
            ),
            None => ServerHealth::Disconnected(
                state
                    .failure
                    .as_ref()
                    .map_or_else(|| "not connected yet".to_owned(), |f| f.detail.clone()),
            ),
        }
    }

    /// Marks this slot as being refreshed when a reconnect is due or its
    /// client restarted under an old catalog.
    fn claim_refresh(&self) -> bool {
        let mut state = self.state.write().expect("slot lock");
        if !state.enabled || state.connecting {
            return false;
        }
        let due = match &state.connection {
            Some(connection) => connection.client.connection_epoch() != connection.epoch,
            None => state
                .retry
                .as_ref()
                .is_none_or(|retry| Instant::now() >= retry.next_attempt),
        };
        if due {
            state.connecting = true;
        }
        due
    }

    /// Connects, or re-lists the tools of a client that reconnected itself.
    async fn refresh_connection(self: &Arc<Self>, workspace: &Path) {
        let existing = {
            let state = self.state.read().expect("slot lock");
            state.connection.as_ref().map(|c| c.client.clone())
        };
        let Some(client) = existing else {
            let _ = self.connect(workspace).await;
            return;
        };
        let _guard = self.connect_lock.lock().await;
        let epoch = client.connection_epoch();
        match client.list_tools().await {
            Ok(descriptors) => {
                let (source, _warnings) = self.source(&client, &descriptors);
                let mut state = self.state.write().expect("slot lock");
                if let Some(connection) = state.connection.as_mut() {
                    if Arc::ptr_eq(&connection.client, &client) {
                        connection.source = Arc::new(source);
                        connection.epoch = epoch;
                        connection.reading = reading(&descriptors);
                    }
                }
            }
            Err(error) => tracing::warn!(
                target: "agentos_mcp",
                server = %self.name,
                %error,
                "re-listing tools after a reconnect failed; keeping the previous catalog"
            ),
        }
    }

    /// One connection attempt, recording its outcome on the slot. Attempts
    /// for one server run one at a time.
    async fn connect(self: &Arc<Self>, workspace: &Path) -> ConnectOutcome {
        let _guard = self.connect_lock.lock().await;
        let (entry, enabled) = {
            let state = self.state.read().expect("slot lock");
            (state.entry.clone(), state.enabled)
        };
        if !enabled {
            return ConnectOutcome::Failed("disabled at runtime".to_owned());
        }
        let outcome = self.try_connect(&entry, workspace).await;
        let mut state = self.state.write().expect("slot lock");
        match outcome {
            Ok((connection, protocol)) => {
                // Toggled off while connecting: the off switch wins.
                if !state.enabled {
                    return ConnectOutcome::Failed("disabled at runtime".to_owned());
                }
                let tools = connection.source.len();
                tracing::info!(target: "agentos_mcp", server = %self.name, tools, "mcp server connected");
                state.connection = Some(connection);
                state.failure = None;
                state.retry = None;
                ConnectOutcome::Connected { tools, protocol }
            }
            Err(failure) => {
                tracing::debug!(target: "agentos_mcp", server = %self.name, detail = %failure.detail, "mcp server connect failed");
                let failures = state.retry.as_ref().map_or(0, |r| r.failures) + 1;
                // A missing sign-in costs no network round trip and clears
                // as soon as a token lands, so it is simply re-checked.
                state.retry = (failure.status != STATUS_NEEDS_AUTH).then(|| Retry {
                    failures,
                    next_attempt: Instant::now() + retry_delay(failures),
                });
                let outcome = if failure.status == STATUS_NEEDS_AUTH {
                    ConnectOutcome::NeedsAuth(failure.detail.clone())
                } else {
                    ConnectOutcome::Failed(failure.detail.clone())
                };
                state.failure = Some(failure);
                outcome
            }
        }
    }

    async fn try_connect(
        self: &Arc<Self>,
        entry: &McpServerEntry,
        workspace: &Path,
    ) -> Result<(Connection, Option<String>), Failure> {
        let unusable = |detail: String| Failure {
            status: STATUS_DISCONNECTED,
            detail,
        };
        let channel = self.state.read().expect("slot lock").channel.clone();
        let mut entry = entry.clone();
        let notices = channel.map(|channel| {
            entry.env.extend(channel.env);
            channel.notices
        });
        let entry = &entry;
        let transport = transport_for(&self.name, entry).map_err(unusable)?;
        let oauth = oauth_runtime_for(&self.name, entry, workspace).map_err(unusable)?;
        let timeout = entry.timeout_ms.map(Duration::from_millis);
        let (client, descriptors) = Client::connect_listening(&transport, oauth, timeout, notices)
            .await
            .map_err(|error| {
                if error.kind() == "needs_auth" {
                    Failure {
                        status: STATUS_NEEDS_AUTH,
                        detail: format!("{error}; an operator can run /mcp login {}", self.name),
                    }
                } else {
                    unusable(error.to_string())
                }
            })?;
        let (source, warnings) = self.source(&client, &descriptors);
        for warning in warnings {
            tracing::warn!(target: "agentos_mcp", "{warning}");
        }
        let protocol = client
            .capabilities()
            .map(|caps| caps.protocol_version)
            .filter(|version| !version.is_empty());
        let epoch = client.connection_epoch();
        Ok((
            Connection {
                client,
                source: Arc::new(source),
                epoch,
                reading: reading(&descriptors),
            },
            protocol,
        ))
    }

    fn source(&self, client: &Arc<Client>, descriptors: &[Value]) -> (ToolSource, Vec<String>) {
        let trust = self.state.read().expect("slot lock").entry.trust_read_only;
        build_source(&self.name, client, descriptors, trust)
    }

    /// Records what a real call learned about this server.
    fn note_call(&self, outcome: &Result<Value, CallFailure>) {
        let mut state = self.state.write().expect("slot lock");
        match outcome {
            Ok(_) => state.failure = None,
            Err(failure) if failure.code == STATUS_NEEDS_AUTH => {
                state.failure = Some(Failure {
                    status: STATUS_NEEDS_AUTH,
                    detail: failure.message.clone(),
                });
            }
            Err(failure)
                if matches!(failure.code.as_str(), "not_delivered" | STATUS_DISCONNECTED) =>
            {
                state.failure = Some(Failure {
                    status: STATUS_DISCONNECTED,
                    detail: failure.message.clone(),
                });
            }
            Err(_) => {}
        }
    }
}

fn retry_delay(failures: u32) -> Duration {
    RETRY_BASE
        .saturating_mul(2u32.saturating_pow(failures.saturating_sub(1)))
        .min(RETRY_MAX)
}

/// Wraps one server's descriptors as bridge entries.
fn build_source(
    name: &str,
    client: &Arc<Client>,
    descriptors: &[Value],
    trust_read_only: bool,
) -> (ToolSource, Vec<String>) {
    let mut entries = Vec::with_capacity(descriptors.len());
    let mut warnings = Vec::new();
    for descriptor in descriptors {
        match McpToolAdapter::from_descriptor(client.clone(), descriptor) {
            Ok(adapter) => {
                let adapter = adapter.trusting_read_only(trust_read_only);
                let raw_tool_name = descriptor
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                entries.push(BridgeEntry {
                    summary: ToolSummary {
                        id: format!("{name}.{raw_tool_name}"),
                        server: name.to_owned(),
                        name: raw_tool_name,
                        description: adapter.description().to_owned(),
                        side_effect: adapter.side_effect(),
                        input_schema: adapter.input_schema().clone(),
                    },
                    tool: Arc::new(adapter),
                });
            }
            Err(e) => warnings.push(format!("mcp server {name}: bad descriptor: {e}")),
        }
    }
    (ToolSource::new(entries), warnings)
}

/// The Code Mode view of the hub, adding the catalog-read refresh.
pub struct HubSource(pub Arc<McpHub>);

#[async_trait::async_trait]
impl McpCapabilitySource for HubSource {
    async fn list(&self) -> Vec<ToolSummary> {
        self.0.refresh().await;
        let mut tools = Vec::new();
        for slot in self.0.all_slots() {
            let source = {
                let state = slot.state.read().expect("slot lock");
                if !state.enabled {
                    continue;
                }
                state.connection.as_ref().map(|c| c.source.clone())
            };
            if let Some(source) = source {
                tools.extend(source.summaries());
            }
        }
        tools
    }

    async fn call(
        &self,
        id: &str,
        arguments: Value,
        ctx: &ToolContext,
    ) -> Result<Value, CallFailure> {
        for slot in self.0.all_slots() {
            let source = {
                let state = slot.state.read().expect("slot lock");
                let source = state.connection.as_ref().map(|c| c.source.clone());
                source.filter(|source| source.contains(id))
            };
            if let Some(source) = source {
                let outcome = source.call(id, arguments, ctx).await;
                slot.note_call(&outcome);
                return outcome;
            }
        }
        // Dropped between the catalog read and this call (toggled off,
        // signed out): report what the catalog would say now.
        let down = self.unavailable().await;
        Err(
            match down
                .iter()
                .find(|d| id.starts_with(&format!("{}.", d.server)))
            {
                Some(down) => CallFailure::new(down.status.clone(), down.detail.clone()),
                None => CallFailure::new("invalid_input", format!("unknown tool id `{id}`")),
            },
        )
    }

    async fn unavailable(&self) -> Vec<ServerAvailability> {
        self.0
            .all_slots()
            .iter()
            .filter_map(|slot| {
                let (status, detail) = match slot.health() {
                    ServerHealth::Connected { .. } => return None,
                    ServerHealth::NeedsAuth(detail) => (STATUS_NEEDS_AUTH, detail),
                    ServerHealth::Disconnected(detail) => (STATUS_DISCONNECTED, detail),
                    ServerHealth::Disabled => {
                        (STATUS_DISABLED, "turned off by an operator".to_owned())
                    }
                };
                Some(ServerAvailability {
                    server: slot.name.clone(),
                    status: status.to_owned(),
                    detail,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_doubles_and_stays_bounded() {
        assert_eq!(retry_delay(1), Duration::from_secs(2));
        assert_eq!(retry_delay(2), Duration::from_secs(4));
        assert_eq!(retry_delay(10), RETRY_MAX);
        assert_eq!(retry_delay(u32::MAX), RETRY_MAX);
    }
}
