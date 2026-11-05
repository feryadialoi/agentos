//! Per-role subsystem wiring (v0.10 §3H closure of the deferral): each
//! role's `AgentDef` grants (`skills`, `knowledgeScopes`, `mcpServers`)
//! bound through the *existing* subsystems — never rebuilt:
//!
//! - **Knowledge** (ADR 0029): knowledge tools attach only to roles
//!   whose grant names a scope kind; the role's grant *restricts* the
//!   engine's scope bindings (a role granted `["repo"]` sees repository
//!   documents only — cross-project isolation stays structural, ADR
//!   0029's rule, and is additionally restrained internally").
//! - **Skills** (ADR 0028): the `load_skill` tool attaches only to roles
//!   with a non-empty `skills` list, restricted by an allowlist —
//!   outside names are invisible and their loads fail.
//! - **MCP / Code Mode** (ADR 0027): roles granting `mcp_servers` get
//!   the code-mode surface connected over the workspace's
//!   `agentos.jsonc` `[mcp]` config, with the bridge built from ONLY the
//!   granted servers and a role-scoped call gate that fails closed for
//!   anything else (decision rules stay in one place: the role grant).
//!
//! Attach-time enforcement means prompt text cannot widen access: the
//! grant is the boundary, and Tool attachments live in the permission
//! engine as usual.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agentos_core::SideEffect;
use agentos_core::permission::Decision;

use crate::error::WorkflowError;
use crate::factory::RoleAgentEnhancer;
use crate::spec::AgentDef;

/// Which subsystems the enhancer may attach (operator opt-in; nothing
/// attaches to unconcerned roles).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Subsystems {
    /// Knowledge Base (ADR 0029), scope-filtered per role.
    pub knowledge: bool,
    /// Skills (ADR 0028), role-allowlisted.
    pub skills: bool,
    /// MCP/Code Mode (ADR 0027), server-filtered per role.
    pub mcp: bool,
}

/// The subsystem enhancer implementing [`RoleAgentEnhancer`] over
/// workspace-resolved subsystem state. Home resolution follows the CLI
/// convention (`HOME` env) when no explicit home is given.
pub struct SubsystemEnhancer {
    pub workspace: PathBuf,
    pub home: Option<PathBuf>,
    pub subsystems: Subsystems,
    /// Stable live MCP clients (kept so connections stay open for the
    /// engines that installed role tools).
    clients: Arc<Mutex<Vec<Arc<agentos_mcp::client::Client>>>>,
    /// Runtime MCP control (toggle/status). `None` = everything enabled.
    pub mcp_control: Option<std::sync::Arc<dyn agentos::mcp_registration::McpRuntimeControl>>,
}

impl std::fmt::Debug for SubsystemEnhancer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubsystemEnhancer")
            .field("workspace", &self.workspace)
            .field("subsystems", &self.subsystems)
            .finish_non_exhaustive()
    }
}

/// Parse a role's grant token into a knowledge scope kind (v0.10 task
/// grant strings; `user` aliases `global` per ADR 0029 config).
fn grant_to_kind(grant: &str) -> Option<agentos_knowledge::scope::ScopeKind> {
    use agentos_knowledge::scope::ScopeKind;
    match grant.trim() {
        "global" | "user" => Some(ScopeKind::Global),
        "workspace" => Some(ScopeKind::Workspace),
        "project" => Some(ScopeKind::Project),
        "repository" | "repo" => Some(ScopeKind::Repository),
        _ => None,
    }
}

/// Role-scoped MCP call gate: allows calls prefixed with a granted
/// server, denies everything else fail-closed.
struct RoleMcpGate {
    granted: std::collections::HashSet<String>,
}

#[async_trait::async_trait]
impl agentos_codemode::McpCallGate for RoleMcpGate {
    async fn authorize(
        &self,
        tool: &str,
        _side_effect: SideEffect,
        _input: &serde_json::Value,
    ) -> Decision {
        let server = tool.split('.').next().unwrap_or_default();
        if self.granted.contains(server) {
            Decision::Allow
        } else {
            tracing::warn!(server, tool, "role-scoped MCP call denied");
            Decision::Deny
        }
    }
}

