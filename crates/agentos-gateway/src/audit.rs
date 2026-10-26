//! Gateway audit metadata. The record covers the messaging surface
//! (provider, installation, conversation, external user, parsed
//! intent, authorization, confirmation, execution result). Raw
//! conversation content is never retained here — AgentOS conventions
//! (bounded diagnostic ring, redaction, retention sweep) apply.

use async_trait::async_trait;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GatewayAuditRecord {
    pub provider: String,
    pub installation_id: String,
    pub scope_id: Option<String>,
    pub channel_id: String,
    pub thread_id: Option<String>,
    pub external_user_id: String,
    /// Resolved AgentOS principal; `None` when binding failed.
    pub principal: Option<String>,
    /// Typed command name (never the raw text).
    pub command: String,
    /// Optional resource target (`workflow_id`).
    pub target: Option<String>,
    pub authorized: bool,
    /// Execution outcome summary (safe to log).
    pub result: String,
    pub identity_version: Option<String>,
    pub idempotency_key: String,
    pub correlation_id: String,
    pub ts_ms: u64,
}

/// Where gateway audit metadata goes. AgentOS implementations append
/// to the server audit log (category `gateway`); replay/dedup info is
/// embedded in `result`.
#[async_trait]
pub trait GatewayAudit: Send + Sync {
    async fn record(&self, record: &GatewayAuditRecord);
}

/// No-op sink (library default; the server always wires a real sink).
#[derive(Debug, Clone, Copy, Default)]
pub struct NullAudit;

#[async_trait]
impl GatewayAudit for NullAudit {
    async fn record(&self, _record: &GatewayAuditRecord) {}
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}
