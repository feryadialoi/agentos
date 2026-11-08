//! Workflow-level human approvals (§3G).
//!
//! Approvals are durable, auditable records tied to the **exact
//! proposed action** via a SHA-256 fingerprint over the canonical JSON
//! of the action payload. High-impact actions (delivery to the parent
//! branch, external/destructive side effects) park in the store as an
//! [`ApprovalRequest`], emit `ApprovalRequested`, and block the
//! workflow engine until a decision arrives through an
//! [`ApprovalHandler`]. The default handler is **deny** (same
//! default-deny posture as the tool approval engine in agentos-core).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::WorkflowId;
use crate::error::WorkflowError;

/// A high-impact proposed action awaiting (or carrying) a decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    /// The action fingerprint (hex SHA-256 of canonical action JSON).
    pub id: String,
    /// Owning workflow.
    pub workflow_id: WorkflowId,
    /// Action kind: `"deliver"`, `"external"`, or engine-reserved kinds.
    pub action_kind: String,
    /// Exact action payload (branch, commit, command, scope...).
    pub action: serde_json::Value,
    /// When it was requested.
    pub requested_at_ms: u64,
    /// Decision, once made.
    #[serde(default)]
    pub decision: Option<ApprovalDecision>,
}

impl ApprovalRequest {
    /// Builds a fresh request; the fingerprint is derived from
    /// `workflow_id + action_kind + action` — the same action produces
    /// the same fingerprint, making approvals idempotent and
    /// replay-safe.
    pub fn new(
        workflow_id: WorkflowId,
        action_kind: impl Into<String>,
        action: serde_json::Value,
    ) -> Self {
        let action_str = serde_json::to_string(&action).unwrap_or_default();
        let kind = action_kind.into();
        let mut hasher = Sha256::new();
        hasher.update(format!("{workflow_id}:{kind}:{action_str}").as_bytes());
        let id = format!("{:x}", hasher.finalize());
        Self {
            id,
            workflow_id,
            action_kind: kind,
            action,
            requested_at_ms: crate::now_ms(),
            decision: None,
        }
    }
}

/// A durable decision: yes/no, who decided, when.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalDecision {
    pub approved: bool,
    /// Human operator, server authority, or static-policy handle.
    pub authority: String,
    pub at_ms: u64,
    /// Optional operator note (a reject reason from chat or Studio).
    /// Absent on rows written before reasons existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// True when nobody decided: the workflow was cancelled while the
    /// request was parked, and the engine closed it (`approved` is then
    /// `false`). Absent on rows written before cancel outcomes existed,
    /// which read as `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

impl ApprovalDecision {
    /// Authority recorded on a request the engine closed because its
    /// workflow was cancelled.
    pub const CANCELLED_AUTHORITY: &'static str = "workflow-cancelled";

    /// The outcome of a parked request whose workflow was cancelled:
    /// neither approved nor rejected by anyone.
    pub fn cancelled() -> Self {
        Self {
            approved: false,
            authority: Self::CANCELLED_AUTHORITY.into(),
            at_ms: crate::now_ms(),
            reason: Some("workflow cancelled while the approval was pending".into()),
            cancelled: true,
        }
    }
}

/// Where approval decisions come from: a server endpoint, a CLI prompt,
/// or a static policy. Handlers must not be able to *invent* approvals —
/// they only resolve parked ones (store handles the durability).
#[async_trait::async_trait]
pub trait ApprovalHandler: Send + Sync {
    /// Resolve a request. `Ok(true/false)` decides; `Err` leaves the
    /// request parked (engine keeps waiting or escalates on timeout).
    async fn decide(&self, _request: &ApprovalRequest) -> Result<ApprovalDecision, WorkflowError>;
}

/// Default posture: deny everything (nobody is surprised by an
/// unattended approval).
pub struct DenyAllApprovals {
    pub authority: String,
}

impl Default for DenyAllApprovals {
    fn default() -> Self {
        Self {
            authority: "unattended-default-deny".into(),
        }
    }
}

#[async_trait::async_trait]
impl ApprovalHandler for DenyAllApprovals {
    async fn decide(&self, _request: &ApprovalRequest) -> Result<ApprovalDecision, WorkflowError> {
        Ok(ApprovalDecision {
            approved: false,
            authority: self.authority.clone(),
            at_ms: crate::now_ms(),
            reason: None,
            cancelled: false,
        })
    }
}

/// Static pre-authorization: always approve actions matching a predicate
/// (used by offline tests and headless CI with explicit opt-in).
pub struct StaticApprovalStore {
    authority: String,
    always_approve: bool,
}

impl StaticApprovalStore {
    /// Approve-all handler for tests/CI opt-in.
    pub fn approve_all() -> Self {
        Self {
            authority: "static:approve-all".into(),
            always_approve: true,
        }
    }

    /// Deny-all handle (same posture as [`DenyAllApprovals`]).
    pub fn deny_all() -> Self {
        Self {
            authority: "static:deny-all".into(),
            always_approve: false,
        }
    }
}

#[async_trait::async_trait]
impl ApprovalHandler for StaticApprovalStore {
    async fn decide(&self, _request: &ApprovalRequest) -> Result<ApprovalDecision, WorkflowError> {
        Ok(ApprovalDecision {
            approved: self.always_approve,
            authority: self.authority.clone(),
            at_ms: crate::now_ms(),
            reason: None,
            cancelled: false,
        })
    }
}

/// Approval authority that asks an operator out-of-band: the engine
/// parks the request and polls the store until a decision arrives
/// (server mode: the operator answers over HTTP). Resolution keys off
/// the request's own workflow id — no external binding needed.
pub struct PollingApprovals {
    pub store: std::sync::Arc<dyn crate::store::WorkflowStore>,
    /// Poll interval for the parked decision.
    pub poll: std::time::Duration,
}

