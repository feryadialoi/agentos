//! Server settings: transport, execution limits, event and permission
//! knobs, and security posture.
//!
//! Settings are validated with [`ServerSettings::validate`] before the
//! server binds any port: insecure combinations (e.g. remote binding
//! without authentication) are startup errors, never runtime warnings.

/// Execution-plane limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionLimits {
    /// Cap on concurrently running executions across all sessions.
    pub max_concurrent_runs: usize,
    /// Cap on executions waiting for a concurrency slot. When the queue is
    /// full the server answers `503 execution_queue_full` with a
    /// `Retry-After` header; nothing is silently dropped.
    pub max_queued_runs: usize,
    /// How long active executions have to finish when a shutdown signal is
    /// received; the remainder is cancelled.
    pub shutdown_grace: std::time::Duration,
    /// Saves how each run started and its tool calls, and lets the runs of
    /// the API and the turns in Discord go on after a restart (ADR 0055).
    pub resume_after_restart: bool,
}

impl Default for ExecutionLimits {
    fn default() -> Self {
        Self {
            max_concurrent_runs: 4,
            max_queued_runs: 32,
            shutdown_grace: std::time::Duration::from_secs(30),
            resume_after_restart: false,
        }
    }
}

/// Event pipeline and streaming behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSettings {
    /// Durable event rows older than this are pruned by the retention
    /// sweep. `0` prunes everything older than the sweep itself.
    pub retention_hours: u64,
    /// Live subscriber channel capacity per execution (SSE and WebSocket).
    pub subscriber_buffer_size: usize,
    /// Interval between SSE keep-alive comments.
    pub heartbeat: std::time::Duration,
}

impl Default for EventSettings {
    fn default() -> Self {
        Self {
            retention_hours: 24,
            subscriber_buffer_size: 512,
            heartbeat: std::time::Duration::from_secs(15),
        }
    }
}

/// Permission broker behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionSettings {
    /// An unapproved permission request is **denied** after this long;
    /// `None` (the default) waits until someone answers, the way a
    /// terminal agent waits for its user. A waiting run gives its run slot
    /// back, so an ignored card stalls only its own conversation. There is
    /// no implicit auto-approval when no client is connected.
    pub timeout: Option<std::time::Duration>,
    /// An unanswered `ask_user` question expires after this long and the
    /// tool tells the model nobody answered.
    pub question_timeout: std::time::Duration,
}

impl Default for PermissionSettings {
    fn default() -> Self {
        Self {
            // A card waits for its answer; the run waiting on it does not
            // hold a run slot meanwhile (`supervisor::RunSlot`).
            timeout: None,
            // A pending question holds its run slot.
            question_timeout: std::time::Duration::from_secs(15 * 60),
        }
    }
}

/// Full server settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSettings {
    pub host: String,
    pub port: u16,
    /// Bearer token. `None` means unauthenticated local development only.
    pub api_key: Option<String>,
    /// Deliberate acknowledgment required for a non-loopback bind together
    /// with an api key.
    pub remote_bind_acknowledged: bool,
    /// Serve `/v1/metrics` and `/api/v1/metrics` without the bearer check
    /// (default: metrics require authentication when a key is configured).
    pub metrics_public: bool,
    /// Explicit CORS allow-list; empty means same-origin only (no CORS).
    pub cors_origins: Vec<String>,
    /// Maximum request body size (JSON APIs).
    pub body_limit_bytes: usize,
    /// Per-request timeout for JSON APIs. Streaming endpoints (SSE, SSE
    /// upgrades) are exempt.
    pub request_timeout: std::time::Duration,
    pub execution: ExecutionLimits,
    pub events: EventSettings,
    pub permissions: PermissionSettings,
    /// Message Gateway (v0.13): Discord adapter when configured.
    pub gateway: GatewaySettings,
    /// Token budgets; the default sets no limit.
    pub budgets: crate::budgets::BudgetSettings,
    /// The daily owner digest; posted only with a Discord notify channel.
    pub digest: crate::digest::DigestSettings,
    /// The deployment's public origin (scheme + host), used to build the
    /// OAuth callback URL for `auth: "oauth"` MCP servers. Falls back to
    /// `AGENTOS_PUBLIC_URL`, then the local loopback default.
    pub public_base_url: Option<String>,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 4096,
            api_key: None,
            remote_bind_acknowledged: false,
            metrics_public: false,
            cors_origins: Vec::new(),
            body_limit_bytes: 1024 * 1024,
            request_timeout: std::time::Duration::from_secs(30),
            execution: ExecutionLimits::default(),
            events: EventSettings::default(),
            permissions: PermissionSettings::default(),
            gateway: GatewaySettings::default(),
            budgets: crate::budgets::BudgetSettings::default(),
            digest: crate::digest::DigestSettings::default(),
            public_base_url: None,
        }
    }
}

