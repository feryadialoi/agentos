//! Authorization coordination. The adapter proves the external user;
//! this layer binds it to an AgentOS principal and asks whether that
//! principal may run the specific command against the specific target.
//!
//! Two invariants (0035 §5):
//! - channel/guild membership is never authorization;
//! - a platform administrator is never automatically an AgentOS one.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::{ConversationAddress, ExternalPrincipal, GatewayCommand};
use crate::error::GatewayError;
use crate::i18n::Catalog;

/// Result of binding + policy evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizationDecision {
    /// Bound AgentOS principal that may act.
    Allowed(String),
    /// Rejection reason safe to render back (no internal detail).
    Denied(String),
}

/// Port AgentOS implements to answer "may this principal do this?".
/// Gateway adapters only ever consume it; they never decide policy.
#[async_trait]
pub trait AuthorizationService: Send + Sync {
    /// Resolves the external principal onto an AgentOS principal.
    /// `None` (or an error) means the user is unbound: reject.
    async fn resolve_principal(
        &self,
        external: &ExternalPrincipal,
    ) -> Result<AuthorizationDecision, GatewayError>;

    /// Command-authorize a resolved principal for this conversation.
    async fn authorize(
        &self,
        principal: &str,
        conversation: &ConversationAddress,
        command: &GatewayCommand,
    ) -> Result<(), GatewayError>;
}

/// Static binding table (v0.13 phase 1): explicit operator-managed
/// `user -> AgentOS principal` bindings plus provider-scope and channel
/// allowlists. Deliberately separate from any future dynamic role
/// mapping; classifying a user as authorized is an operator decision
/// recorded in config, not inferred from platform roles.
#[derive(Debug, Clone, Default)]
pub struct BindingTable {
    /// `binding key -> AgentOS principal` (see
    /// [`ExternalPrincipal::binding_key`]).
    pub bindings: HashMap<String, String>,
    /// Allowed scope ids (Discord guilds). Empty = no scope restriction.
    pub scope_allowlist: HashSet<String>,
    /// Allowed channel ids. Empty = no channel restriction.
    pub channel_allowlist: HashSet<String>,
    /// Refusal wording (ADR 0039); English when not set.
    pub catalog: Arc<Catalog>,
}

impl BindingTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bind_user(&mut self, key: impl Into<String>, principal: impl Into<String>) {
        self.bindings.insert(key.into(), principal.into());
    }

    pub fn allow_scope(&mut self, scope: impl Into<String>) {
        self.scope_allowlist.insert(scope.into());
    }

    pub fn allow_channel(&mut self, channel: impl Into<String>) {
        self.channel_allowlist.insert(channel.into());
    }

    fn scope_allowed(&self, conversation: &ConversationAddress) -> bool {
        match &conversation.scope_id {
            None => true,
            Some(scope) => self.scope_allowlist.is_empty() || self.scope_allowlist.contains(scope),
        }
    }

    fn channel_allowed(&self, conversation: &ConversationAddress) -> bool {
        // A direct message has no guild, and its channel id is per user,
        // so it can never be on a channel allowlist. DMs are gated by the
        // user binding alone, the same rule chat follows.
        conversation.scope_id.is_none()
            || self.channel_allowlist.is_empty()
            || self.channel_allowlist.contains(&conversation.channel_id)
    }
}

#[async_trait]
impl AuthorizationService for BindingTable {
    async fn resolve_principal(
        &self,
        external: &ExternalPrincipal,
    ) -> Result<AuthorizationDecision, GatewayError> {
        if !self.scope_allowed_for(external) {
            return Ok(AuthorizationDecision::Denied(
                self.catalog.text("auth.denied.installation"),
            ));
        }
        match self.bindings.get(&external.binding_key()) {
            Some(principal) => Ok(AuthorizationDecision::Allowed(principal.clone())),
            None => {
                // Wildcard installation binding (`Discord/-:user`):
                // rows provisioned without an installation id.
                let wildcard = format!("{:?}/-:{}", external.provider, external.external_user_id);
                match self.bindings.get(&wildcard) {
                    Some(principal) => Ok(AuthorizationDecision::Allowed(principal.clone())),
                    None => Ok(AuthorizationDecision::Denied(
                        self.catalog.text("auth.denied.unbound"),
                    )),
                }
            }
        }
    }

