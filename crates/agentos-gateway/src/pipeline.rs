//! Gateway processing pipeline. Every inbound command flows through:
//!
//! 1. idempotency check (provider retries must not duplicate commands)
//! 2. principal resolution + command-specific authorization
//! 3. execution through [`WorkflowActions`] (the only AgentOS surface)
//! 4. channel-agnostic rendering as the active identity
//! 5. audit metadata
//!
//! Identity degradation changes presentation only: authorization is
//! always evaluated, and AgentOS always executes the command.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::actions::{McpActions, SkillActions, WorkflowActions};
use crate::audit::{GatewayAudit, GatewayAuditRecord, now_ms};
use crate::authorize::{AuthorizationDecision, AuthorizationService};
use crate::domain::{InboundCommand, MessageKind, OutboundMessage, Severity};
use crate::error::GatewayError;
use crate::i18n::Catalog;
use crate::identity::IdentitySource;
use crate::render;

/// What processing an inbound command produced.
#[derive(Debug, Clone)]
pub enum GatewayOutcome {
    /// A rendered reply for the interaction.
    Reply(Box<OutboundMessage>),
    /// Matches a recent in-flight command; nothing re-executed.
    Duplicate,
    /// Command refused before execution (safe reason to render).
    Rejected(String),
}

/// Bounded recent-key cache for duplicate detection. Phase 1 is
/// in-memory (restarting the gateway clears it); the durable form
/// lands in the platform phase without changing the API.
#[derive(Debug)]
pub struct InboundDedup {
    keys: Mutex<(HashMap<String, Instant>, VecDeque<String>)>,
    window: Duration,
    capacity: usize,
}

impl InboundDedup {
    pub fn new(window: Duration, capacity: usize) -> Self {
        Self {
            keys: Mutex::new((HashMap::new(), VecDeque::new())),
            window,
            capacity: capacity.max(1),
        }
    }

    /// Registers a fresh execution window for a key if it is new.
    /// `true` → first sighting, run the command; `false` → duplicate.
    pub fn register(&self, key: &str) -> bool {
        let mut keys = self.keys.lock().expect("dedup");
        let now = Instant::now();
        let (map, order) = &mut *keys;
        if map
            .get(key)
            .is_some_and(|seen| now.duration_since(*seen) < self.window)
        {
            return false;
        }
        map.insert(key.to_owned(), now);
        order.push_back(key.to_owned());
        while order.len() > self.capacity {
            if let Some(evicted) = order.pop_front() {
                map.remove(&evicted);
            }
        }
        true
    }
}

impl Default for InboundDedup {
    fn default() -> Self {
        Self::new(Duration::from_secs(30), 4096)
    }
}

/// Shortcut for [`GatewayCoreBuilder::new`].
impl GatewayCore {
    pub fn builder() -> GatewayCoreBuilder {
        GatewayCoreBuilder::new()
    }
}

pub struct GatewayCore {
    pub authorizer: Arc<dyn AuthorizationService>,
    pub identity: Arc<dyn IdentitySource>,
    pub actions: Arc<dyn WorkflowActions>,
    pub mcp: Arc<dyn McpActions>,
    pub skills: Arc<dyn SkillActions>,
    pub audit: Arc<dyn GatewayAudit>,
    pub dedup: InboundDedup,
    /// Message catalog every reply renders through (ADR 0039).
    pub catalog: Arc<Catalog>,
}

impl Default for GatewayCore {
    fn default() -> Self {
        let catalog: Arc<Catalog> = Arc::default();
        Self {
            authorizer: Arc::new(crate::authorize::DenyAll),
            identity: Arc::new(crate::identity::NeutralIdentitySource),
            actions: Arc::new(actions_stub::DenyAllActions::new(catalog.clone())),
            mcp: Arc::new(actions_stub::DenyAllMcp::new(catalog.clone())),
            skills: Arc::new(actions_stub::NoSkills),
            audit: Arc::new(crate::audit::NullAudit),
            dedup: InboundDedup::default(),
            catalog,
        }
    }
}

