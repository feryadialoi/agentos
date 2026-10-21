//! Built-in permission policies and approval handlers.
//!
//! Policy (classification) is separate from mechanism (approval): a policy
//! decides per tool call, and an approval handler resolves `ask` decisions.
//! Both are user-replaceable.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;

pub use agentos_core::permission::Decision;
use agentos_core::permission::{ApprovalHandler, PermissionPolicy, PermissionRequest};

/// Default policy: allow read-only tools, ask for everything else
/// (workspace mutation, external processes, network).
pub struct SideEffectPolicy;

#[async_trait]
impl PermissionPolicy for SideEffectPolicy {
    async fn evaluate(&self, request: &PermissionRequest) -> Decision {
        if request.side_effect.requires_approval_default() {
            Decision::Ask
        } else {
            Decision::Allow
        }
    }
}

/// Wraps a base policy with per-tool overrides, checked first.
pub struct MapPolicy {
    overrides: HashMap<String, Decision>,
    fallback: Arc<dyn PermissionPolicy>,
}

impl MapPolicy {
    pub fn new(overrides: HashMap<String, Decision>, fallback: Arc<dyn PermissionPolicy>) -> Self {
        Self {
            overrides,
            fallback,
        }
    }
}

#[async_trait]
impl PermissionPolicy for MapPolicy {
    async fn evaluate(&self, request: &PermissionRequest) -> Decision {
        if let Some(decision) = self.overrides.get(&request.tool) {
            return *decision;
        }
        self.fallback.evaluate(request).await
    }
}

/// Static deny-all policy: no tool runs that is not explicitly allowed
/// elsewhere.
pub struct DenyAll;

#[async_trait]
impl PermissionPolicy for DenyAll {
    async fn evaluate(&self, _request: &PermissionRequest) -> Decision {
        Decision::Deny
    }
}

/// Static allow-all policy. Intended for explicit opt-in configurations
/// (trusted development); never used implicitly.
pub struct AllowAll;

#[async_trait]
impl PermissionPolicy for AllowAll {
    async fn evaluate(&self, _request: &PermissionRequest) -> Decision {
        Decision::Allow
    }
}

/// Approval handler approval choice (unchanged alias kept below).
pub enum ApprovalChoice {
    /// Approve everything (interactive/trusted-development use only).
    AutoApprove,
    /// Deny everything; the safe default for unattended agents.
    DenyAll,
}

#[async_trait]
impl ApprovalHandler for ApprovalChoice {
    async fn request_approval(&self, _request: &PermissionRequest) -> bool {
        matches!(self, ApprovalChoice::AutoApprove)
    }
}

/// Session-scoped approvals: a granted permission for the same tool with
/// the same canonical arguments is remembered for the lifetime of the
/// handler, so interactive runs do not re-prompt identical operations.
///
/// Scope is per-handler instance (typically per run/session), never global,
/// and never crosses processes. Denials are not cached.
pub struct CachingApproval {
    inner: Arc<dyn ApprovalHandler>,
    cache: tokio::sync::Mutex<std::collections::HashSet<String>>,
}

impl CachingApproval {
    /// Wraps `inner`; cache lives as long as this handler.
    pub fn new(inner: Arc<dyn ApprovalHandler>) -> Self {
        Self {
            inner,
            cache: tokio::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    fn cache_key(request: &PermissionRequest) -> String {
        // Canonical JSON keeps array ordering; two identical requests hash
        // identically, two different arguments do not collide sensibly.
        format!(
            "{}::{}",
            request.tool,
            serde_json::to_string(&request.input).unwrap_or_default()
        )
    }
}

#[async_trait]
impl ApprovalHandler for CachingApproval {
    async fn request_approval(&self, request: &PermissionRequest) -> bool {
        let key = Self::cache_key(request);
        {
            let cache = self.cache.lock().await;
            if cache.contains(&key) {
                return true;
            }
        }
        if self.inner.request_approval(request).await {
            self.cache.lock().await.insert(key);
            true
        } else {
            false
        }
    }
}