    async fn authorize(
        &self,
        principal: &str,
        conversation: &ConversationAddress,
        command: &GatewayCommand,
    ) -> Result<(), GatewayError> {
        if !self.scope_allowed(conversation) {
            return Err(GatewayError::Unauthorized(
                self.catalog.text("auth.denied.scope"),
            ));
        }
        if !self.channel_allowed(conversation) {
            return Err(GatewayError::Unauthorized(
                self.catalog.text("auth.denied.channel"),
            ));
        }
        // State-changing commands (MCP management) bind to the
        // deployment's operator principal: a bound member can look, only
        // an operator can change (membership is never authorization).
        if command.requires_operator() && principal != "operator" {
            return Err(GatewayError::Unauthorized(
                self.catalog.text("auth.denied.operator_only"),
            ));
        }
        Ok(())
    }
}

impl BindingTable {
    fn scope_allowed_for(&self, _external: &ExternalPrincipal) -> bool {
        // Installation-level restriction happens at installation
        // provisioning; the table only enforces per-bindings here.
        true
    }
}

/// Optional wrapper: always-deny, for deployments with the gateway
/// enabled but no bindings provisioned yet. It carries no deployment
/// settings, so its refusals use the built-in English catalog.
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyAll;

#[async_trait]
impl AuthorizationService for DenyAll {
    async fn resolve_principal(
        &self,
        _external: &ExternalPrincipal,
    ) -> Result<AuthorizationDecision, GatewayError> {
        Ok(AuthorizationDecision::Denied(
            Catalog::english().text("auth.denied.no_bindings"),
        ))
    }

    async fn authorize(
        &self,
        _principal: &str,
        _conversation: &ConversationAddress,
        _command: &GatewayCommand,
    ) -> Result<(), GatewayError> {
        Err(GatewayError::Unauthorized(
            Catalog::english().text("auth.denied.all"),
        ))
    }
}

pub fn shared(value: impl AuthorizationService + 'static) -> Arc<dyn AuthorizationService> {
    Arc::new(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conversation() -> ConversationAddress {
        ConversationAddress {
            provider: crate::domain::MessageProvider::Discord,
            installation_id: "inst-1".into(),
            scope_id: Some("guild-1".into()),
            channel_id: "chan-1".into(),
            thread_id: None,
        }
    }

    async fn allowed(table: &BindingTable, cmd: &GatewayCommand) -> Result<(), GatewayError> {
        let svc = shared(table.clone());
        let ext = ExternalPrincipal {
            provider: crate::domain::MessageProvider::Discord,
            installation_id: "inst-1".into(),
            external_user_id: "4242".into(),
        };
        let decision = svc.resolve_principal(&ext).await.expect("resolve");
        match decision {
            AuthorizationDecision::Allowed(principal) => {
                svc.authorize(&principal, &conversation(), cmd).await
            }
            AuthorizationDecision::Denied(reason) => Err(GatewayError::Unauthorized(reason)),
        }
    }

    #[tokio::test]
    async fn unbound_users_are_denied() {
        let mut table = BindingTable::new();
        table.allow_scope("guild-1");
        let error = allowed(&table, &GatewayCommand::Status).await.unwrap_err();
        assert!(matches!(error, GatewayError::Unauthorized(_)));
    }

    #[tokio::test]
    async fn bound_users_run_in_allowlisted_channels() {
        let mut table = BindingTable::new();
        table.allow_scope("guild-1");
        table.bind_user("Discord/inst-1:4242", "principal-a");
        allowed(&table, &GatewayCommand::Status)
            .await
            .expect("status allowed");
    }

    #[tokio::test]
    async fn non_allowlisted_channels_are_rejected() {
        let mut table = BindingTable::new();
        table.allow_scope("guild-1");
        table.bind_user("Discord/inst-1:4242", "principal-a");
        table.allow_channel("only-this-channel");
        let error = allowed(&table, &GatewayCommand::Status).await.unwrap_err();
        assert!(format!("{error}").contains("channel"));
    }

    #[tokio::test]
    async fn non_allowlisted_scopes_are_rejected() {
        let mut table = BindingTable::new();
        table.allow_scope("other-guild");
        table.bind_user("Discord/inst-1:4242", "principal-a");
        let error = allowed(&table, &GatewayCommand::Status).await.unwrap_err();
        assert!(format!("{error}").contains("scope"));
    }

    #[tokio::test]
    async fn deny_all_blocks_everything() {
        let svc = shared(DenyAll);
        let ext = ExternalPrincipal {
            provider: crate::domain::MessageProvider::Discord,
            installation_id: "inst-1".into(),
            external_user_id: "4242".into(),
        };
        let denied = svc.resolve_principal(&ext).await.expect("resolve");
        assert!(matches!(denied, AuthorizationDecision::Denied(_)));
    }
}