#[async_trait::async_trait]
impl ApprovalHandler for PollingApprovals {
    async fn decide(&self, request: &ApprovalRequest) -> Result<ApprovalDecision, WorkflowError> {
        loop {
            let record = self
                .store
                .get_approval(&request.workflow_id, &request.id)
                .await?;
            if let Some(record) = record {
                if let Some(decision) = &record.decision {
                    return Ok(decision.clone());
                }
            }
            tokio::time::sleep(self.poll).await;
        }
    }
}

/// Computes an action fingerprint without materializing a request
/// (server endpoints authorize against this).
pub fn fingerprint(
    workflow_id: &WorkflowId,
    action_kind: &str,
    action: &serde_json::Value,
) -> String {
    ApprovalRequest::new(workflow_id.clone(), action_kind, action.clone()).id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fingerprints_are_action_exact_and_stable() {
        let wf = WorkflowId("wf-1".into());
        let action = serde_json::json!({"branch": "main", "commit": "abc"});
        let a = ApprovalRequest::new(wf.clone(), "deliver", action.clone());
        let b = ApprovalRequest::new(wf.clone(), "deliver", action.clone());
        assert_eq!(a.id, b.id, "exact same action = same fingerprint");
        let tampered =
            ApprovalRequest::new(wf.clone(), "deliver", serde_json::json!({"branch":"dev"}));
        assert_ne!(
            a.id, tampered.id,
            "different action = different fingerprint"
        );
        let external = ApprovalRequest::new(wf, "external", action);
        assert_ne!(a.id, external.id, "different kind = different fingerprint");
    }

    #[test]
    fn decisions_without_a_reason_still_read_and_omit_it() {
        // Rows written before reasons existed carry no `reason` key.
        let old: ApprovalDecision =
            serde_json::from_str(r#"{"approved":false,"authority":"operator","atMs":7}"#)
                .expect("old row");
        assert_eq!(old.reason, None);
        assert!(
            !serde_json::to_string(&old)
                .expect("json")
                .contains("reason")
        );
        let noted = ApprovalDecision {
            reason: Some("wrong branch".into()),
            ..old
        };
        let json = serde_json::to_string(&noted).expect("json");
        assert!(json.contains(r#""reason":"wrong branch""#), "{json}");
    }

    #[test]
    fn cancelled_outcome_round_trips_and_old_rows_read_as_decided() {
        // Rows written before cancel outcomes existed carry no
        // `cancelled` key and stay ordinary decisions.
        let old: ApprovalDecision =
            serde_json::from_str(r#"{"approved":true,"authority":"operator","atMs":7}"#)
                .expect("old row");
        assert!(!old.cancelled);
        assert!(
            !serde_json::to_string(&old)
                .expect("json")
                .contains("cancelled")
        );
        let closed = ApprovalDecision::cancelled();
        assert!(closed.cancelled && !closed.approved);
        assert_eq!(closed.authority, ApprovalDecision::CANCELLED_AUTHORITY);
        let json = serde_json::to_string(&closed).expect("json");
        assert!(json.contains(r#""cancelled":true"#), "{json}");
        let back: ApprovalDecision = serde_json::from_str(&json).expect("read back");
        assert_eq!(back, closed);
    }

    #[tokio::test]
    async fn default_is_deny() {
        let wf = WorkflowId("wf-2".into());
        let request = ApprovalRequest::new(wf, "deliver", serde_json::json!({}));
        let handler: DenyAllApprovals = DenyAllApprovals::default();
        let decision = handler.decide(&request).await.expect("decide");
        assert!(!decision.approved);
        let deny = StaticApprovalStore::deny_all();
        assert!(!deny.decide(&request).await.expect("decide").approved);
        assert!(
            StaticApprovalStore::approve_all()
                .decide(&request)
                .await
                .expect("decide")
                .approved
        );
    }

    #[tokio::test]
    async fn polling_resolves_decisions_from_store() {
        let wf = WorkflowId("wf-3".into());
        let store: std::sync::Arc<dyn crate::store::WorkflowStore> =
            std::sync::Arc::new(crate::store::MemoryWorkflowStore::new());
        let plan = crate::plan::WorkflowPlan::parse(
            r#"{"goal":"g","tasks":[{"id":"t1","title":"T","description":"d","role":"dev","acceptanceCriteria":["c"]}]}"#,
        )
        .expect("plan");
        let team = crate::spec::TeamConfig::parse(
            r#"{"name":"t","agents":[{"name":"dev","role":"dev"}]}"#,
        )
        .expect("team");
        store
            .create_workflow(&crate::store::WorkflowRecord::new(
                wf.clone(),
                plan,
                team,
                crate::now_ms(),
            ))
            .await
            .expect("create");
        let request = ApprovalRequest::new(wf.clone(), "deliver", serde_json::json!({}));
        store
            .upsert_approval(&request)
            .await
            .expect("upsert request");
        let decide = {
            let store = store.clone();
            let request = request.clone();
            tokio::spawn(async move {
                let handler = PollingApprovals {
                    store,
                    poll: std::time::Duration::from_millis(5),
                };
                handler.decide(&request).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        store
            .decide_approval(
                &wf,
                &request.id,
                &ApprovalDecision {
                    approved: true,
                    authority: "operator".into(),
                    at_ms: crate::now_ms(),
                    reason: None,
                    cancelled: false,
                },
            )
            .await
            .expect("store decision");
        let got = decide.await.expect("join").expect("decide from store");
        assert!(got.approved);
        assert_eq!(got.authority, "operator");
    }
}
