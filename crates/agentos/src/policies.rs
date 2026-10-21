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

/// Approval handlers as explicit choices.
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