/// Grouped constructor so a missing port fails at build time, not at
/// the first interaction.
#[derive(Default)]
pub struct GatewayCoreBuilder {
    authorizer: Option<Arc<dyn AuthorizationService>>,
    identity: Option<Arc<dyn IdentitySource>>,
    actions: Option<Arc<dyn WorkflowActions>>,
    mcp: Option<Arc<dyn McpActions>>,
    skills: Option<Arc<dyn SkillActions>>,
    audit: Option<Arc<dyn GatewayAudit>>,
    dedup: Option<InboundDedup>,
    catalog: Option<Arc<Catalog>>,
}

impl GatewayCoreBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn authorizer(mut self, value: Arc<dyn AuthorizationService>) -> Self {
        self.authorizer = Some(value);
        self
    }
    pub fn identity(mut self, value: Arc<dyn IdentitySource>) -> Self {
        self.identity = Some(value);
        self
    }
    pub fn actions(mut self, value: Arc<dyn WorkflowActions>) -> Self {
        self.actions = Some(value);
        self
    }
    pub fn mcp_actions(mut self, value: Arc<dyn McpActions>) -> Self {
        self.mcp = Some(value);
        self
    }
    pub fn skill_actions(mut self, value: Arc<dyn SkillActions>) -> Self {
        self.skills = Some(value);
        self
    }
    pub fn audit(mut self, value: Arc<dyn GatewayAudit>) -> Self {
        self.audit = Some(value);
        self
    }
    pub fn dedup(mut self, value: InboundDedup) -> Self {
        self.dedup = Some(value);
        self
    }
    /// Optional: the English catalog with no overrides when unset.
    pub fn catalog(mut self, value: Arc<Catalog>) -> Self {
        self.catalog = Some(value);
        self
    }

    pub fn build(self) -> Result<GatewayCore, GatewayError> {
        let catalog = self.catalog.unwrap_or_default();
        Ok(GatewayCore {
            authorizer: self
                .authorizer
                .ok_or_else(|| GatewayError::Invalid("authorizer port missing".into()))?,
            identity: self
                .identity
                .ok_or_else(|| GatewayError::Invalid("identity port missing".into()))?,
            actions: self
                .actions
                .ok_or_else(|| GatewayError::Invalid("workflow actions port missing".into()))?,
            mcp: self
                .mcp
                .unwrap_or_else(|| Arc::new(actions_stub::DenyAllMcp::new(catalog.clone()))),
            skills: self
                .skills
                .unwrap_or_else(|| Arc::new(actions_stub::NoSkills)),
            audit: self
                .audit
                .ok_or_else(|| GatewayError::Invalid("audit port missing".into()))?,
            dedup: self.dedup.unwrap_or_default(),
            catalog,
        })
    }
}

impl GatewayCore {
    /// Processes one inbound command end to end.
    pub async fn handle(
        &self,
        inbound: InboundCommand,
        degraded_upstream: bool,
    ) -> Result<GatewayOutcome, GatewayError> {
        if !self.dedup.register(&inbound.idempotency_key) {
            return Ok(GatewayOutcome::Duplicate);
        }

        // Preserve only identity- and policy-safe audit fields.
        let mut record = GatewayAuditRecord {
            provider: format!("{:?}", inbound.principal.provider).to_lowercase(),
            installation_id: inbound.principal.installation_id.clone(),
            scope_id: inbound.conversation.scope_id.clone(),
            channel_id: inbound.conversation.channel_id.clone(),
            thread_id: inbound.conversation.thread_id.clone(),
            external_user_id: inbound.principal.external_user_id.clone(),
            principal: None,
            command: inbound.command.name().into(),
            target: inbound.command.target().map(str::to_string),
            authorized: false,
            result: String::new(),
            identity_version: None,
            idempotency_key: inbound.idempotency_key.clone(),
            correlation_id: inbound.correlation_id.clone(),
            ts_ms: now_ms(),
        };

        // 1. Bind the external identity onto an AgentOS principal.
        let principal = match self.authorizer.resolve_principal(&inbound.principal).await {
            Ok(AuthorizationDecision::Allowed(principal)) => principal,
            Ok(AuthorizationDecision::Denied(reason)) => {
                record.result = format!("denied: {reason}");
                self.audit.record(&record).await;
                return Ok(GatewayOutcome::Rejected(reason));
            }
            Err(error) => {
                record.result = format!("binding error: {error}");
                self.audit.record(&record).await;
                return Err(error);
            }
        };
        record.principal = Some(principal.clone());
        record.identity_version = Some(self.identity.snapshot().version.clone());

        // 2. Command-specific authorization for this conversation.
        if let Err(error) = self
            .authorizer
            .authorize(&principal, &inbound.conversation, &inbound.command)
            .await
        {
            record.result = format!("unauthorized: {error}");
            self.audit.record(&record).await;
            return Ok(GatewayOutcome::Rejected(self.catalog.error_text(&error)));
        }
        record.authorized = true;

        // 3. Execute; failures render as exact, safe error replies.
        let outcome = self.execute(&inbound, degraded_upstream).await;
        let (reply, result) = match &outcome {
            Ok(message) => (message.clone(), format!("ok: {}", message.kind.name())),
            Err(error) => (
                render::render_error(
                    &self.catalog,
                    &inbound.conversation,
                    &self.identity.snapshot(),
                    &self.catalog.text("error.command_failed"),
                    &self.catalog.error_text(error),
                ),
                format!("error: {error}"),
            ),
        };
        record.result = result;
        self.audit.record(&record).await;
        Ok(GatewayOutcome::Reply(Box::new(reply)))
    }