/// Message Gateway settings (v0.13).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GatewaySettings {
    pub discord: Option<DiscordGatewaySettings>,
}

/// A further bot the gateway runs next to the main one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtraBotSettings {
    pub application_id: String,
    /// `None` when neither an inline token nor its variable is set; the
    /// bot is then skipped with a warning.
    pub bot_token: Option<String>,
    pub identity_package: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscordGatewaySettings {
    pub application_id: Option<String>,
    pub public_key: Option<String>,
    pub bot_token: Option<String>,
    pub guild_allowlist: Vec<String>,
    pub channel_allowlist: Vec<String>,
    /// `installation_id, user_id -> principal` binding rows.
    pub user_bindings: Vec<(String, String, String)>,
    /// Principal -> the only tools its chat turns may use. An unlisted
    /// `operator` is unrestricted; any other unlisted principal has none.
    pub principal_tools: std::collections::BTreeMap<String, Vec<String>>,
    /// Bot user ids handled like people when they @mention this bot.
    pub peer_bots: Vec<String>,
    /// One conversation per thread for everyone in it.
    pub shared_thread_sessions: bool,
    /// Further bots served by this process, each with its own persona.
    pub extra_bots: Vec<ExtraBotSettings>,
    pub studio_base_url: Option<String>,
    pub notify_channel: Option<String>,
    /// Legacy channel scope entries. Chat still requires an explicit mention.
    pub chat_channels: Vec<String>,
    /// `queue` (default), `interrupt`, or `steer`.
    pub busy_input_mode: Option<String>,
    /// Gateway transport: `interactions` (default) or `ws`.
    pub transport: Option<String>,
    /// Quiet hours for notify-channel notifications; `None` = off.
    pub quiet_hours: Option<crate::quiet_hours::QuietHours>,
    /// Gateway message locale; `None` = `"en"`. Checked by
    /// [`ServerSettings::validate`].
    pub locale: Option<String>,
    /// Message id -> template overrides (ADR 0039). Checked by
    /// [`ServerSettings::validate`].
    pub templates: std::collections::BTreeMap<String, String>,
}

impl DiscordGatewaySettings {
    /// The message catalog these settings describe: the configured locale
    /// plus the operator's template overrides.
    pub fn message_catalog(
        &self,
    ) -> Result<agentos_gateway::Catalog, agentos_gateway::CatalogError> {
        agentos_gateway::Catalog::new(
            self.locale
                .as_deref()
                .unwrap_or(agentos_gateway::i18n::DEFAULT_LOCALE),
            &self.templates,
        )
    }
}