/// Default Code-Mode runtime limits (mirrors
/// `agentos::mcp_registration::register_configured` defaults; the
/// workspace `[codeMode]` config overrides when present).
fn code_mode_limits(workspace: &std::path::Path) -> agentos_codemode::RuntimeLimits {
    agentos::config::Config::load(workspace)
        .ok()
        .and_then(|config| config.code_mode)
        .map(|code_mode| agentos_codemode::RuntimeLimits {
            timeout_ms: code_mode
                .timeout_seconds
                .map(|s| s.saturating_mul(1_000))
                .unwrap_or(30_000),
            memory_bytes: code_mode.memory_bytes.unwrap_or(64 * 1024 * 1024),
            stack_bytes: code_mode.stack_bytes.unwrap_or(768 * 1024),
            max_output_bytes: code_mode.max_output_bytes.unwrap_or(65_536),
            ..agentos_codemode::RuntimeLimits::default()
        })
        .unwrap_or_default()
}

impl SubsystemEnhancer {
    /// Enhancer over a workspace (home from `HOME` env).
    pub fn new(workspace: impl Into<PathBuf>, subsystems: Subsystems) -> Self {
        Self {
            workspace: workspace.into(),
            home: std::env::var("HOME").ok().map(PathBuf::from),
            subsystems,
            clients: Arc::new(Mutex::new(Vec::new())),
            mcp_control: None,
        }
    }

    /// Enhancer with an explicit home directory (tests, sandboxes).
    pub fn with_home(
        workspace: impl Into<PathBuf>,
        home: Option<PathBuf>,
        subsystems: Subsystems,
    ) -> Self {
        Self {
            workspace: workspace.into(),
            home,
            subsystems,
            clients: Arc::new(Mutex::new(Vec::new())),
            mcp_control: None,
        }
    }

    fn knowledge_tools(
        &self,
        grants: Vec<String>,
    ) -> Option<Vec<Arc<dyn agentos_core::tool::Tool>>> {
        let home = self.home.clone()?;
        let kinds: Vec<agentos_knowledge::scope::ScopeKind> = grants
            .iter()
            .filter_map(|grant| grant_to_kind(grant))
            .collect();
        if kinds.is_empty() {
            tracing::warn!(
                roles_grants = %grants.join(","),
                "knowledge grants name no known scope kind; skipping"
            );
            return None;
        }
        let cwd = self.workspace.clone();
        let engine =
            agentos::knowledge_registration::resolve_engine(&cwd, &self.workspace, &home, None)
                .ok()?;
        // Restrict the engine's scope bindings to the granted kinds —
        // the role's grant is the upper bound on what it may reach.
        let mut ctx = engine.ctx.clone();
        ctx.scopes.retain(|binding| kinds.contains(&binding.kind));
        if ctx.scopes.is_empty() {
            return None; // granted kind unresolvable in this workspace
        }
        let restricted = agentos_knowledge::engine::KnowledgeEngine::new(ctx, &home);
        Some(agentos_knowledge::tool::KnowledgeTools::shared(Arc::new(restricted)).all())
    }

    fn skill_tool(&self, grants: Vec<String>) -> Option<Arc<dyn agentos_core::tool::Tool>> {
        let mut roots = vec![(
            agentos_skills::SkillSource::Workspace,
            self.workspace.join(".agents").join("skills"),
        )];
        if let Some(home) = &self.home {
            roots.push((
                agentos_skills::SkillSource::Global,
                home.join(".agents").join("skills"),
            ));
        }
        Some(Arc::new(agentos_skills::LoadSkillTool::with_allowlist(
            roots, grants,
        )))
    }