    async fn execute(
        &self,
        inbound: &InboundCommand,
        degraded_upstream: bool,
    ) -> Result<OutboundMessage, GatewayError> {
        let conversation = inbound.conversation.clone();
        match &inbound.command {
            crate::domain::GatewayCommand::Status => {
                let report = self.actions.status().await?;
                Ok(render::render_status(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    &report,
                    degraded_upstream,
                ))
            }
            crate::domain::GatewayCommand::ListWorkflows { limit } => {
                let workflows = self.actions.list_workflows((*limit).clamp(1, 25)).await?;
                Ok(render::render_workflows(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    &workflows,
                ))
            }
            crate::domain::GatewayCommand::GetWorkflow { workflow_id } => {
                let detail = self.actions.get_workflow(workflow_id).await?;
                Ok(render::render_workflow(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    &detail,
                ))
            }
            crate::domain::GatewayCommand::ListApprovals { workflow_id } => {
                let approvals = self.actions.list_approvals(workflow_id.as_deref()).await?;
                Ok(render::render_approvals(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    &approvals,
                ))
            }
            crate::domain::GatewayCommand::McpList => {
                let servers = self.mcp.list_servers().await?;
                Ok(render::render_mcp_list(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    &servers,
                ))
            }
            crate::domain::GatewayCommand::McpStatus { server } => {
                let summary = self.mcp.server_status(server).await?;
                Ok(render::render_mcp_server(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    &summary,
                ))
            }
            crate::domain::GatewayCommand::McpTools { server } => {
                let tools = self.mcp.server_tools(server).await?;
                Ok(render::render_mcp_tools(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    server,
                    &tools,
                ))
            }
            crate::domain::GatewayCommand::McpReconnect { server } => {
                let summary = self.mcp.reconnect(server).await?;
                Ok(render::render_mcp_server(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    &summary,
                ))
            }
            crate::domain::GatewayCommand::McpToggle { server } => {
                // The flip itself goes through the confirmation button,
                // never the slash command; this renders the prompt.
                let (summary, actions) = self.mcp.toggle_confirm(server).await?;
                Ok(render::render_mcp_toggle_confirm(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    &summary,
                    actions,
                ))
            }
            crate::domain::GatewayCommand::McpLogin { server } => {
                let url = self.mcp.login_url(server).await?;
                Ok(render::render_mcp_login(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    server,
                    &url,
                ))
            }
            crate::domain::GatewayCommand::McpLogout { server } => {
                let summary = self.mcp.logout(server).await?;
                Ok(render::render_mcp_server(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    &summary,
                ))
            }
            crate::domain::GatewayCommand::ListSkills { filter, page } => {
                let catalog = self.skills.list_skills().await?;
                Ok(render::render_skills(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    &catalog,
                    filter.as_deref(),
                    *page,
                ))
            }
            crate::domain::GatewayCommand::CancelWorkflow { workflow_id } => {
                // Preview only: the confirm button cancels, after its own
                // click-time authorization.
                let preview = self.actions.cancel_preview(workflow_id).await?;
                Ok(render::render_cancel_preview(
                    &self.catalog,
                    &conversation,
                    &self.identity.snapshot(),
                    &preview,
                ))
            }
        }
    }
}