impl ServerSettings {
    /// Applies a JSONC `[server]` section over the defaults.
    ///
    /// Flags (CLI) are applied by the caller afterwards so they always win.
    pub fn from_config_section(section: &agentos::config::ServerSection) -> Self {
        let mut settings = Self::default();
        if let Some(host) = &section.host {
            settings.host = host.clone();
        }
        if let Some(port) = section.port {
            settings.port = port;
        }
        if let Some(api_key) = &section.api_key {
            settings.api_key = Some(api_key.clone());
        }
        if let Some(ack) = section.security_acknowledge_remote_bind {
            settings.remote_bind_acknowledged = ack;
        }
        if let Some(metrics_public) = section.metrics_public {
            settings.metrics_public = metrics_public;
        }
        if let Some(cors) = &section.cors_origins {
            settings.cors_origins = cors.clone();
        }
        if let Some(body_limit) = section.body_limit_bytes {
            // Body limits below one byte-sized page invite request RCEs in
            // both directions: a zero limit rejects everything, an
            // unbounded limit invites memory pressure. Clamp to sane bounds.
            settings.body_limit_bytes = body_limit.clamp(1024, 64 * 1024 * 1024) as usize;
        }
        if let Some(timeout_secs) = section.request_timeout_seconds {
            settings.request_timeout = std::time::Duration::from_secs(timeout_secs.max(1));
        }
        if let Some(exec) = &section.execution {
            if let Some(max_concurrent) = exec.max_concurrent_runs {
                settings.execution.max_concurrent_runs = max_concurrent.max(1);
            }
            if let Some(max_queued) = exec.max_queued_runs {
                // A zero-capacity queue cannot ever accept a submission;
                // clamp to the floor so the bounded queue stays usable.
                settings.execution.max_queued_runs = max_queued.max(1);
            }
            if let Some(grace) = exec.shutdown_grace_seconds {
                settings.execution.shutdown_grace = std::time::Duration::from_secs(grace.max(1));
            }
            if let Some(resume) = exec.resume_after_restart {
                settings.execution.resume_after_restart = resume;
            }
        }
        if let Some(events) = &section.events {
            if let Some(retention) = events.retention_hours {
                settings.events.retention_hours = retention;
            }
            if let Some(buffer) = events.subscriber_buffer_size {
                settings.events.subscriber_buffer_size = buffer.max(16);
            }
            if let Some(heartbeat) = events.heartbeat_seconds {
                settings.events.heartbeat = std::time::Duration::from_secs(heartbeat.max(1));
            }
        }
        if let Some(permissions) = &section.permissions {
            if let Some(timeout) = permissions.timeout_seconds {
                settings.permissions.timeout = Some(std::time::Duration::from_secs(timeout.max(1)));
            }
            if let Some(timeout) = permissions.question_timeout_seconds {
                settings.permissions.question_timeout =
                    std::time::Duration::from_secs(timeout.max(1));
            }
        }
        if let Some(budgets) = &section.budgets {
            // A zero limit would refuse every turn; it is read as "not set".
            let limit = |value: Option<u64>| value.filter(|tokens| *tokens > 0);
            settings.budgets = crate::budgets::BudgetSettings {
                daily_tokens_per_bot: limit(budgets.daily_tokens_per_bot),
                daily_tokens_per_user: limit(budgets.daily_tokens_per_user),
                daily_tokens_global: limit(budgets.daily_tokens_global),
                max_tokens_per_turn: limit(budgets.max_tokens_per_turn),
                owner_exempt: budgets.owner_exempt.unwrap_or(true),
            };
        }
        if let Some(digest) = &section.digest {
            settings.digest = crate::digest::DigestSettings {
                enabled: digest.enabled.unwrap_or(true),
                // Checked when the config file is parsed; a section built in
                // code is clamped onto the clock.
                hour_utc: digest.hour_utc.unwrap_or(0).min(23),
            };
        }
        if let Some(gateway) = &section.gateway {
            if let Some(discord) = &gateway.discord {
                settings.gateway.discord = Some(DiscordGatewaySettings {
                    application_id: discord.application_id.clone(),
                    public_key: discord.public_key.clone(),
                    bot_token: discord.bot_token.clone(),
                    guild_allowlist: discord.guild_allowlist.clone().unwrap_or_default(),
                    channel_allowlist: discord.channel_allowlist.clone().unwrap_or_default(),
                    user_bindings: discord
                        .user_bindings
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|binding| {
                            (
                                binding.installation_id.unwrap_or_default(),
                                binding.user_id,
                                binding.principal,
                            )
                        })
                        .collect(),
                    principal_tools: discord.principal_tools.clone().unwrap_or_default(),
                    peer_bots: discord.peer_bots.clone().unwrap_or_default(),
                    shared_thread_sessions: discord.shared_thread_sessions.unwrap_or(false),
                    extra_bots: discord
                        .extra_bots
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|bot| ExtraBotSettings {
                            bot_token: bot.bot_token.clone().or_else(|| {
                                bot.bot_token_env
                                    .as_deref()
                                    .and_then(|name| std::env::var(name).ok())
                                    .filter(|token| !token.is_empty())
                            }),
                            application_id: bot.application_id,
                            identity_package: bot.identity_package.map(Into::into),
                        })
                        // A bot that cannot connect is left out of the roster
                        // entirely. Kept in it, the other bots would treat it
                        // as a peer and a thread addressed to it would go quiet.
                        .filter(|bot| {
                            let usable = bot.bot_token.is_some();
                            if !usable {
                                tracing::warn!(
                                    application_id = %bot.application_id,
                                    "extra discord bot has no token; left out"
                                );
                            }
                            usable
                        })
                        .collect(),
                    studio_base_url: discord.studio_base_url.clone(),
                    notify_channel: discord.notify_channel.clone(),
                    chat_channels: discord.chat_channels.clone().unwrap_or_default(),
                    busy_input_mode: discord.busy_input_mode.clone(),
                    transport: {
                        // Unknown values fall back to the default
                        // transport with a loud log, never a boot failure.
                        let value = discord.transport.clone().unwrap_or_default();
                        match value.as_str() {
                            "" | "interactions" | "ws" => Some(value).filter(|v| !v.is_empty()),
                            other => {
                                tracing::warn!(
                                    "unknown gateway transport {other:?}; falling back to interactions"
                                );
                                None
                            }
                        }
                    },
                    // Validated when the config file is parsed; a section
                    // built in code that fails validation turns quiet
                    // hours off with a loud log, never a boot failure.
                    quiet_hours: discord.quiet_hours.as_ref().and_then(|section| {
                        match section.minutes() {
                            Ok((start, end, offset)) => {
                                Some(crate::quiet_hours::QuietHours::new(start, end, offset))
                            }
                            Err(error) => {
                                tracing::warn!("{error}; quiet hours disabled");
                                None
                            }
                        }
                    }),
                    locale: discord.locale.clone(),
                    templates: discord.templates.clone().unwrap_or_default(),
                });
            }
        }
        settings
    }

    /// Rejects insecure combinations before anything binds to a socket.
    pub fn validate(&self) -> Result<(), SettingsError> {
        if let Some(discord) = &self.gateway.discord {
            discord
                .message_catalog()
                .map_err(SettingsError::GatewayMessages)?;
            if let Some(conflict) = discord.bot_conflict() {
                return Err(SettingsError::GatewayBots(conflict));
            }
        }
        if self.is_loopback_bind() {
            return Ok(());
        }
        if self.api_key.is_none() {
            return Err(SettingsError::RemoteWithoutAuth);
        }
        if !self.remote_bind_acknowledged {
            return Err(SettingsError::RemoteWithoutAcknowledgment);
        }
        Ok(())
    }

    /// Whether the configured host binds to a loopback interface only.
    pub fn is_loopback_bind(&self) -> bool {
        let host = self
            .host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']');
        if host.eq_ignore_ascii_case("localhost") {
            return true;
        }
        host.parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(true) // unix-socket-ish or unresolvable → let bind() fail
    }
}