    /// Builds the granted servers' bridge entries: real per-role server
    /// filtering (unlike the all-servers register_configured path).
    async fn mcp_tools(
        &self,
        grants: Vec<String>,
    ) -> Option<Vec<Arc<dyn agentos_core::tool::Tool>>> {
        let config = agentos::config::Config::load(&self.workspace).ok()?;
        let servers = config.mcp.as_ref().map(|m| &m.servers)?;
        let mut entries = Vec::new();
        let clients = self.clients.clone();
        let granted_set: std::collections::HashSet<String> = grants.clone().into_iter().collect();
        for name in grants {
            let Some(entry) = servers.as_ref().and_then(|all| all.get(&name)) else {
                tracing::warn!(server = %name, "granted MCP server not configured in workspace");
                continue;
            };
            if let Some(control) = &self.mcp_control {
                if !control.enabled(&name) {
                    tracing::info!(
                        target: "agentos_mcp",
                        server = %name,
                        "mcp server disabled at runtime; skipping"
                    );
                    continue;
                }
            }
            use agentos_core::tool::Tool as _;
            let bind = agentos::mcp_registration::transport_for(&name, entry);
            let Ok(transport) = bind else { continue };
            let oauth = agentos::mcp_registration::oauth_runtime_for(&name, entry, &self.workspace);
            let Ok(oauth) = oauth else { continue };
            let request_timeout = entry.timeout_ms.map(std::time::Duration::from_millis);
            if let Ok((client, descriptors)) = agentos_mcp::Client::connect_transport_configured(
                &transport,
                oauth,
                request_timeout,
            )
            .await
            {
                for descriptor in &descriptors {
                    if let Ok(adapter) = agentos_mcp::tool::McpToolAdapter::from_descriptor(
                        client.clone(),
                        descriptor,
                    ) {
                        entries.push(agentos_codemode::BridgeEntry {
                            summary: agentos_codemode::ToolSummary {
                                id: format!(
                                    "{name}.{raw}",
                                    raw = descriptor
                                        .get("name")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or_default()
                                ),
                                server: name.clone(),
                                name: descriptor
                                    .get("name")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                                description: adapter.description().to_owned(),
                                side_effect: adapter.side_effect(),
                                input_schema: adapter.input_schema().clone(),
                            },
                            tool: Arc::new(adapter),
                        });
                    }
                }
                clients.lock().expect("clients lock").push(client);
            }
        }
        if entries.is_empty() {
            tracing::warn!("no granted MCP server connected; attaching nothing");
            return None;
        }
        let source: Arc<dyn agentos_codemode::McpCapabilitySource> =
            Arc::new(agentos_codemode::ToolSource::new(entries));
        let gate: agentos_codemode::GateRef = Arc::new(RoleMcpGate {
            granted: granted_set,
        });
        Some(vec![
            Arc::new(agentos_codemode::McpExecuteTool::new(
                source.clone(),
                gate,
                code_mode_limits(&self.workspace),
            )) as Arc<dyn agentos_core::tool::Tool>,
            Arc::new(agentos_codemode::McpDiscoverTool::new(source))
                as Arc<dyn agentos_core::tool::Tool>,
        ])
    }
}

#[async_trait::async_trait]
impl RoleAgentEnhancer for SubsystemEnhancer {
    async fn enhance(
        &self,
        def: &AgentDef,
        mut builder: agentos::builder::AgentBuilder,
    ) -> Result<agentos::builder::AgentBuilder, WorkflowError> {
        if self.subsystems.knowledge && !def.knowledge_scopes.is_empty() {
            if let Some(tools) = self.knowledge_tools(def.knowledge_scopes.clone()) {
                for tool in tools {
                    builder = builder.with_tool(tool);
                }
            }
        }

        if self.subsystems.skills && !def.skills.is_empty() {
            if let Some(tool) = self.skill_tool(def.skills.clone()) {
                builder = builder.with_tool(tool);
            }
        }

        if self.subsystems.mcp && !def.mcp_servers.is_empty() {
            if let Some(tools) = self.mcp_tools(def.mcp_servers.clone()).await {
                for tool in tools {
                    builder = builder.with_tool(tool);
                }
                builder = builder.permission("mcp_execute", Decision::Allow);
            }
        }

        Ok(builder)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos::Agent;

    fn base_agent(name: &str, ws: &std::path::Path) -> agentos::builder::AgentBuilder {
        Agent::builder()
            .name(name)
            .workspace(ws)
            .with_default_tools()
            .with_mock_provider(vec![agentos_provider::MockTurn::Text("t".into())])
            .model("mock/x")
    }

    fn names(agent: &agentos::Agent) -> Vec<String> {
        agent
            .tool_definitions()
            .iter()
            .map(|definition| definition.name.clone())
            .collect()
    }

    async fn attach(
        enhancer: &SubsystemEnhancer,
        def: &AgentDef,
        ws: &std::path::Path,
    ) -> agentos::Agent {
        let builder = enhancer
            .enhance(def, base_agent(&def.name, ws))
            .await
            .expect("enhance");
        builder.build().expect("build")
    }

    #[tokio::test]
    async fn knowledge_tools_attach_only_for_granted_roles() {
        let dir = tempfile::tempdir().expect("tmp");
        let home = dir.path().join("home");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&ws).expect("ws");
        let enhancer = SubsystemEnhancer::with_home(
            &ws,
            Some(home),
            Subsystems {
                knowledge: true,
                ..Subsystems::default()
            },
        );

        let granted = AgentDef {
            name: "granted".into(),
            role: "r".into(),
            knowledge_scopes: vec!["repo".into()],
            ..AgentDef::default()
        };
        let forbidden = AgentDef {
            name: "forbidden".into(),
            role: "r".into(),
            ..AgentDef::default()
        };

        let agent = attach(&enhancer, &granted, &ws).await;
        let tool_names = names(&agent);
        assert!(
            tool_names.iter().any(|name| name.starts_with("knowledge_")),
            "granted role reads its scopes: {tool_names:?}"
        );

        let agent = attach(&enhancer, &forbidden, &ws).await;
        let tool_names = names(&agent);
        assert!(
            !tool_names.iter().any(|name| name.starts_with("knowledge_")),
            "ungranted role gets no knowledge tools: {tool_names:?}"
        );
    }