/// Renders a duplicate notice for providers that re-delivered a
/// command inside the dedup window (already answered as Duplicate).
pub fn duplicate_notice(
    catalog: &Catalog,
    conversation: &crate::domain::ConversationAddress,
) -> crate::domain::OutboundMessage {
    use crate::domain::OutboundMessage;
    OutboundMessage {
        conversation: conversation.clone(),
        kind: MessageKind::Notice,
        severity: Severity::Information,
        title: Some(catalog.text("duplicate.title")),
        body: catalog.text("duplicate.body"),
        fields: Vec::new(),
        actions: Vec::new(),
        link: None,
        replaces: None,
        reply_to: None,
    }
}

mod actions_stub {
    use std::sync::Arc;

    use async_trait::async_trait;

    use crate::actions::{
        ApprovalSummary, LinkKind, McpActions, McpServerSummary, McpToolSummary, SkillActions,
        SkillCatalog, StatusReport, WorkflowActions, WorkflowDetail, WorkflowSummary,
    };
    use crate::domain::MessageAction;
    use crate::error::GatewayError;
    use crate::i18n::Catalog;

    /// Actions for the deny-all default core; never actually called. The
    /// refusal text comes from the core's catalog like every other reply.
    #[derive(Debug, Clone, Default)]
    pub struct DenyAllActions {
        catalog: Arc<Catalog>,
    }

    impl DenyAllActions {
        pub fn new(catalog: Arc<Catalog>) -> Self {
            Self { catalog }
        }

        fn unconfigured(&self) -> GatewayError {
            GatewayError::Unauthorized(self.catalog.text("port.workflow.unconfigured"))
        }
    }

    #[async_trait]
    impl WorkflowActions for DenyAllActions {
        async fn status(&self) -> Result<StatusReport, GatewayError> {
            Err(self.unconfigured())
        }
        async fn list_workflows(
            &self,
            _limit: usize,
        ) -> Result<Vec<WorkflowSummary>, GatewayError> {
            Err(self.unconfigured())
        }
        async fn get_workflow(&self, _workflow_id: &str) -> Result<WorkflowDetail, GatewayError> {
            Err(self.unconfigured())
        }
        async fn list_approvals(
            &self,
            _workflow_id: Option<&str>,
        ) -> Result<Vec<ApprovalSummary>, GatewayError> {
            Err(self.unconfigured())
        }
        async fn studio_link(&self, _kind: LinkKind, _target: &str) -> Option<String> {
            None
        }
    }

    /// Deployments without a skills port have an empty catalog.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct NoSkills;

    #[async_trait]
    impl SkillActions for NoSkills {
        async fn list_skills(&self) -> Result<SkillCatalog, GatewayError> {
            Ok(SkillCatalog::default())
        }
    }

    /// MCP actions for the deny-all default core; never actually called.
    #[derive(Debug, Clone, Default)]
    pub struct DenyAllMcp {
        catalog: Arc<Catalog>,
    }

    impl DenyAllMcp {
        pub fn new(catalog: Arc<Catalog>) -> Self {
            Self { catalog }
        }

        fn unconfigured(&self) -> GatewayError {
            GatewayError::Unauthorized(self.catalog.text("port.mcp.unconfigured"))
        }
    }