/// Settings validation failures.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error(
        "binding a non-loopback interface without authentication is refused; \
         configure `server.api_key` (or pass --api-key) to require a bearer token"
    )]
    RemoteWithoutAuth,
    #[error(
        "binding a non-loopback interface requires the deliberate security \
         acknowledgment: set `server.securityAcknowledgeRemoteBind = true` in the \
         config (or pass --acknowledge-remote-bind)"
    )]
    RemoteWithoutAcknowledgment,
    #[error("server.gateway.discord: {0}")]
    GatewayMessages(agentos_gateway::CatalogError),
    #[error("server.gateway.discord: {0}")]
    GatewayBots(String),
}

impl DiscordGatewaySettings {
    /// Two bots that share an application id or a token cannot run side by
    /// side: one id means the wrong token posts a bot's messages, and one
    /// token means two sockets that both answer. Names the application ids
    /// involved, never a token.
    pub fn bot_conflict(&self) -> Option<String> {
        let main_id = self.application_id.as_deref();
        let mut seen: Vec<(&str, Option<&str>)> = main_id
            .map(|id| (id, self.bot_token.as_deref()))
            .into_iter()
            .collect();
        for bot in &self.extra_bots {
            let id = bot.application_id.as_str();
            let token = bot.bot_token.as_deref();
            if seen.iter().any(|(other, _)| *other == id) {
                return Some(format!("application id {id} is configured for two bots"));
            }
            if let Some((other, _)) = seen
                .iter()
                .find(|(_, other)| token.is_some() && *other == token)
            {
                return Some(format!("bots {other} and {id} use the same bot token"));
            }
            seen.push((id, token));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::ServerSettings;
    use agentos::config::{ServerExecutionSection, ServerSection};

    #[test]
    fn bots_sharing_an_id_or_a_token_are_refused() {
        use super::{DiscordGatewaySettings, ExtraBotSettings};
        let extra = |id: &str, token: &str| ExtraBotSettings {
            application_id: id.into(),
            bot_token: Some(token.into()),
            identity_package: None,
        };
        let roster = |extra_bots| DiscordGatewaySettings {
            application_id: Some("main".into()),
            bot_token: Some("token-main".into()),
            extra_bots,
            ..Default::default()
        };
        assert_eq!(
            roster(vec![extra("a", "token-a"), extra("b", "token-b")]).bot_conflict(),
            None
        );
        let same_id = roster(vec![extra("a", "token-a"), extra("a", "token-b")]).bot_conflict();
        assert!(
            same_id
                .as_deref()
                .is_some_and(|m| m.contains("application id a"))
        );
        let main_id = roster(vec![extra("main", "token-a")]).bot_conflict();
        assert!(
            main_id
                .as_deref()
                .is_some_and(|m| m.contains("application id main"))
        );
        let same_token = roster(vec![extra("a", "token-main")])
            .bot_conflict()
            .expect("shared token");
        assert!(same_token.contains("main") && same_token.contains(" a "));
        assert!(
            !same_token.contains("token-main"),
            "a token is never printed"
        );
    }

    #[test]
    fn zero_limits_clamp_to_usable_minimums() {
        let section = ServerSection {
            body_limit_bytes: Some(0),
            execution: Some(ServerExecutionSection {
                max_queued_runs: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let settings = ServerSettings::from_config_section(&section);
        assert_eq!(
            settings.execution.max_queued_runs, 1,
            "a zero queue can accept nothing"
        );
        assert_eq!(settings.body_limit_bytes, 1024, "below 1 KiB clamps up");
    }

    #[test]
    fn budgets_are_off_unless_configured() {
        use crate::budgets::BudgetSettings;
        let none = ServerSettings::from_config_section(&ServerSection::default());
        assert_eq!(none.budgets, BudgetSettings::default());
        assert!(!none.budgets.is_configured());
        assert!(none.budgets.owner_exempt);

        let section = ServerSection {
            budgets: Some(agentos::config::ServerBudgetsSection {
                daily_tokens_per_bot: Some(2_000_000),
                daily_tokens_per_user: Some(200_000),
                daily_tokens_global: Some(0),
                max_tokens_per_turn: Some(150_000),
                owner_exempt: Some(false),
            }),
            ..Default::default()
        };
        let settings = ServerSettings::from_config_section(&section);
        assert_eq!(
            settings.budgets,
            BudgetSettings {
                daily_tokens_per_bot: Some(2_000_000),
                daily_tokens_per_user: Some(200_000),
                daily_tokens_global: None,
                max_tokens_per_turn: Some(150_000),
                owner_exempt: false,
            },
            "a zero limit is read as not set"
        );
    }

    #[test]
    fn oversized_body_limit_clamps_to_sane_maximum() {
        let section = ServerSection {
            body_limit_bytes: Some(u64::MAX),
            ..Default::default()
        };
        let settings = ServerSettings::from_config_section(&section);
        assert_eq!(settings.body_limit_bytes, 64 * 1024 * 1024);
    }

    #[test]
    fn in_range_values_pass_through() {
        let section = ServerSection {
            body_limit_bytes: Some(4096),
            execution: Some(ServerExecutionSection {
                max_queued_runs: Some(7),
                ..Default::default()
            }),
            ..Default::default()
        };
        let settings = ServerSettings::from_config_section(&section);
        assert_eq!(settings.body_limit_bytes, 4096);
        assert_eq!(settings.execution.max_queued_runs, 7);
    }

    fn gateway_section(locale: Option<&str>, templates: &[(&str, &str)]) -> ServerSection {
        ServerSection {
            gateway: Some(agentos::config::ServerGatewaySection {
                discord: Some(agentos::config::gateway_discord::GatewayDiscordSection {
                    locale: locale.map(str::to_owned),
                    templates: Some(
                        templates
                            .iter()
                            .map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
                            .collect(),
                    ),
                    ..Default::default()
                }),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn gateway_locale_and_templates_are_checked_at_start() {
        let settings = ServerSettings::from_config_section(&gateway_section(
            Some("en"),
            &[("workflow.failed.title", "FAILED {workflow}")],
        ));
        settings.validate().expect("valid templates");
        let discord = settings.gateway.discord.as_ref().expect("discord");
        let catalog = discord.message_catalog().expect("catalog");
        assert_eq!(
            catalog.render("workflow.failed.title", &[("workflow", &"wf-1")]),
            "FAILED wf-1"
        );

        let unknown_locale = ServerSettings::from_config_section(&gateway_section(Some("fr"), &[]))
            .validate()
            .expect_err("unknown locale");
        assert!(
            unknown_locale.to_string().contains("\"fr\""),
            "{unknown_locale}"
        );

        let bad_placeholder = ServerSettings::from_config_section(&gateway_section(
            None,
            &[("workflow.failed.title", "{gate} failed")],
        ))
        .validate()
        .expect_err("foreign placeholder");
        assert!(
            bad_placeholder.to_string().contains("`{gate}`"),
            "{bad_placeholder}"
        );
    }
}
