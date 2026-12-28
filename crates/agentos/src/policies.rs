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
/// (workspace mutation, external processes, network). A `shell` command that
/// only reads (`df`, `du | sort`, `systemctl status`) is allowed like a
/// read-only tool, the way a terminal agent runs those without asking; the
/// gateway still puts a card on it for anyone but an operator.
pub struct SideEffectPolicy;

#[async_trait]
impl PermissionPolicy for SideEffectPolicy {
    async fn evaluate(&self, request: &PermissionRequest) -> Decision {
        let read_only_shell = request.tool == "shell"
            && request
                .input
                .get("command")
                .or_else(|| request.input.get("cmd"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(agentos_tools::command_risk::is_read_only);
        if read_only_shell {
            Decision::Allow
        } else if request.side_effect.requires_approval_default() {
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

/// The session policy for built-in tools: the `permissions.default` class
/// behavior plus per-tool overrides.
///
/// Under `ask`, read-only tools run and everything else asks, decided by each
/// tool's side-effect class, so a new read-only tool cannot raise cards.
///
/// The Code Mode tools stay out of it unless an operator names them: a script
/// reaches nothing except through the MCP gate, which decides per inner tool id
/// (ADR 0037). An outer ask would only prompt twice for the same call.
pub fn session_policy(
    default: Decision,
    tool_permissions: &HashMap<String, Decision>,
) -> Arc<dyn PermissionPolicy> {
    let mut overrides = tool_permissions.clone();
    for tool in [
        agentos_codemode::tools::EXECUTE_TOOL_NAME,
        agentos_codemode::tools::DISCOVER_TOOL_NAME,
    ] {
        overrides.entry(tool.to_owned()).or_insert(Decision::Allow);
    }
    let base: Arc<dyn PermissionPolicy> = match default {
        Decision::Allow => Arc::new(AllowAll),
        Decision::Deny => Arc::new(DenyAll),
        Decision::Ask => Arc::new(SideEffectPolicy),
    };
    Arc::new(MapPolicy::new(overrides, base))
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

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_core::SideEffect;

    async fn decide(policy: &Arc<dyn PermissionPolicy>, tool: &str, class: SideEffect) -> Decision {
        policy
            .evaluate(&PermissionRequest {
                tool: tool.to_owned(),
                input: serde_json::json!({}),
                side_effect: class,
                workspace: None,
                after_interruption: false,
                call_id: None,
            })
            .await
    }

    #[tokio::test]
    async fn ask_default_decides_built_ins_by_side_effect_class() {
        let policy = session_policy(Decision::Ask, &HashMap::new());
        for read_only in ["read_file", "git_status", "git_diff", "load_skill", "kb_x"] {
            assert_eq!(
                decide(&policy, read_only, SideEffect::ReadOnly).await,
                Decision::Allow,
                "{read_only} must not raise a card"
            );
        }
        assert_eq!(
            decide(&policy, "shell", SideEffect::ExternalProcess).await,
            Decision::Ask
        );
        assert_eq!(
            decide(&policy, "write_file", SideEffect::MutatesWorkspace).await,
            Decision::Ask
        );
    }

    #[tokio::test]
    async fn code_mode_tools_skip_the_outer_ask_under_every_default() {
        for default in [Decision::Ask, Decision::Allow, Decision::Deny] {
            let policy = session_policy(default, &HashMap::new());
            assert_eq!(
                decide(&policy, "mcp_execute", SideEffect::ExternalProcess).await,
                Decision::Allow
            );
            assert_eq!(
                decide(&policy, "mcp_discover", SideEffect::ReadOnly).await,
                Decision::Allow
            );
        }
    }

    #[tokio::test]
    async fn operator_rules_on_built_ins_and_the_runner_are_honored() {
        let rules = HashMap::from([
            ("mcp_execute".to_owned(), Decision::Deny),
            ("shell".to_owned(), Decision::Allow),
            ("read_file".to_owned(), Decision::Ask),
        ]);
        let policy = session_policy(Decision::Ask, &rules);
        assert_eq!(
            decide(&policy, "mcp_execute", SideEffect::ExternalProcess).await,
            Decision::Deny
        );
        assert_eq!(
            decide(&policy, "shell", SideEffect::ExternalProcess).await,
            Decision::Allow
        );
        assert_eq!(
            decide(&policy, "read_file", SideEffect::ReadOnly).await,
            Decision::Ask
        );
    }
}