    #[async_trait]
    impl McpActions for DenyAllMcp {
        async fn list_servers(&self) -> Result<Vec<McpServerSummary>, GatewayError> {
            Err(self.unconfigured())
        }
        async fn server_status(&self, _name: &str) -> Result<McpServerSummary, GatewayError> {
            Err(self.unconfigured())
        }
        async fn server_tools(&self, _name: &str) -> Result<Vec<McpToolSummary>, GatewayError> {
            Err(self.unconfigured())
        }
        async fn reconnect(&self, _name: &str) -> Result<McpServerSummary, GatewayError> {
            Err(self.unconfigured())
        }
        async fn toggle_confirm(
            &self,
            _name: &str,
        ) -> Result<(McpServerSummary, Vec<MessageAction>), GatewayError> {
            Err(self.unconfigured())
        }
        async fn logout(&self, _name: &str) -> Result<McpServerSummary, GatewayError> {
            Err(self.unconfigured())
        }
        async fn login_url(&self, _name: &str) -> Result<String, GatewayError> {
            Err(self.unconfigured())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::*;
    use crate::audit::NullAudit;
    use crate::authorize::{BindingTable, DenyAll};
    use crate::domain::{ConversationAddress, ExternalPrincipal, GatewayCommand, MessageProvider};
    use crate::identity::IdentitySnapshot;

    use async_trait::async_trait;

    fn conversation() -> ConversationAddress {
        ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: "inst".into(),
            scope_id: Some("guild".into()),
            channel_id: "chan".into(),
            thread_id: None,
        }
    }

    /// Read-only actions fixture over a small fixed dataset.
    struct StaticActions;

    #[async_trait]
    impl WorkflowActions for StaticActions {
        async fn status(&self) -> Result<StatusReport, GatewayError> {
            Ok(StatusReport {
                workflows_total: 1,
                active_count: 1,
                failed_count: 0,
                blocked_count: 0,
                pending_approvals: 0,
                providers: None,
                tokens_today: None,
            })
        }
        async fn list_workflows(
            &self,
            _limit: usize,
        ) -> Result<Vec<WorkflowSummary>, GatewayError> {
            Ok(vec![WorkflowSummary {
                id: "wf-abc".into(),
                goal: "mission".into(),
                phase: "Execution".into(),
                tasks_completed: 1,
                tasks_total: 2,
                tasks_failed: 0,
                blocked_reason: None,
                started_ms: 0,
            }])
        }
        async fn get_workflow(&self, _workflow_id: &str) -> Result<WorkflowDetail, GatewayError> {
            Ok(WorkflowDetail {
                summary: WorkflowSummary {
                    id: "wf-abc".into(),
                    goal: "mission".into(),
                    phase: "Execution".into(),
                    tasks_completed: 1,
                    tasks_total: 2,
                    tasks_failed: 0,
                    blocked_reason: None,
                    started_ms: 0,
                },
                tasks: vec![TaskSummary {
                    id: "t1".into(),
                    title: "step".into(),
                    state: "completed".into(),
                    assigned_to: None,
                    attempts: 1,
                    detail: None,
                }],
            })
        }
        async fn list_approvals(
            &self,
            _workflow_id: Option<&str>,
        ) -> Result<Vec<ApprovalSummary>, GatewayError> {
            Ok(Vec::new())
        }
        async fn studio_link(&self, _kind: LinkKind, _target: &str) -> Option<String> {
            None
        }
    }

    fn core() -> GatewayCore {
        let mut table = BindingTable::new();
        table.bind_user("Discord/inst:4242", "principal-a");
        GatewayCore {
            authorizer: Arc::new(table),
            identity: Arc::new(crate::identity::NeutralIdentitySource),
            actions: Arc::new(StaticActions),
            mcp: Arc::new(actions_stub::DenyAllMcp::default()),
            skills: Arc::new(actions_stub::NoSkills),
            audit: Arc::new(NullAudit),
            dedup: InboundDedup::default(),
            catalog: Arc::default(),
        }
    }

    fn inbound(key: &str, command: GatewayCommand) -> InboundCommand {
        InboundCommand {
            principal: ExternalPrincipal {
                provider: MessageProvider::Discord,
                installation_id: "inst".into(),
                external_user_id: "4242".into(),
            },
            conversation: conversation(),
            command,
            idempotency_key: key.into(),
            correlation_id: format!("corr-{key}"),
        }
    }

    #[tokio::test]
    async fn status_flows_end_to_end() {
        let core = core();
        let outcome = core
            .handle(inbound("k1", GatewayCommand::Status), false)
            .await
            .expect("handled");
        let GatewayOutcome::Reply(message) = outcome else {
            panic!("expected reply");
        };
        assert_eq!(message.title.as_deref(), Some("Gateway — AgentOS status"));
        let values: Vec<String> = message.fields.iter().map(|f| f.value.clone()).collect();
        assert!(values.iter().any(|value| value.contains("1 total")));
    }

