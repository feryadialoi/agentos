//! Provider-neutral domain types. Discord identifiers and payload
//! shapes never enter the core: adapters translate their natives into
//! these types.

/// Messaging provider of an adapter. Variants grow as the platform
/// phase (0035) adds adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageProvider {
    Discord,
}

/// A verified external identity, bound to an AgentOS principal through
/// the authorization layer. Raw external ids are opaque here.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ExternalPrincipal {
    pub provider: MessageProvider,
    pub installation_id: String,
    pub external_user_id: String,
}

impl ExternalPrincipal {
    /// The binding key: `installation:user` scoped per provider.
    pub fn binding_key(&self) -> String {
        format!(
            "{:?}/{}:{}",
            self.provider, self.installation_id, self.external_user_id
        )
    }
}

/// Where a conversation lives. `scope_id` is the provider's top-level
/// grouping (a Discord guild); allowlists match on it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ConversationAddress {
    pub provider: MessageProvider,
    pub installation_id: String,
    pub scope_id: Option<String>,
    pub channel_id: String,
    pub thread_id: Option<String>,
}

/// Correlates a platform interaction for acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InteractionId(pub String);

/// Opaque action reference handed back from outbound messages; adapters
/// mint these (never containing secrets).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct InteractionIdRef(pub String);

/// Severity drives attention-based delivery decisions; the gateway
/// never escalates beyond what the event deserves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Information,
    Attention,
    Failure,
}

/// What a message presents. Presentation may be styled by the active
/// identity; the operational content is exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Status,
    WorkflowSummary,
    WorkflowDetail,
    ApprovalNotice,
    Notice,
    ConfirmationPrompt,
    Error,
}

impl MessageKind {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::WorkflowSummary => "workflow_summary",
            Self::WorkflowDetail => "workflow_detail",
            Self::ApprovalNotice => "approval_notice",
            Self::Notice => "notice",
            Self::ConfirmationPrompt => "confirmation_prompt",
            Self::Error => "error",
        }
    }
}

/// A labeled row of the body (workflow ids, counts, reasons are exact).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessageField {
    pub label: String,
    pub value: String,
}

/// Inline name of an interactive element. `action` is an opaque,
/// single-use token minted by the adapter — never a secret.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessageAction {
    pub label: String,
    pub action: String,
    pub style: ActionStyle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStyle {
    Primary,
    Secondary,
    Danger,
}

/// An external target rendered as a labeled link.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessageLink {
    pub label: String,
    pub url: String,
}

/// Channel-agnostic outbound message from the gateway core. Serde makes
/// it storable as-is in the durable outbound queue.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OutboundMessage {
    pub conversation: ConversationAddress,
    pub kind: MessageKind,
    pub severity: Severity,
    /// Short headline (identity may style preambles, not this title).
    pub title: Option<String>,
    /// Markdown body; exact operational content (ids, errors, paths).
    pub body: String,
    pub fields: Vec<MessageField>,
    pub actions: Vec<MessageAction>,
    pub link: Option<MessageLink>,
    /// Adapter correlation for update-in-place; `None` = new message.
    pub replaces: Option<InteractionIdRef>,
    /// Thread-style reply target (a source message id, when the
    /// inbound event was a chat message). Chat adapters render this
    /// as a native reply reference; `None` = no reply linkage.
    pub reply_to: Option<InteractionIdRef>,
}

/// Delivery proof for durability and reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryReceipt {
    pub provider: MessageProvider,
    pub message_id: String,
    pub updated: bool,
}

/// A typed command, already extracted from a platform interaction.
/// Phase 1 permitted only read-only commands; MCP management joins the
/// state-changing surface (operator-gated through authorization, never
/// adapter-side).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayCommand {
    Status,
    ListWorkflows {
        limit: usize,
    },
    GetWorkflow {
        workflow_id: String,
    },
    ListApprovals {
        workflow_id: Option<String>,
    },
    McpList,
    McpStatus {
        server: String,
    },
    McpTools {
        server: String,
    },
    McpReconnect {
        server: String,
    },
    McpToggle {
        server: String,
    },
    McpLogin {
        server: String,
    },
    McpLogout {
        server: String,
    },
    /// `/skills [name] [page]`: read-only; `filter` matches name or
    /// description, `page` is 1-based.
    ListSkills {
        filter: Option<String>,
        page: usize,
    },
    /// `/workflow-cancel <id>`: renders a preview with confirm/keep
    /// actions. Nothing is cancelled here; the confirm action does that
    /// after its own click-time authorization.
    CancelWorkflow {
        workflow_id: String,
    },
}

impl GatewayCommand {
    /// Stable audit name, independent of presentation.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::ListWorkflows { .. } => "list_workflows",
            Self::GetWorkflow { .. } => "get_workflow",
            Self::ListApprovals { .. } => "list_approvals",
            Self::McpList => "mcp_list",
            Self::McpStatus { .. } => "mcp_status",
            Self::McpTools { .. } => "mcp_tools",
            Self::McpReconnect { .. } => "mcp_reconnect",
            Self::McpToggle { .. } => "mcp_toggle",
            Self::McpLogin { .. } => "mcp_login",
            Self::McpLogout { .. } => "mcp_logout",
            Self::ListSkills { .. } => "list_skills",
            Self::CancelWorkflow { .. } => "cancel_workflow_preview",
        }
    }

    /// Optional target resource identifiers for authorization + audit.
    pub fn target(&self) -> Option<&str> {
        match self {
            Self::GetWorkflow { workflow_id } | Self::CancelWorkflow { workflow_id } => {
                Some(workflow_id.as_str())
            }
            Self::ListApprovals {
                workflow_id: Some(workflow_id),
            } => Some(workflow_id.as_str()),
            Self::McpStatus { server }
            | Self::McpTools { server }
            | Self::McpReconnect { server }
            | Self::McpToggle { server }
            | Self::McpLogin { server }
            | Self::McpLogout { server } => Some(server.as_str()),
            _ => None,
        }
    }

    /// State-changing commands require the deployment's operator
    /// principal (see the binding-table authorization rule). Approval
    /// *decisions* arrive as button clicks whose own click-time
    /// authorization re-checks the binding, not through this path.
    pub fn requires_operator(&self) -> bool {
        matches!(
            self,
            Self::McpReconnect { .. }
                | Self::McpToggle { .. }
                | Self::McpLogin { .. }
                | Self::McpLogout { .. }
        )
    }
}

/// Fully validated inbound message flowing to the core pipeline.
#[derive(Debug, Clone)]
pub struct InboundCommand {
    pub principal: ExternalPrincipal,
    pub conversation: ConversationAddress,
    pub command: GatewayCommand,
    pub idempotency_key: String,
    pub correlation_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal() -> ExternalPrincipal {
        ExternalPrincipal {
            provider: MessageProvider::Discord,
            installation_id: "inst-1".into(),
            external_user_id: "4242".into(),
        }
    }

    #[test]
    fn binding_key_is_stable_and_scoped() {
        assert_eq!(principal().binding_key(), "Discord/inst-1:4242");
    }

    #[test]
    fn command_names_are_audit_friendly() {
        assert_eq!(
            GatewayCommand::GetWorkflow {
                workflow_id: "wf-1".into()
            }
            .name(),
            "get_workflow"
        );
        assert_eq!(
            GatewayCommand::GetWorkflow {
                workflow_id: "wf-1".into()
            }
            .target(),
            Some("wf-1")
        );
        assert_eq!(GatewayCommand::Status.target(), None);
    }
}