    #[tokio::test]
    async fn skills_attach_allowlisted_and_others_do_not() {
        let dir = tempfile::tempdir().expect("tmp");
        let home = dir.path().join("home");
        let ws = dir.path().join("ws");
        let skills_root = ws.join(".agents").join("skills");
        for skill in ["review-checklist", "audit-log"] {
            let skill_dir = skills_root.join(skill);
            std::fs::create_dir_all(&skill_dir).expect("skill dir");
            std::fs::write(
                skill_dir.join("SKILL.md"),
                "---\nname: ".to_owned() + skill + "\ndescription: a test skill\n---\nBody.",
            )
            .expect("skill file");
        }
        std::fs::create_dir_all(&home).expect("home");
        let enhancer = SubsystemEnhancer::with_home(
            &ws,
            Some(home),
            Subsystems {
                skills: true,
                ..Subsystems::default()
            },
        );

        let granted = AgentDef {
            name: "skilled".into(),
            role: "r".into(),
            skills: vec!["review-checklist".into()],
            ..AgentDef::default()
        };
        let forbidden = AgentDef {
            name: "plain".into(),
            role: "r".into(),
            ..AgentDef::default()
        };

        let agent = attach(&enhancer, &granted, &ws).await;
        let tool_names = names(&agent);
        assert!(
            tool_names.iter().any(|name| name == "load_skill"),
            "roles with skill grants get the loader: {tool_names:?}"
        );

        let agent = attach(&enhancer, &forbidden, &ws).await;
        let tool_names = names(&agent);
        assert!(
            !tool_names.iter().any(|name| name == "load_skill"),
            "no grant = no loader: {tool_names:?}"
        );
    }

    #[tokio::test]
    async fn mcp_never_attaches_without_grants_or_servers() {
        let dir = tempfile::tempdir().expect("tmp");
        let home = dir.path().join("home");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&ws).expect("ws");
        // A workspace config whose granted server cannot connect.
        std::fs::write(
            ws.join("agentos.jsonc"),
            r#"{"mcp": {"servers": { "ghost": { "command": "missing-binary-xyz" } }}}"#,
        )
        .expect("config");
        let enhancer = SubsystemEnhancer::with_home(
            &ws,
            Some(home),
            Subsystems {
                mcp: true,
                ..Subsystems::default()
            },
        );

        let granted_unknown = AgentDef {
            name: "granted".into(),
            role: "r".into(),
            mcp_servers: vec!["ghost".into()],
            ..AgentDef::default()
        };
        let denied = AgentDef {
            name: "denied".into(),
            role: "r".into(),
            ..AgentDef::default()
        };

        for def in [&granted_unknown, &denied] {
            let agent = attach(&enhancer, def, &ws).await;
            let tool_names = names(&agent);
            assert!(
                !tool_names.iter().any(|name| name == "mcp_execute"),
                "no connectable server = no mcp surface: {tool_names:?}"
            );
        }
    }
}