    #[tokio::test]
    async fn retries_within_window_are_duplicates() {
        let core = core();
        let first = core
            .handle(inbound("k2", GatewayCommand::Status), false)
            .await
            .expect("first");
        assert!(matches!(first, GatewayOutcome::Reply(_)));
        let second = core
            .handle(inbound("k2", GatewayCommand::Status), false)
            .await
            .expect("second");
        assert!(matches!(second, GatewayOutcome::Duplicate));
        // A different key still executes.
        let third = core
            .handle(
                inbound("k3", GatewayCommand::ListWorkflows { limit: 5 }),
                false,
            )
            .await
            .expect("third");
        assert!(matches!(third, GatewayOutcome::Reply(_)));
    }

    #[tokio::test]
    async fn unknown_users_are_rejected_not_executed() {
        let core = core();
        let mut bad = inbound("k4", GatewayCommand::Status);
        bad.principal.external_user_id = "stranger".into();
        let outcome = core.handle(bad, false).await.expect("handled");
        match outcome {
            GatewayOutcome::Rejected(reason) => {
                assert!(reason.contains("not bound"), "safe reason: {reason}");
            }
            other => panic!("expected rejection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn degraded_identity_still_authorizes_and_executes() {
        // The neutral snapshot (degraded=true) must not weaken or
        // block the pipeline: same authorization, same execution.
        struct DegradedSource;
        impl IdentitySource for DegradedSource {
            fn snapshot(&self) -> IdentitySnapshot {
                crate::identity::neutral_snapshot()
            }
        }
        let mut table = BindingTable::new();
        table.bind_user("Discord/inst:4242", "principal-a");
        let core = GatewayCore {
            authorizer: Arc::new(table),
            identity: Arc::new(DegradedSource),
            actions: Arc::new(StaticActions),
            mcp: Arc::new(actions_stub::DenyAllMcp::default()),
            skills: Arc::new(actions_stub::NoSkills),
            audit: Arc::new(NullAudit),
            dedup: InboundDedup::default(),
            catalog: Arc::default(),
        };
        let outcome = core
            .handle(
                inbound(
                    "k5",
                    GatewayCommand::GetWorkflow {
                        workflow_id: "wf-abc".into(),
                    },
                ),
                false,
            )
            .await
            .expect("handled");
        let GatewayOutcome::Reply(message) = outcome else {
            panic!("expected reply");
        };
        assert!(format!("{:?}", (message.title, message.fields)).contains("wf-abc"));
    }

    #[tokio::test]
    async fn deny_all_core_never_executes() {
        let gateway = GatewayCoreBuilder::new()
            .authorizer(Arc::new(DenyAll))
            .identity(Arc::new(crate::identity::NeutralIdentitySource))
            .actions(Arc::new(actions_stub::DenyAllActions::default()))
            .audit(Arc::new(NullAudit))
            .build()
            .expect("built");
        let outcome = gateway
            .handle(inbound("k6", GatewayCommand::Status), false)
            .await
            .expect("handled");
        assert!(matches!(outcome, GatewayOutcome::Rejected(_)));
    }

    #[tokio::test]
    async fn dedup_capacity_is_bounded() {
        let dedup = InboundDedup::new(Duration::from_secs(60), 3);
        for index in 0..5 {
            assert!(dedup.register(&format!("key-{index}")));
        }
        // The oldest entry was evicted, so it is new again.
        assert!(dedup.register("key-0"));
        assert!(!dedup.register("key-3"));
    }

    /// MCP actions fixture over one fake server.
    struct FakeMcp;

    use crate::actions::{McpActions, McpServerSummary, McpToolSummary};
    use crate::domain::MessageAction;

    fn fake_summary(enabled: bool) -> McpServerSummary {
        McpServerSummary {
            name: "playwright".into(),
            transport: "stdio".into(),
            status: "connected".into(),
            enabled,
            detail: None,
            tool_count: Some(25),
        }
    }

    #[async_trait]
    impl McpActions for FakeMcp {
        async fn list_servers(&self) -> Result<Vec<McpServerSummary>, GatewayError> {
            Ok(vec![fake_summary(true)])
        }
        async fn server_status(&self, _name: &str) -> Result<McpServerSummary, GatewayError> {
            Ok(fake_summary(true))
        }
        async fn server_tools(&self, _name: &str) -> Result<Vec<McpToolSummary>, GatewayError> {
            Ok(vec![McpToolSummary {
                name: "browser_navigate".into(),
                description: "Open a URL".into(),
            }])
        }
        async fn reconnect(&self, _name: &str) -> Result<McpServerSummary, GatewayError> {
            Ok(fake_summary(true))
        }
        async fn toggle_confirm(
            &self,
            _name: &str,
        ) -> Result<(McpServerSummary, Vec<MessageAction>), GatewayError> {
            Ok((
                fake_summary(true),
                vec![MessageAction {
                    label: "Confirm disable".into(),
                    action: "gw:mcptoggle:tok".into(),
                    style: crate::domain::ActionStyle::Danger,
                }],
            ))
        }
        async fn logout(&self, _name: &str) -> Result<McpServerSummary, GatewayError> {
            Ok(fake_summary(true))
        }
        async fn login_url(&self, _name: &str) -> Result<String, GatewayError> {
            Ok("https://example.test/authorize".into())
        }
    }

    fn mcp_core(principal: &str) -> GatewayCore {
        let mut table = BindingTable::new();
        table.bind_user("Discord/inst:4242", principal);
        GatewayCore {
            authorizer: Arc::new(table),
            identity: Arc::new(crate::identity::NeutralIdentitySource),
            actions: Arc::new(StaticActions),
            mcp: Arc::new(FakeMcp),
            skills: Arc::new(actions_stub::NoSkills),
            audit: Arc::new(NullAudit),
            dedup: InboundDedup::default(),
            catalog: Arc::default(),
        }
    }

    #[tokio::test]
    async fn mcp_list_flows_for_bound_users() {
        let core = mcp_core("anything");
        let outcome = core
            .handle(inbound("m1", GatewayCommand::McpList), false)
            .await
            .expect("handled");
        let GatewayOutcome::Reply(message) = outcome else {
            panic!("expected reply");
        };
        assert!(
            message
                .title
                .as_deref()
                .is_some_and(|t| t.contains("MCP servers")),
            "{:?}",
            message.title
        );
        let values: Vec<String> = message.fields.iter().map(|f| f.value.clone()).collect();
        assert!(
            values
                .iter()
                .any(|v| v.contains("playwright") && v.contains("25 tools")),
            "{values:?}"
        );
    }

    #[tokio::test]
    async fn mcp_state_changes_need_the_operator_principal() {
        // A non-operator bound user is refused before execution.
        let core = mcp_core("member");
        let outcome = core
            .handle(
                inbound(
                    "m2",
                    GatewayCommand::McpReconnect {
                        server: "playwright".into(),
                    },
                ),
                false,
            )
            .await
            .expect("handled");
        match outcome {
            GatewayOutcome::Rejected(reason) => {
                assert!(reason.contains("operator"), "{reason}");
            }
            other => panic!("expected rejection, got {other:?}"),
        }

        // The operator principal drives the same verb.
        let core = mcp_core("operator");
        let outcome = core
            .handle(
                inbound(
                    "m3",
                    GatewayCommand::McpReconnect {
                        server: "playwright".into(),
                    },
                ),
                false,
            )
            .await
            .expect("handled");
        assert!(matches!(outcome, GatewayOutcome::Reply(_)));
    }

    #[tokio::test]
    async fn mcp_toggle_never_flips_state_from_the_slash_command() {
        // The command renders a confirmation prompt with one button;
        // the actual flip is a click-time decision.
        let core = mcp_core("operator");
        let outcome = core
            .handle(
                inbound(
                    "m4",
                    GatewayCommand::McpToggle {
                        server: "playwright".into(),
                    },
                ),
                false,
            )
            .await
            .expect("handled");
        let GatewayOutcome::Reply(message) = outcome else {
            panic!("expected reply");
        };
        assert!(
            message.body.contains("Confirm?"),
            "prompt asks for confirmation: {message:?}"
        );
        assert_eq!(message.actions.len(), 1);
        assert_eq!(message.actions[0].action, "gw:mcptoggle:tok");
    }
}
