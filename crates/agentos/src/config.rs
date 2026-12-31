//! AgentOS configuration.
//!
//! **JSONC is the primary user-facing format** — `agentos.jsonc`, project
//! root (or `.agentos/agentos.jsonc`), with standard JSON as a compatible
//! subset; comments and trailing commas are accepted. `agentos.toml`
//! remains fully supported for existing installations (see the migration
//! guide); when both formats exist in one directory, loading is a
//! deterministic conflict error so no file is silently ignored.
//!
//! Precedence (highest first), validated before execution:
//! 1. CLI flags (applied by the CLI layer)
//! 2. Environment variables (`AGENTOS_*`)
//! 3. Project configuration file (`agentos.jsonc` / legacy TOML)
//! 4. User-global configuration (`~/.config/agentos/agentos.jsonc`)
//! 5. Builder defaults
//!
//! Security-sensitive settings (`permissions`, `server.api_key`) are
//! merged conservatively: a project definition conflicts with a differing
//! user-global definition rather than silently overriding it. Secrets
//! resolve from the environment (`apiKeyEnv`); inline credentials are
//! accepted for ephemeral use but deliberately discouraged.
//!
//! The SDK runtime never depends on configuration files — `Config` is a
//! convenience layer that feeds providers and defaults into the builder.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Validated configuration sections (all fields optional; `None` falls
/// through the precedence chain).
///
/// ```toml
/// [agent]
/// name = "default"
/// max_turns = 50
///
/// [model]
/// name = "anthropic/claude-sonnet-4-5"
///
/// [workspace]
/// root = "."
///
/// [permissions]
/// default = "ask"              # allow | ask | deny
/// remember_approvals = true
///
/// [permissions.tools]
/// shell = "allow"              # per-tool override
///
/// [sessions]
/// enabled = true
/// db = ".agentos/sessions.sqlite3"
/// database_url_env = "AGENTOS_DATABASE_URL"
///
/// [server]
/// host = "127.0.0.1"
/// port = 8089
/// api_key = "secret"           # prefer the AGENTOS_API_KEY env over files
///
/// [context]
/// compaction = "sliding"       # none | sliding | summarize
/// soft_tokens = 100000         # compaction trigger threshold
/// read_file_elide_unchanged = false  # byte-exact re-read elision (opt-in)
///
/// [skills]
/// enabled = true
/// global = true                # also read ~/.agents/skills
///
/// [mcpServers.stdio-echo]
/// command = "/path/to/server"
/// args = ["--flag"]
/// env = { "KEY" = "value" }
/// ```
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Schema URL for editor tooling; kept for round-tripping, never
    /// interpreted.
    #[serde(rename = "$schema")]
    pub json_schema: Option<String>,
    pub user: Option<UserSection>,
    pub agent: Option<AgentSection>,
    /// Colors of the terminal chat: `"auto"` follows the terminal, light or
    /// dark (the default); `/theme` in `agentos code` lists the others.
    pub theme: Option<String>,
    /// How much of each tool call the terminal chat shows: `"collapsed"`,
    /// `"preview"` (the default) or `"expanded"`. A click opens one, and
    /// `/tools` changes all of them until the chat ends.
    #[serde(rename = "toolCalls")]
    pub tool_calls: Option<ToolCallView>,
    /// How the terminal chat asks before a tool runs: `"list"` (the default)
    /// has one answer per row, chosen with the arrows and enter or by number;
    /// `"letters"` has them in one row, answered with y, a or n.
    #[serde(rename = "permissionCards")]
    pub permission_cards: Option<PermissionCards>,
    /// The color of the dragon in the terminal chat: `"green"` (the default),
    /// `"cyan"`, `"blue"`, `"violet"`, `"pink"`, `"red"` or `"gold"`, or one
    /// of the dark ones: `"onyx"`, `"obsidian"`, `"midnight"` or `"shadow"`.
    #[serde(rename = "mascotColor")]
    pub mascot_color: Option<MascotColor>,
    /// A bare model spec (`..."openai/gpt-5"`) or a `[model]` section
    /// (`name = "..."`).
    #[serde(deserialize_with = "deserialize_model_spec")]
    pub model: Option<ModelSection>,
    /// Models tried in order when `model` fails after its retries with an
    /// error another provider could fix (transport, timeout, 5xx, rate
    /// limit, authentication or quota). Each entry is
    /// `"<provider>/<model-id>"` and must resolve at startup. Empty or
    /// absent keeps the single-model behaviour.
    pub fallback_models: Option<Vec<String>>,
    /// Seconds a model that failed is skipped before it is probed again
    /// (default 300). `0` tries it first on every request.
    pub fallback_cooldown_seconds: Option<u64>,
    #[serde(rename = "workspace")]
    pub workspace: Option<WorkspaceSection>,
    pub permissions: Option<PermissionsSection>,
    pub sessions: Option<SessionsSection>,
    pub server: Option<ServerSection>,
    pub context: Option<ContextSection>,
    pub skills: Option<SkillsSection>,
    /// Hierarchical Knowledge Base (v0.9, ADR 0029).
    pub knowledge: Option<KnowledgeSection>,
    /// Conversational memory backend (v0.15, ADR 0040).
    pub memory: Option<MemorySection>,
    /// MCP servers by name, in the form other agents use too. Read into
    /// `mcp.servers`, the older place for them.
    #[serde(rename = "mcpServers")]
    pub mcp_servers: Option<std::collections::BTreeMap<String, McpServerEntry>>,
    pub mcp: Option<McpSection>,
    /// Sandbox budget for Code Mode MCP execution (ADR 0027).
    #[serde(alias = "codeMode")]
    pub code_mode: Option<CodeModeSection>,
    pub agents: Option<AgentsSection>,
    /// Operator companion identity (v0.12 milestone). Presentation-only;
    /// see `agentos-identity`.
    pub identity: Option<IdentitySection>,
    /// Named provider instances, keyed by the prefix used in
    /// `<instance>/<model-id>` model specs.
    pub providers: Option<std::collections::BTreeMap<String, ProviderEntry>>,
    /// Coding workers (`agentos worker`) the agent hands coding tasks to.
    pub coding: Option<CodingSection>,
    /// Scheduled SQLite snapshots written by `agentos serve`. Absent = on
    /// with the defaults.
    pub backup: Option<BackupSection>,
    /// Extra host paths the agent's tools must never read or write.
    pub security: Option<SecuritySection>,
    /// Commands that run at fixed moments of a session on this computer, by
    /// event, in the form of Claude Code. Only the user's own file counts.
    pub hooks: Option<std::collections::BTreeMap<String, Vec<HookGroup>>>,
    /// Switches all hooks off.
    #[serde(rename = "disableAllHooks")]
    pub disable_all_hooks: Option<bool>,
}

/// Hooks of one event for the same tools. What AgentOS does not know in it is
/// named in a warning or ignored: such files are also written for Claude Code.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct HookGroup {
    /// The names of tools, separated by `|`, or a regular expression.
    /// Without it: all.
    pub matcher: Option<String>,
    pub hooks: Vec<HookEntry>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(default, rename_all = "camelCase")]
pub struct HookEntry {
    /// Only `command` runs.
    #[serde(rename = "type")]
    pub kind: String,
    /// A line for `sh`, or with `args` the program.
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    /// Only for calls that match, such as `Bash(git *)` or `Edit(*.ts)`.
    #[serde(rename = "if")]
    pub condition: Option<String>,
    /// Seconds it may take.
    pub timeout: Option<f64>,
    /// Runs while the agent goes on. It cannot stop anything then.
    #[serde(rename = "async")]
    pub background: bool,
    pub async_rewake: bool,
    /// `block`: what it checks is also stopped when the hook itself fails.
    pub on_failure: Option<String>,
}

/// `security`: what the agent's own tools keep away from. The server
/// already protects its state directory, the directory of the config file
/// it loaded, its databases and its backup directory; this lists more.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct SecuritySection {
    /// Absolute paths (files or directories) that file tools and the shell
    /// refuse, also through symlinks, `..` and relative spellings. A
    /// relative entry is taken relative to the config directory.
    #[serde(alias = "protectedPaths")]
    pub protected_paths: Option<Vec<String>>,
}

/// `backup`: consistent snapshots of every SQLite file the server owns,
/// one directory per snapshot set. The sets live on the same volume as the
/// databases: they cover corruption, a bad migration or an accidental
/// delete, not the loss of the disk.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct BackupSection {
    /// Whether `agentos serve` writes snapshots on a schedule (default true).
    pub enabled: Option<bool>,
    /// Where the snapshot sets go, relative to the workspace
    /// (default `.agentos/backups`).
    pub directory: Option<String>,
    /// Hours between snapshot sets (default 6, at least 1).
    #[schemars(range(min = 1))]
    pub interval_hours: Option<u64>,
    /// Newest snapshot sets to keep; older ones are deleted
    /// (default 14, at least 1).
    #[schemars(range(min = 1))]
    pub keep: Option<u32>,
}

/// Where coding tasks run: one or more `agentos worker` endpoints, tried
/// in the order listed when a task names no worker.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct CodingSection {
    pub workers: Vec<CodingWorkerEntry>,
}

/// One `agentos worker` endpoint.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct CodingWorkerEntry {
    /// Short name the agent and people use for it, such as `server` or `mac`.
    pub name: String,
    /// The worker's MCP endpoint, such as `http://worker:4097/mcp`.
    pub url: String,
    /// Environment variable holding the worker's bearer token.
    #[serde(alias = "tokenEnv")]
    pub token_env: String,
}

/// Accepts `model: "openai/gpt-5"` (string) or `model: { name = ... }`
/// (section).
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ModelSpec {
    #[default]
    #[serde(skip)]
    Absent,
    Bare(String),
    Section(ModelSection),
}

fn deserialize_model_spec<'de, D>(deserializer: D) -> Result<Option<ModelSection>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match serde::Deserialize::deserialize(deserializer)? {
        ModelSpec::Absent => Ok(None),
        ModelSpec::Bare(name) => Ok(Some(ModelSection { name: Some(name) })),
        ModelSpec::Section(section) => Ok(Some(section)),
    }
}

/// `user`: the person at this machine. Bots for other people do not use it.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct UserSection {
    /// What the agent calls you.
    pub nickname: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct AgentSection {
    pub name: Option<String>,
    /// What you call the agent. Goes before `name`.
    pub nickname: Option<String>,
    pub max_turns: Option<u32>,
    /// What the agent is for: `"coding"` (default) works on the
    /// repository in its workspace; `"assistant"` is a day-to-day helper
    /// that chats, remembers, sets reminders and hands substantial coding
    /// work to a coding agent.
    pub profile: Option<AgentProfile>,
    /// Shell command that must pass before a run that changed files may
    /// finish, such as `cargo test` or `specos check`. When it fails the
    /// model gets the output and goes on, at most 3 times. It runs in the
    /// workspace without an approval.
    #[serde(alias = "finishCheck")]
    pub finish_check: Option<String>,
}

/// How much of a tool call the terminal chat shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ToolCallView {
    /// One row.
    Collapsed,
    /// The row and the first lines of what it did.
    #[default]
    Preview,
    Expanded,
}

impl ToolCallView {
    pub const ALL: [Self; 3] = [Self::Collapsed, Self::Preview, Self::Expanded];

    /// As the configuration has it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Collapsed => "collapsed",
            Self::Preview => "preview",
            Self::Expanded => "expanded",
        }
    }
}

/// How the terminal chat asks before a tool runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PermissionCards {
    /// One answer per row, chosen with the arrows and enter or by number.
    #[default]
    List,
    /// The answers in one row, each with its letter.
    Letters,
}

impl PermissionCards {
    pub const ALL: [Self; 2] = [Self::List, Self::Letters];

    /// As the configuration has it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Letters => "letters",
        }
    }
}

/// The color of the mascot in the terminal chat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum MascotColor {
    #[default]
    Green,
    Cyan,
    Blue,
    Violet,
    Pink,
    Red,
    Gold,
    /// Charcoal all over, with a silver eye.
    Onyx,
    /// Charcoal with crimson wings and an amber eye.
    Obsidian,
    /// Navy with violet wings and an ice blue eye.
    Midnight,
    /// Plum with teal wings and a gold eye.
    Shadow,
}

impl MascotColor {
    pub const ALL: [Self; 11] = [
        Self::Green,
        Self::Cyan,
        Self::Blue,
        Self::Violet,
        Self::Pink,
        Self::Red,
        Self::Gold,
        Self::Onyx,
        Self::Obsidian,
        Self::Midnight,
        Self::Shadow,
    ];

    /// As the configuration has it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Cyan => "cyan",
            Self::Blue => "blue",
            Self::Violet => "violet",
            Self::Pink => "pink",
            Self::Red => "red",
            Self::Gold => "gold",
            Self::Onyx => "onyx",
            Self::Obsidian => "obsidian",
            Self::Midnight => "midnight",
            Self::Shadow => "shadow",
        }
    }

    /// The one with this name.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|color| color.as_str() == name)
    }
}

/// The agent's base role, which picks its system prompt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AgentProfile {
    #[default]
    Coding,
    Assistant,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ModelSection {
    pub name: Option<String>,
}

/// Protocol family of a configured provider instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    /// First-party OpenAI (`https://api.openai.com/v1`).
    Openai,
    /// First-party Anthropic Messages API.
    Anthropic,
    /// Any chat-completions endpoint: OpenRouter, Ollama, vLLM,
    /// LM Studio, LiteLLM, custom gateways. Requires `baseURL`.
    #[serde(rename = "openai-compatible")]
    OpenAiCompatible,
    /// The owner's Claude subscription, through the installed and signed-in
    /// `claude` program (Claude Code). Answers only the owner; needs no key.
    ClaudeCode,
}

/// One configured provider instance in `agentos.jsonc`.
///
/// ```jsonc
/// {
///   "openrouter": {
///     "type": "openai-compatible",
///     "baseURL": "https://openrouter.ai/api/v1",
///     "apiKeyEnv": "OPENROUTER_API_KEY"
///   }
/// }
/// ```
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ProviderEntry {
    #[serde(rename = "type")]
    pub kind: Option<ProviderKind>,
    /// Endpoint root for `openai`/`openai-compatible` instances
    /// (must include the version path, e.g. `…/v1`). Required for
    /// `openai-compatible`; defaults to the first-party endpoint for
    /// `openai` and `anthropic`.
    #[serde(rename = "baseURL")]
    pub base_url: Option<String>,
    /// Environment variable holding the credential. Defaults to
    /// `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` for the first-party types
    /// and to "no credential" for gateways (local servers need none).
    #[serde(rename = "apiKeyEnv")]
    pub api_key_env: Option<String>,
    /// Inline credential — accepted for ephemeral environments, but
    /// plaintext credential persistence is discouraged (`apiKeyEnv` is
    /// the default-respecting choice). Note many gateways settle for
    /// these two knobs; prefer `apiKeyEnv` in committed files.
    #[serde(rename = "apiKey")]
    pub api_key: Option<String>,
    /// Extra HTTP headers attached to every request of this instance
    /// (gateway routing/session headers, e.g.
    /// `"x-opencode-session": "<stable-id>"`).
    pub headers: Option<std::collections::HashMap<String, String>>,
    /// Capability declarations refine the derived set for this
    /// instance; see [`CapabilitiesOverride`].
    pub capabilities: Option<CapabilitiesOverride>,
    /// `claude-code` only: the program to run, as a name on `PATH` or a
    /// path (default `claude`).
    pub command: Option<String>,
}

impl ProviderEntry {
    /// The program of a `claude-code` instance.
    pub fn claude_command(&self) -> &str {
        self.command
            .as_deref()
            .unwrap_or(agentos_provider::claude_code::DEFAULT_COMMAND)
    }
}

/// The provider types, as told in error messages.
const PROVIDER_KINDS: &str = "openai, anthropic, openai-compatible or claude-code";

impl ProviderKind {
    /// String used in configuration (`"type"` key).
    pub fn as_config_str(&self) -> &'static str {
        match self {
            ProviderKind::Openai => "openai",
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::OpenAiCompatible => "openai-compatible",
            ProviderKind::ClaudeCode => "claude-code",
        }
    }
}

impl std::str::FromStr for ProviderKind {
    type Err = String;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "openai" => Ok(ProviderKind::Openai),
            "anthropic" => Ok(ProviderKind::Anthropic),
            "openai-compatible" => Ok(ProviderKind::OpenAiCompatible),
            "claude-code" => Ok(ProviderKind::ClaudeCode),
            other => Err(format!("expected {PROVIDER_KINDS}; got {other:?}")),
        }
    }
}

/// Operator-declared capability refinements for a provider instance.
/// Explicit declarations override the set derived from the protocol
/// family; `true` declares the operator trusts the endpoint to support
/// the feature, `false` marks it as unreachable (fail fast).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct CapabilitiesOverride {
    pub streaming: Option<bool>,
    #[serde(rename = "toolCalling")]
    pub tool_calling: Option<bool>,
    #[serde(rename = "parallelToolCalls")]
    pub parallel_tool_calls: Option<bool>,
    #[serde(rename = "structuredOutput")]
    pub structured_output: Option<bool>,
    pub reasoning: Option<bool>,
    pub vision: Option<bool>,
    #[serde(rename = "usageReporting")]
    pub usage_reporting: Option<bool>,
    #[serde(rename = "modelDiscovery")]
    pub model_discovery: Option<bool>,
    /// Maximum context tokens for the models behind this instance.
    #[serde(rename = "contextWindow")]
    pub context_window: Option<u64>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct WorkspaceSection {
    pub root: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct PermissionsSection {
    pub default: Option<String>,
    pub remember_approvals: Option<bool>,
    /// Auto mode for the owner's runs: `ask` raises a card for every call
    /// that needs one; `shadow` does the same and records what `auto` would
    /// have done; `auto` runs clear calls by itself. The default is `auto`
    /// in a chat in the terminal and `ask` everywhere else.
    pub mode: Option<crate::auto_mode::Mode>,
    /// `<provider>/<model-id>` that judges calls the rules of auto mode
    /// cannot. Without it, all of those raise a card, but a chat in the
    /// terminal uses the small model of Claude or its own model.
    #[serde(alias = "reviewerModel")]
    pub reviewer_model: Option<String>,
    pub tools: Option<std::collections::HashMap<String, String>>,
    /// MCP-aware rules for Code Mode tool calls (ADR 0036).
    #[serde(rename = "mcp")]
    pub mcp: Option<McpPermissionsSection>,
}

/// Rule planes for underlying MCP tool calls. Precedence is fixed by the
/// resolver: exact id → longest `flag_*` → server rule → `default`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct McpPermissionsSection {
    pub default: Option<String>,
    pub servers: Option<std::collections::HashMap<String, String>>,
    pub tools: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct SessionsSection {
    pub enabled: Option<bool>,
    pub db: Option<String>,
    /// Environment variable containing the production PostgreSQL URL.
    /// Keeping the secret out of the JSONC file is intentional.
    pub database_url_env: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ServerSection {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub api_key: Option<String>,
    /// Deliberate acknowledgment permitting a non-loopback bind together
    /// with an api key (the server refuses otherwise).
    pub security_acknowledge_remote_bind: Option<bool>,
    /// Expose the metrics endpoints without authentication (loopback
    /// deployments). Metrics require a bearer token when unset.
    pub metrics_public: Option<bool>,
    /// Explicit CORS allow-list; empty/absent means same-origin only.
    pub cors_origins: Option<Vec<String>>,
    /// Maximum request body size in bytes (JSON APIs default 1 MiB).
    pub body_limit_bytes: Option<u64>,
    /// Per-request JSON timeout in seconds (default 30; SSE/WS exempt).
    pub request_timeout_seconds: Option<u64>,
    /// Execution-plane limits.
    pub execution: Option<ServerExecutionSection>,
    /// Event pipeline and streaming behavior.
    pub events: Option<ServerEventsSection>,
    /// Headless permission broker behavior.
    pub permissions: Option<ServerPermissionsSection>,
    /// Message Gateway (v0.13).
    pub gateway: Option<ServerGatewaySection>,
    /// Token budgets. Absent means no limit of any kind.
    pub budgets: Option<ServerBudgetsSection>,
    /// Daily owner digest posted to the Discord `notify_channel`.
    pub digest: Option<ServerDigestSection>,
}

/// The daily owner digest: one message a day in the Discord notify channel
/// that summarises the previous UTC day from stored data (runs, tokens,
/// backups, Discord health, reminders). It needs a `notify_channel`.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ServerDigestSection {
    /// Post the digest (default true when a notify channel is configured).
    pub enabled: Option<bool>,
    /// UTC hour (0 to 23) at which the previous day's digest is posted
    /// (default 0, just after UTC midnight).
    #[serde(deserialize_with = "deserialize_digest_hour")]
    #[schemars(range(min = 0, max = 23))]
    pub hour_utc: Option<u8>,
}

/// Rejects an hour that is not on the clock while the config is parsed.
fn deserialize_digest_hour<'de, D>(deserializer: D) -> Result<Option<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let hour: Option<u8> = serde::Deserialize::deserialize(deserializer)?;
    match hour {
        Some(hour) if hour > 23 => Err(serde::de::Error::custom(format!(
            "digest.hour_utc {hour} is not an hour from 0 to 23"
        ))),
        hour => Ok(hour),
    }
}

/// Token budgets for gateway chat turns. Every limit is optional and counts
/// input plus output tokens. Daily limits reset at 00:00 UTC.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ServerBudgetsSection {
    /// Tokens one bot may use per UTC day, over all its users.
    pub daily_tokens_per_bot: Option<u64>,
    /// Tokens one Discord user may use per UTC day with one bot. Turns
    /// started by peer bots share one bucket per bot under this limit.
    pub daily_tokens_per_user: Option<u64>,
    /// Tokens the whole process may use per UTC day, over all bots.
    pub daily_tokens_global: Option<u64>,
    /// Tokens one execution may use before it is stopped. Checked before
    /// each model request, for every execution the server runs.
    pub max_tokens_per_turn: Option<u64>,
    /// Exempt the `operator` principal from `daily_tokens_per_user`
    /// (default true). The per-bot and global limits always apply.
    pub owner_exempt: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ServerExecutionSection {
    /// Maximum concurrently running executions (default 4).
    pub max_concurrent_runs: Option<usize>,
    /// Maximum queued executions; saturation answers 503 (default 32).
    pub max_queued_runs: Option<usize>,
    /// Grace period for active executions on shutdown, seconds (default 30).
    pub shutdown_grace_seconds: Option<u64>,
    /// Let a run that a restart cuts off go on from its last saved step
    /// (default false). This covers runs started through the API and turns in
    /// Discord. A permission card that waits stays open.
    #[serde(alias = "resumeAfterRestart")]
    pub resume_after_restart: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ServerEventsSection {
    /// Durable event retention in hours (default 24; 0 = current sweep only).
    pub retention_hours: Option<u64>,
    /// Per-execution live subscriber buffer (default 512).
    pub subscriber_buffer_size: Option<usize>,
    /// SSE heartbeat interval seconds (default 15).
    pub heartbeat_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ServerPermissionsSection {
    /// Headless approval timeout seconds; default deny (default 300).
    pub timeout_seconds: Option<u64>,
    /// Seconds an `ask_user` question waits for an answer before the
    /// model is told nobody answered (default 900).
    pub question_timeout_seconds: Option<u64>,
}

/// Message Gateway settings (v0.13 §3). The Discord adapter is the
/// first provider; adapters are provider-neutral channels of the same
/// gateway, not workflows.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ServerGatewaySection {
    /// Discord adapter configuration (presence enables the adapter).
    pub discord: Option<gateway_discord::GatewayDiscordSection>,
}

/// Namespace the Discord section under its own path so provider keys
/// never muddy the server config namespace.
pub mod gateway_discord {
    /// A further Discord bot served by the same process.
    #[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields, default)]
    pub struct ExtraBot {
        /// The bot's application (and user) id.
        pub application_id: String,
        /// Bot token. Prefer `bot_token_env`.
        pub bot_token: Option<String>,
        /// Environment variable holding the bot token.
        pub bot_token_env: Option<String>,
        /// Identity package directory (`SOUL.md` + avatar) the bot speaks as.
        pub identity_package: Option<String>,
    }

    /// Discord adapter settings for the message gateway.
    #[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields, default)]
    pub struct GatewayDiscordSection {
        /// Discord application id (informational; the public key is
        /// what the interaction endpoint verifies).
        pub application_id: Option<String>,
        /// Hex-encoded Ed25519 public key of the Discord application.
        pub public_key: Option<String>,
        /// Bot token for REST delivery. Prefer injecting via the secret
        /// system; never store it in Agent Studio browser storage.
        pub bot_token: Option<String>,
        /// Allowed guild ids. Empty = no guild restriction (loopback
        /// deployments); a non-loopback bind MUST list its guilds.
        pub guild_allowlist: Option<Vec<String>>,
        /// Allowed channel ids. Empty = no channel restriction.
        pub channel_allowlist: Option<Vec<String>>,
        /// Explicit Discord user -> AgentOS principal bindings.
        pub user_bindings: Option<Vec<BindingUser>>,
        /// Tools each principal's chat turns may use: principal name to
        /// exact tool names (for example `"member": ["read_file", "grep",
        /// "memory_recall"]`). A listed principal gets exactly those tools.
        /// A principal not listed here gets every tool if it is `operator`
        /// and none otherwise (`peer` has none too).
        pub principal_tools: Option<std::collections::BTreeMap<String, Vec<String>>>,
        /// Discord user ids of other bots (for example a second AgentOS
        /// persona) whose messages are handled like a person's. Every
        /// other bot is ignored. A peer must @mention this bot each time
        /// and needs its own `user_bindings` row, so two bots never
        /// answer each other without being addressed.
        pub peer_bots: Option<Vec<String>>,
        /// One conversation per Discord thread shared by everyone in it,
        /// instead of one per person (default `false`). Each message is
        /// prefixed with its author's name so the agent can tell them apart.
        pub shared_thread_sessions: Option<bool>,
        /// More bots served by this same process, each with its own
        /// persona. They share the allowlists, bindings and tool limits
        /// above, keep separate conversations, and treat each other as
        /// peer bots.
        pub extra_bots: Option<Vec<ExtraBot>>,
        /// Agent Studio base URL for deep links in messages.
        pub studio_base_url: Option<String>,
        /// Channel that receives attention notifications (approvals
        /// requested, workflow failures). Absent = no notifications.
        pub notify_channel: Option<String>,
        /// Legacy channel scope entries. Chat still requires an explicit
        /// mention in every server channel.
        pub chat_channels: Option<Vec<String>>,
        /// What a new message does while its conversation is busy:
        /// `queue` (default), `interrupt`, or `steer` (next safe boundary).
        pub busy_input_mode: Option<String>,
        /// Gateway transport: `"interactions"` (default; Discord posts
        /// to the public endpoint URL) or `"ws"` (bot connects outbound
        /// to Discord's gateway socket — no public URL needed).
        pub transport: Option<String>,
        /// Quiet hours for notify-channel notifications. While the
        /// window is open, workflow completions and gate failures are
        /// held and sent as one digest per channel when it closes;
        /// approval requests, workflow failures, permission cards and
        /// MCP sign-in notices still go immediately. Absent = off.
        #[serde(deserialize_with = "deserialize_quiet_hours")]
        pub quiet_hours: Option<QuietHoursSection>,
        /// Language of gateway messages. Only `"en"` (the default) is
        /// available; any other value fails the server start.
        pub locale: Option<String>,
        /// Per-message wording overrides: message id (for example
        /// `"workflow.failed.title"`) to template text with the id's
        /// `{placeholders}`. Unknown ids, unknown placeholders and text
        /// over a Discord limit fail the server start. The id list is in
        /// docs/guides/configuration.md.
        pub templates: Option<std::collections::BTreeMap<String, String>>,
    }

    /// A daily quiet window on a fixed UTC offset (no DST, no time zone
    /// database). `start` later than `end` wraps midnight.
    #[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct QuietHoursSection {
        /// Local start time, 24-hour `HH:MM` (for example `"22:00"`).
        #[schemars(pattern(r"^([01][0-9]|2[0-3]):[0-5][0-9]$"))]
        pub start: String,
        /// Local end time, 24-hour `HH:MM` (for example `"07:00"`).
        #[schemars(pattern(r"^([01][0-9]|2[0-3]):[0-5][0-9]$"))]
        pub end: String,
        /// Fixed offset of the local clock from UTC, `+HH:MM` or
        /// `-HH:MM` (default `"+00:00"`).
        #[schemars(pattern(r"^[+-]((0[0-9]|1[0-3]):[0-5][0-9]|14:00)$"))]
        pub utc_offset: Option<String>,
    }

    impl QuietHoursSection {
        /// `(start, end, offset)` in minutes: start and end since local
        /// midnight, offset east of UTC. The error names the bad key.
        pub fn minutes(&self) -> Result<(u16, u16, i32), String> {
            let start = parse_clock(&self.start).ok_or_else(|| {
                format!(
                    "quiet_hours.start {:?} is not a 24-hour HH:MM time",
                    self.start
                )
            })?;
            let end = parse_clock(&self.end).ok_or_else(|| {
                format!("quiet_hours.end {:?} is not a 24-hour HH:MM time", self.end)
            })?;
            if start == end {
                return Err(format!(
                    "quiet_hours.start and quiet_hours.end are both {:?}; the window would be empty",
                    self.start
                ));
            }
            let offset = match &self.utc_offset {
                None => 0,
                Some(raw) => parse_utc_offset(raw).ok_or_else(|| {
                    format!(
                        "quiet_hours.utc_offset {raw:?} is not a UTC offset like \"+07:00\" or \"-05:30\""
                    )
                })?,
            };
            Ok((start, end, offset))
        }
    }

    /// `HH:MM` (00:00 to 23:59) as minutes since midnight.
    fn parse_clock(raw: &str) -> Option<u16> {
        let (hours, minutes) = raw.split_once(':')?;
        if hours.len() != 2 || minutes.len() != 2 {
            return None;
        }
        let hours: u16 = hours.parse().ok().filter(|h| *h < 24)?;
        let minutes: u16 = minutes.parse().ok().filter(|m| *m < 60)?;
        Some(hours * 60 + minutes)
    }

    /// `+HH:MM` / `-HH:MM` (at most 14 hours) as signed minutes.
    fn parse_utc_offset(raw: &str) -> Option<i32> {
        let sign = match raw.chars().next()? {
            '+' => 1,
            '-' => -1,
            _ => return None,
        };
        let minutes = i32::from(parse_clock(&raw[1..])?);
        (minutes <= 14 * 60).then_some(sign * minutes)
    }

    /// Validates quiet hours while the config is parsed, so a bad time
    /// fails the load with the key and value named.
    fn deserialize_quiet_hours<'de, D>(
        deserializer: D,
    ) -> Result<Option<QuietHoursSection>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let section: Option<QuietHoursSection> = serde::Deserialize::deserialize(deserializer)?;
        if let Some(section) = &section {
            section.minutes().map_err(serde::de::Error::custom)?;
        }
        Ok(section)
    }

    /// One binding row. Channel membership is never authorization.
    #[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields, default)]
    pub struct BindingUser {
        /// Discord installation id (may be empty; then empty matches).
        pub installation_id: Option<String>,
        /// Discord user id.
        pub user_id: String,
        /// AgentOS principal label (v0.13: the single shared-token
        /// deployment principal is `"operator"`).
        pub principal: String,
    }
}

/// Operator-selectable companion identity (v0.12). Presentation-only
/// configuration: the package cannot alter authorization or policy
/// (enforced structurally by `agentos-identity`, not trusted here).
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct IdentitySection {
    /// Path of the identity package directory containing `SOUL.md`
    /// (for example `./identities/orbi`). Relative paths resolve against
    /// the config source root. A missing or invalid package falls back
    /// to the built-in neutral identity at startup — it never blocks
    /// AgentOS from starting.
    pub package: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ContextSection {
    pub compaction: Option<String>,
    pub soft_tokens: Option<u64>,
    /// v0.7: byte-exact unchanged-read elision for `read_file`. Default
    /// `false` (opt-in; Jev-consulted, see ADR 0026). Also settable via
    /// the `AGENTOS_READ_ELIDE_UNCHANGED` environment variable.
    #[serde(default)]
    pub read_file_elide_unchanged: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct SkillsSection {
    pub enabled: Option<bool>,
    pub global: Option<bool>,
    /// Additional search roots for skill packages (alternating with the
    /// built-ins `.agents/skills` and `~/.agents/skills`). Relative paths
    /// resolve against the config source root, `~/` is your home. In a
    /// folder of plugins each skill is called `plugin:skill`.
    pub directories: Option<Vec<String>>,
}

/// The `[knowledge]` section: hierarchical Knowledge Base (ADR 0029).
///
/// ```toml
/// [knowledge]
/// enabled = true
///
/// [knowledge.project]
/// name = "platform"
/// repositories = ["../api", "../web"]   # relative to this repository
/// ```
///
/// The project declaration defines cross-repository membership for
/// resolution: when the agent runs inside a declared repository, the
/// project scope binds at the project root.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct KnowledgeSection {
    /// Knowledge Base availability (default: enabled).
    pub enabled: Option<bool>,
    /// Explicit project relationship shared across related repositories.
    pub project: Option<KnowledgeProjectSection>,
}

/// `memory`: where conversational memory lives. Absent = `local`.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct MemorySection {
    /// `local` (default, SQLite, no setup), `memoryos` or `off`.
    pub backend: Option<MemoryBackend>,
    /// `local`: database path relative to the workspace
    /// (default `.agentos/memory.sqlite3`).
    pub db: Option<String>,
    /// `memoryos`: server base URL, such as `http://localhost:8080`.
    pub url: Option<String>,
    /// `memoryos`: environment variable holding the API key.
    pub api_key_env: Option<String>,
    /// `memoryos`: base scope (default `agent:agentos`). Each person gets
    /// `<scope>.<installation>.<principal>.<guild or _>.<user>`.
    pub scope: Option<String>,
    /// `memoryos`: per-request timeout in milliseconds (default 5000).
    pub timeout_ms: Option<u64>,
    /// How long a chat turn waits for recalled memory before it runs
    /// without it, in milliseconds (default 1500). Any backend.
    pub recall_timeout_ms: Option<u64>,
    /// `local`: recorded messages older than this many days are deleted
    /// (default 180; 0 keeps them forever). MemoryOS manages its own.
    pub message_retention_days: Option<u32>,
    /// `local`: facts forgotten or superseded more than this many days ago
    /// are deleted (default 30; 0 keeps them forever). Active facts are
    /// never deleted.
    pub forgotten_fact_retention_days: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum MemoryBackend {
    Local,
    Memoryos,
    Off,
}

/// `[knowledge.project]`: declares the project a repository belongs to.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct KnowledgeProjectSection {
    /// Human-facing project name.
    pub name: Option<String>,
    /// Project root directory; defaults to the parent of the repository.
    pub root: Option<String>,
    /// Member repository paths relative to the project root.
    pub repositories: Vec<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct McpSection {
    pub servers: Option<std::collections::BTreeMap<String, McpServerEntry>>,
    /// How agents reach MCP capabilities: `"code"` (default, ADR 0027) or
    /// `"direct"` (legacy adapter path for compatibility).
    #[serde(alias = "executionMode")]
    pub execution_mode: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct McpServerEntry {
    /// `"stdio"` (default) or `"http"`.
    #[serde(default, alias = "type")]
    pub transport: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    /// Streamable HTTP endpoint (when set, `command` is ignored).
    pub url: Option<String>,
    /// Extra HTTP headers for the Streamable HTTP transport.
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// Per-request deadline for this server, in milliseconds, including
    /// its connection handshake (the `timeout` field from Claude Code
    /// conventions reads as milliseconds too). Falls through to the default
    /// when unset.
    #[serde(alias = "timeout", alias = "timeoutMs")]
    pub timeout_ms: Option<u64>,
    /// `"oauth"` selects the MCP OAuth 2.1 flow (metadata discovery,
    /// dynamic client registration, PKCE, token cache) for HTTP
    /// servers. Unset = static headers only.
    #[serde(default)]
    pub auth: Option<String>,
    /// Believe the server when it marks a tool as read-only, and run those
    /// tools without an approval, like the built-in reading tools. Only for a
    /// server you trust: the mark is its own claim. Rules in
    /// `permissions.mcp` still come first.
    #[serde(default, alias = "trustReadOnly")]
    pub trust_read_only: bool,
    /// Where a stdio server starts; `None` is the folder of this process.
    /// Set by the program that hosts the agent, never by a config file.
    #[serde(skip)]
    pub folder: Option<std::path::PathBuf>,
    /// Take `command`, `env` and `headers` as they are, without `${VAR}`.
    /// For an entry that came from another program, which must not read this
    /// process's environment.
    #[serde(skip)]
    pub literal: bool,
    /// An extension brought this entry (`crate::extensions`).
    #[serde(skip)]
    pub of_extension: bool,
}

/// The `[code_mode]` section: sandbox runtime budget (ADR 0027).
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct CodeModeSection {
    #[serde(alias = "timeoutSeconds")]
    pub timeout_seconds: Option<u64>,
    #[serde(alias = "memoryBytes")]
    pub memory_bytes: Option<usize>,
    #[serde(alias = "stackBytes")]
    pub stack_bytes: Option<usize>,
    #[serde(alias = "maxOutputBytes")]
    pub max_output_bytes: Option<usize>,
}

/// The `[agents]` section: subagent identities available for delegation.
///
/// ```toml
/// [agents]
/// max_concurrent = 4
/// max_depth = 2
///
/// [agents.list.explorer]
/// model = "claude-haiku-4-5"
/// system = "You explore code and report facts tersely."
/// max_turns = 16
/// isolation = "shared"        # or "git_worktree"
/// ```
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct AgentsSection {
    /// Defaults to true when `agents.list` is non-empty.
    pub enabled: Option<bool>,
    pub max_concurrent: Option<usize>,
    pub max_depth: Option<u8>,
    /// Identity name → entry.
    pub list: Option<std::collections::BTreeMap<String, AgentEntry>>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct AgentEntry {
    pub model: Option<String>,
    pub system: Option<String>,
    pub tools: Option<Vec<String>>,
    pub max_turns: Option<u32>,
    /// `shared` (default) or `git_worktree`.
    pub isolation: Option<String>,
}

/// Parse/serialization errors surfaced by [`Config`]-style loaders.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading config file {0:?}: {1}")]
    Read(std::path::PathBuf, std::io::Error),
    #[error("parsing config: {0}")]
    Parse(toml::de::Error),
    #[error("invalid permission name {0:?}; expected allow, ask or deny")]
    InvalidPermission(String),
    #[error("parsing config file {path:?}: {message}")]
    InvalidJsonc { path: PathBuf, message: String },
    #[error(
        "{0} exists in both formats (agentos.jsonc and agentos.toml); agentos.jsonc is the \
         primary format and no file is silently ignored — remove or migrate one of them \
         (see docs/guides/configuration.md)"
    )]
    AmbiguousFormat(String),
    #[error(
        "configuration conflict for {key} between {project:?} and the user-global config: \
         values differ; resolve explicitly (a differing security-sensitive setting is not \
         silently overridden)"
    )]
    SecurityConflict { key: String, project: PathBuf },
    #[error("invalid provider entry {instance:?}: {message}")]
    InvalidProvider { instance: String, message: String },
    #[error("invalid MCP tool pattern {pattern:?}: {reason}")]
    InvalidMcpPattern { pattern: String, reason: String },
    #[error(
        "missing credential for provider instance {instance:?}: set the `{env}` \
         environment variable"
    )]
    MissingCredential { instance: String, env: String },
}

/// Deterministic layered merge across the user-global and project
/// configuration: ordinary keys are project-wins; the security-sensitive
/// keys (`server.api_key`, `permissions`) conflict on divergence instead
/// of silently overriding.
fn merge_layered(
    global: Config,
    project: Config,
    global_path: PathBuf,
    project_path: PathBuf,
) -> Result<Config, ConfigError> {
    if let (Some(project), Some(global)) = (project.server.as_ref(), global.server.as_ref()) {
        let key_project = project.api_key.as_deref();
        let key_global = global.api_key.as_deref();
        if key_project.is_some() && key_global.is_some() && key_project != key_global {
            return Err(ConfigError::SecurityConflict {
                key: "server.api_key".to_owned(),
                project: project_path,
            });
        }
        let _ = global_path;
    }
    Ok(Config {
        json_schema: project.json_schema.or(global.json_schema),
        user: project.user.clone().or_else(|| global.user.clone()),
        agent: match (project.agent.clone(), global.agent.clone()) {
            // A project with settings of its own for the agent, but no name
            // for it, leaves it the nickname it has everywhere.
            (Some(mut agent), Some(everywhere)) if agent.name.is_none() => {
                agent.nickname = agent.nickname.or(everywhere.nickname);
                Some(agent)
            }
            (project, global) => project.or(global),
        },
        theme: project.theme.clone().or_else(|| global.theme.clone()),
        tool_calls: project.tool_calls.or(global.tool_calls),
        permission_cards: project.permission_cards.or(global.permission_cards),
        mascot_color: project.mascot_color.or(global.mascot_color),
        model: project.model.clone().or_else(|| global.model.clone()),
        fallback_models: project
            .fallback_models
            .clone()
            .or_else(|| global.fallback_models.clone()),
        fallback_cooldown_seconds: project
            .fallback_cooldown_seconds
            .or(global.fallback_cooldown_seconds),
        workspace: project
            .workspace
            .clone()
            .or_else(|| global.workspace.clone()),
        permissions: match (project.permissions.clone(), global.permissions.clone()) {
            (Some(project), Some(global)) => {
                if project != global {
                    return Err(ConfigError::SecurityConflict {
                        key: "permissions".to_owned(),
                        project: project_path,
                    });
                }
                Some(project)
            }
            (project, global) => project.or(global),
        },
        sessions: project.sessions.clone().or_else(|| global.sessions.clone()),
        server: project.server.clone().or_else(|| global.server.clone()),
        context: project.context.clone().or_else(|| global.context.clone()),
        skills: project.skills.clone().or_else(|| global.skills.clone()),
        memory: project.memory.clone().or_else(|| global.memory.clone()),
        knowledge: project
            .knowledge
            .clone()
            .or_else(|| global.knowledge.clone()),
        // Both files have theirs in `mcp` by now.
        mcp_servers: None,
        mcp: match (project.mcp.clone(), global.mcp.clone()) {
            // The servers a person has everywhere, and those of the project;
            // for one with the same name the project says how it runs.
            (Some(mut mcp), Some(everywhere)) => {
                let mut servers = everywhere.servers.unwrap_or_default();
                servers.extend(mcp.servers.take().unwrap_or_default());
                mcp.servers = Some(servers);
                mcp.execution_mode = mcp.execution_mode.or(everywhere.execution_mode);
                Some(mcp)
            }
            (project, global) => project.or(global),
        },
        code_mode: project
            .code_mode
            .clone()
            .or_else(|| global.code_mode.clone()),
        agents: project.agents.clone().or_else(|| global.agents.clone()),
        identity: project.identity.clone().or_else(|| global.identity.clone()),
        providers: project
            .providers
            .clone()
            .or_else(|| global.providers.clone()),
        coding: project.coding.clone().or_else(|| global.coding.clone()),
        backup: project.backup.clone().or_else(|| global.backup.clone()),
        security: project.security.clone().or_else(|| global.security.clone()),
        // A project that was cloned must not run its commands.
        hooks: global.hooks.clone(),
        disable_all_hooks: global.disable_all_hooks,
    })
}

/// Validates a configured provider entry and builds the provider
/// instance it describes. This is the single construction site shared by
/// the CLI and any config-file-driven SDK embedder; pure-SDK consumers
/// construct providers directly instead.
pub fn construct_provider(
    instance: &str,
    entry: &ProviderEntry,
) -> Result<Arc<dyn agentos_core::provider::Provider>, ConfigError> {
    use agentos_core::provider::Capabilities;
    use agentos_provider::{
        AnthropicConfig, AnthropicProvider, ClaudeCodeConfig, ClaudeCodeProvider, OpenAiConfig,
        OpenAiProvider,
    };

    if entry.command.is_some() && entry.kind != Some(ProviderKind::ClaudeCode) {
        return Err(ConfigError::InvalidProvider {
            instance: instance.to_owned(),
            message: "`command` is only for type claude-code".to_owned(),
        });
    }
    let capabilities = entry.capabilities.map(|overrides| {
        let base = match entry.kind {
            Some(ProviderKind::OpenAiCompatible) => Capabilities::compatible_gateway_assumptions(),
            Some(ProviderKind::ClaudeCode) => agentos_provider::claude_code::default_capabilities(),
            _ => Capabilities::verified_protocol_defaults(),
        };
        let mut resolved = base;
        resolved.streaming = overrides.streaming.unwrap_or(base.streaming);
        resolved.tool_calling = overrides.tool_calling.unwrap_or(base.tool_calling);
        resolved.parallel_tool_calls = overrides
            .parallel_tool_calls
            .unwrap_or(base.parallel_tool_calls);
        resolved.structured_output = overrides
            .structured_output
            .unwrap_or(base.structured_output);
        resolved.reasoning = overrides.reasoning.unwrap_or(base.reasoning);
        resolved.vision = overrides.vision.unwrap_or(base.vision);
        resolved.usage_reporting = overrides.usage_reporting.unwrap_or(base.usage_reporting);
        resolved.model_discovery = overrides.model_discovery.unwrap_or(base.model_discovery);
        resolved.context_window = overrides.context_window.or(base.context_window);
        resolved
    });

    // Extra headers: operator-declared, plus the OpenCode Go routing
    // session header injected automatically when absent (the gateway
    // rejects requests without `x-opencode-session`; it wants a stable
    // per-conversation id for routing + prompt caching).
    let mut extra_headers: Vec<(String, String)> = entry
        .headers
        .iter()
        .flat_map(|headers| headers.iter().map(|(k, v)| (k.clone(), v.clone())))
        .collect();
    extra_headers.sort();
    let base_url_for_gateway_check = entry
        .base_url
        .clone()
        .unwrap_or_else(|| "https://api.openai.com/v1".to_owned());
    if opencode_gateway(&base_url_for_gateway_check)
        && !extra_headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("x-opencode-session"))
    {
        extra_headers.push(("x-opencode-session".to_owned(), opencode_session_id()));
    }

    let credential = match (entry.api_key.clone(), entry.api_key_env.clone()) {
        (Some(_), Some(_)) => {
            return Err(ConfigError::InvalidProvider {
                instance: instance.to_owned(),
                message: "declare either apiKey or apiKeyEnv, not both".to_owned(),
            });
        }
        (key, env) => (key, env),
    };
    let resolve_credential = |instance: &str, default_env: &str| -> Result<String, ConfigError> {
        match &credential {
            (Some(_), Some(_)) => unreachable!("checked above"),
            (Some(key), None) => Ok(key.clone()),
            (None, Some(env)) => std::env::var(env).map_err(|_| ConfigError::MissingCredential {
                instance: instance.to_owned(),
                env: env.clone(),
            }),
            (None, None) => Ok(std::env::var(default_env).unwrap_or_default()),
        }
    };

    match entry.kind {
        Some(ProviderKind::Anthropic) => {
            let api_key = resolve_credential(instance, "ANTHROPIC_API_KEY")?;
            AnthropicProvider::new(AnthropicConfig {
                name: instance.to_owned(),
                api_key: agentos_provider::anthropic::Secret::new(api_key),
                capabilities,
                extra_headers: extra_headers.clone(),
                ..AnthropicConfig::default()
            })
            .map(|p| Arc::new(p) as Arc<dyn agentos_core::provider::Provider>)
            .map_err(|e| ConfigError::InvalidProvider {
                instance: instance.to_owned(),
                message: e.to_string(),
            })
        }
        Some(ProviderKind::Openai) => {
            let api_key = resolve_credential(instance, "OPENAI_API_KEY")?;
            OpenAiProvider::new(OpenAiConfig {
                name: instance.to_owned(),
                api_key,
                base_url: entry
                    .base_url
                    .clone()
                    .unwrap_or_else(|| "https://api.openai.com/v1".to_owned()),
                capabilities,
                extra_headers: extra_headers.clone(),
                ..OpenAiConfig::default()
            })
            .map(|p| Arc::new(p) as Arc<dyn agentos_core::provider::Provider>)
            .map_err(|e| ConfigError::InvalidProvider {
                instance: instance.to_owned(),
                message: e.to_string(),
            })
        }
        Some(ProviderKind::ClaudeCode) => {
            // Refused, not ignored: someone who sets a key here expects it
            // to be used.
            if entry.base_url.is_some()
                || entry.headers.is_some()
                || !matches!(credential, (None, None))
            {
                return Err(ConfigError::InvalidProvider {
                    instance: instance.to_owned(),
                    message: "claude-code uses the login of the `claude` program and takes no \
                              baseURL, headers, apiKey or apiKeyEnv; for the Claude API with a \
                              key use type anthropic"
                        .to_owned(),
                });
            }
            Ok(Arc::new(ClaudeCodeProvider::new(ClaudeCodeConfig {
                name: instance.to_owned(),
                command: entry.claude_command().to_owned(),
                capabilities,
                ..ClaudeCodeConfig::default()
            })))
        }
        Some(ProviderKind::OpenAiCompatible) => {
            let base_url = entry
                .base_url
                .clone()
                .ok_or_else(|| ConfigError::InvalidProvider {
                    instance: instance.to_owned(),
                    message: "openai-compatible instances require baseURL".to_owned(),
                })?;
            OpenAiProvider::new(OpenAiConfig {
                name: instance.to_owned(),
                api_key: match &credential {
                    (Some(_), Some(_)) => unreachable!("checked above"),
                    (Some(key), None) => key.clone(),
                    (None, Some(env)) => {
                        std::env::var(env).map_err(|_| ConfigError::MissingCredential {
                            instance: instance.to_owned(),
                            env: env.clone(),
                        })?
                    }
                    (None, None) => String::new(),
                },
                base_url,
                capabilities,
                extra_headers: extra_headers.clone(),
                ..OpenAiConfig::default()
            })
            .map(|p| Arc::new(p) as Arc<dyn agentos_core::provider::Provider>)
            .map_err(|e| ConfigError::InvalidProvider {
                instance: instance.to_owned(),
                message: e.to_string(),
            })
        }
        None => Err(ConfigError::InvalidProvider {
            instance: instance.to_owned(),
            message: format!("missing provider type; expected {PROVIDER_KINDS}"),
        }),
    }
}

impl Config {
    /// Loads configuration with layered precedence: the project-local
    /// file (`agentos.jsonc`, failing over to legacy TOML) and the
    /// user-global `agentos.jsonc`. Project settings win for ordinary
    /// keys; differing security-sensitive settings (`server.api_key`,
    /// `permissions`) across layers conflict instead of silently
    /// overriding.
    pub fn load(root: &Path) -> Result<Config, ConfigError> {
        let project_path = Self::project_config_path(root);
        let global_path = Self::user_global_path();

        let global: Option<(Config, PathBuf)> = global_path
            .filter(|p| p.is_file())
            .map(|p| Self::read_jsonc(&p).map(|config| (config, p)))
            .transpose()?;

        let project: Option<(Config, PathBuf)> = match &project_path {
            Some(project) if project.is_file() => {
                Self::load_single(root)?.map(|config| (config, project.clone()))
            }
            _ => None,
        };

        match (global, project) {
            (None, None) => Ok(Config::default()),
            (Some((global, _)), None) => Ok(global),
            (None, Some((project, _))) => Ok(project),
            (Some((global, global_path)), Some((project, project_path))) => {
                merge_layered(global, project, global_path, project_path)
            }
        }
    }

    /// Loads the one project configuration file under `root`, enforcing
    /// the format rule (JSONC primary, legacy TOML fallback, both =
    /// deterministic conflict).
    fn load_single(root: &Path) -> Result<Option<Config>, ConfigError> {
        let jsonc = [
            root.join("agentos.jsonc"),
            root.join(".agentos/agentos.jsonc"),
        ]
        .into_iter()
        .find(|p| p.is_file());
        let toml = [root.join("agentos.toml"), root.join(".agentos/config.toml")]
            .into_iter()
            .find(|p| p.is_file());
        match (jsonc, toml) {
            (Some(_), Some(_)) => Err(ConfigError::AmbiguousFormat(
                root.join("agentos.jsonc").display().to_string(),
            )),
            (Some(path), None) => Self::read_jsonc(&path).map(Some),
            (None, Some(path)) => {
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| ConfigError::Read(path.clone(), e))?;
                let config: Config = toml::from_str(&text).map_err(ConfigError::Parse)?;
                Ok(Some(config.with_servers_in_mcp()))
            }
            (None, None) => Ok(None),
        }
    }

    pub(crate) fn project_config_path(root: &Path) -> Option<PathBuf> {
        [
            root.join("agentos.jsonc"),
            root.join(".agentos/agentos.jsonc"),
            root.join("agentos.toml"),
            root.join(".agentos/config.toml"),
        ]
        .into_iter()
        .find(|p| p.is_file())
    }

    /// The configuration file for every project of this person, which may not
    /// exist yet. `None` when there is no place for one.
    pub fn user_file() -> Option<PathBuf> {
        Self::user_global_path()
    }

    /// `~/.config/agentos/agentos.jsonc`, or the file `AGENTOS_USER_CONFIG`
    /// names. An empty value means none: a run that must not depend on whose
    /// machine it is on.
    fn user_global_path() -> Option<PathBuf> {
        if let Some(path) = std::env::var_os("AGENTOS_USER_CONFIG") {
            return Some(PathBuf::from(path)).filter(|path| !path.as_os_str().is_empty());
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return Some(
                    PathBuf::from(home)
                        .join(".config")
                        .join("agentos")
                        .join("agentos.jsonc"),
                );
            }
        }
        None
    }

    /// The secret values the configuration under `root` carries or points
    /// at: literal tokens and keys (`bot_token`, `apiKey`, `Authorization`
    /// headers, secret-named MCP `env` entries) and the values of the
    /// environment variables it names (`bot_token_env`, `apiKeyEnv`,
    /// `token_env`). Read from the same files as [`Config::load`]. The
    /// caller registers them with `agentos_core::secrets` so tool output
    /// that contains one is masked. A file that does not parse yields none:
    /// `load` reports that error.
    pub fn secret_values(root: &Path) -> Vec<String> {
        let files = [Self::project_config_path(root), Self::user_global_path()];
        let extensions = Self::user_folder().map(|folder| folder.join("extensions"));
        let extensions = extensions.map(|folder| crate::extensions::files(&folder));
        let files = files.into_iter().flatten().filter(|path| path.is_file());
        let mut found = Vec::new();
        for path in files.chain(extensions.into_iter().flatten()) {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let is_toml = path
                .extension()
                .is_some_and(|extension| extension == "toml");
            let parsed: Option<serde_json::Value> = if is_toml {
                toml::from_str::<toml::Value>(&text)
                    .ok()
                    .and_then(|value| serde_json::to_value(value).ok())
            } else {
                json5::from_str(&text).ok()
            };
            if let Some(value) = parsed {
                collect_secret_values(&value, None, &|name| std::env::var(name).ok(), &mut found);
            }
        }
        found
    }

    /// The configuration files [`Config::load`] reads for `root`, as they
    /// are named on disk (a symlink is not resolved here). Empty when there
    /// is none.
    pub fn loaded_files(root: &Path) -> Vec<PathBuf> {
        [Self::project_config_path(root), Self::user_global_path()]
            .into_iter()
            .flatten()
            .filter(|path| path.is_file())
            .collect()
    }

    /// The folder of the user's configuration file.
    pub fn user_folder() -> Option<PathBuf> {
        Some(Self::user_global_path()?.parent()?.to_path_buf())
    }

    pub(crate) fn read_jsonc(path: &Path) -> Result<Config, ConfigError> {
        let text =
            std::fs::read_to_string(path).map_err(|e| ConfigError::Read(path.to_owned(), e))?;
        let config: Config = json5::from_str(&text).map_err(|e| ConfigError::InvalidJsonc {
            path: path.to_owned(),
            message: e.to_string(),
        })?;
        Ok(config.with_servers_in_mcp())
    }

    /// Moves `mcpServers` into `mcp.servers`, over one with the same name.
    fn with_servers_in_mcp(mut self) -> Self {
        if let Some(servers) = self.mcp_servers.take() {
            let mcp = self.mcp.get_or_insert_default();
            mcp.servers.get_or_insert_default().extend(servers);
        }
        self
    }

    /// Resolves the model spec following the precedence chain.
    pub fn model_name(&self) -> Option<String> {
        self.model.as_ref()?.name.clone()
    }

    /// Parses the base permission decision name.
    pub fn base_decision(&self) -> Option<Result<crate::policies::Decision, ConfigError>> {
        self.permissions
            .as_ref()
            .and_then(|p| p.default.as_ref())
            .map(|name| parse_permission(name))
    }

    /// Per-tool permission overrides parsed as decisions.
    pub fn tool_decisions(
        &self,
    ) -> Result<std::collections::HashMap<String, crate::policies::Decision>, ConfigError> {
        let mut map = std::collections::HashMap::new();
        if let Some(tools) = self.permissions.as_ref().and_then(|p| p.tools.as_ref()) {
            for (tool, name) in tools {
                map.insert(tool.clone(), parse_permission(name)?);
            }
        }
        Ok(map)
    }

    /// The `[permissions.mcp]` rule set the Code Mode gate resolves
    /// against (ADR 0036). An absent section means no rules: every
    /// decision falls through to read-only auto-allow and the session
    /// default — today's behavior, expressed as data.
    ///
    /// `permissions.tools` entries naming an MCP id (`"github.search"`) are
    /// exact rules too, so a deny written there still binds the gate; an
    /// exact rule under `permissions.mcp.tools` wins over one for the same id.
    pub fn mcp_permissions(&self) -> Result<crate::mcp_policy::McpToolRules, ConfigError> {
        let section = self.permissions.as_ref().and_then(|p| p.mcp.as_ref());
        let default = section
            .and_then(|section| section.default.as_deref())
            .map(parse_permission)
            .transpose()?;
        let servers = section
            .and_then(|section| section.servers.as_ref())
            .map(|map| {
                map.iter()
                    .map(|(server, name)| parse_permission(name).map(|d| (server.clone(), d)))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        let mut tools: Vec<(String, crate::policies::Decision)> = section
            .and_then(|section| section.tools.as_ref())
            .map(|map| {
                map.iter()
                    .map(|(pattern, name)| {
                        validate_mcp_pattern(pattern)?;
                        parse_permission(name).map(|d| (pattern.to_string(), d))
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        for (tool, decision) in self.tool_decisions()? {
            if tool.contains('.') && !tools.iter().any(|(pattern, _)| *pattern == tool) {
                tools.push((tool, decision));
            }
        }
        Ok(crate::mcp_policy::McpToolRules::new(
            default, servers, tools,
        ))
    }
}

/// Tool patterns name an MCP id exactly (`server.tool`) or as a
/// trailing-flag wildcard (`server.flag_*`). A typo must fail loudly —
/// a rule that silently never matches is a policy hole.
fn validate_mcp_pattern(pattern: &str) -> Result<(), ConfigError> {
    let body = pattern.strip_suffix('*').unwrap_or(pattern);
    if body.contains('*') {
        return Err(ConfigError::InvalidMcpPattern {
            pattern: pattern.to_owned(),
            reason: "exactly one trailing `*` is allowed".into(),
        });
    }
    match body.split_once('.') {
        Some((server, tail)) if !server.is_empty() && !tail.is_empty() => Ok(()),
        _ => Err(ConfigError::InvalidMcpPattern {
            pattern: pattern.to_owned(),
            reason: "patterns look like `server.tool` or `server.flag_*`".into(),
        }),
    }
}

/// Recognizes the OpenCode Go gateway by endpoint host.
fn opencode_gateway(base_url: &str) -> bool {
    let lowered = base_url.to_ascii_lowercase();
    lowered.contains("//opencode.ai/") || lowered.contains("//opencode.ai:")
}

/// The `x-opencode-session` value: `AGENTOS_OPENCODE_SESSION` env
/// override, else a stable per-process UUID (logged once). Operators who
/// want cross-restart stability can set the env or a `headers` entry.
fn opencode_session_id() -> String {
    if let Ok(value) = std::env::var("AGENTOS_OPENCODE_SESSION") {
        if !value.trim().is_empty() {
            return value.trim().to_owned();
        }
    }
    let id = uuid::Uuid::now_v7().to_string();
    tracing::debug!("opencode gateway: generated routing session id {id}");
    id
}

fn parse_permission(name: &str) -> Result<crate::policies::Decision, ConfigError> {
    match name.trim().to_ascii_lowercase().as_str() {
        "allow" => Ok(crate::policies::Decision::Allow),
        "ask" => Ok(crate::policies::Decision::Ask),
        "deny" => Ok(crate::policies::Decision::Deny),
        other => Err(ConfigError::InvalidPermission(other.to_owned())),
    }
}

/// Words that mark a configuration key as holding a secret, matched
/// against the key in lower case with punctuation removed (`bot_token`,
/// `apiKey`, `x-api-key`, `Authorization`, `client_secret`).
const SECRET_KEY_WORDS: [&str; 9] = [
    "token",
    "apikey",
    "secret",
    "password",
    "passwd",
    "authorization",
    "credential",
    "privatekey",
    "accesskey",
];

/// Walks a parsed configuration file and collects its secret values. A
/// string under a secret-named key is a secret; when that key also ends in
/// `env` its value is the name of an environment variable, and the secret
/// is that variable's value. The key of a list applies to its items.
fn collect_secret_values(
    value: &serde_json::Value,
    key: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    found: &mut Vec<String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for (name, inner) in map {
                collect_secret_values(inner, Some(name), env, found);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_secret_values(item, key, env, found);
            }
        }
        serde_json::Value::String(text) => {
            let Some(key) = key else { return };
            let key: String = key
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .map(|c| c.to_ascii_lowercase())
                .collect();
            if !SECRET_KEY_WORDS.iter().any(|word| key.contains(word)) {
                return;
            }
            if key.ends_with("env") {
                found.extend(env(text));
            } else {
                found.push(text.clone());
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod secret_value_tests {
    use super::*;

    #[test]
    fn literal_secrets_and_named_env_values_are_collected() {
        let config: serde_json::Value = json5::from_str(
            r#"{
              // comments are fine
              "model": "opencode/some-model",
              "providers": {
                "opencode": {
                  "apiKeyEnv": "TEST_PROVIDER_KEY",
                  "headers": { "Authorization": "Bearer header-secret-1", "x-trace": "plain" }
                },
                "other": { "api_key": "literal-provider-key" }
              },
              "coding": { "workers": [{ "name": "w", "url": "http://worker:4097/mcp", "token_env": "TEST_WORKER_TOKEN" }] },
              "mcp": { "servers": { "gh": { "env": { "GITHUB_TOKEN": "mcp-env-secret", "NODE_ENV": "production" } } } },
              "server": {
                "budgets": { "daily_tokens_per_bot": 1000 },
                "gateway": { "discord": {
                  "public_key": "not-a-secret-public-key",
                  "bot_token": "main-bot-token",
                  "extra_bots": [{ "application_id": "1", "bot_token_env": "TEST_EXTRA_BOT" }]
                } }
              }
            }"#,
        )
        .expect("config");
        let env = |name: &str| match name {
            "TEST_PROVIDER_KEY" => Some("provider-key-from-env".to_owned()),
            "TEST_WORKER_TOKEN" => Some("worker-token-from-env".to_owned()),
            _ => None,
        };
        let mut found = Vec::new();
        collect_secret_values(&config, None, &env, &mut found);
        found.sort();
        assert_eq!(
            found,
            [
                "Bearer header-secret-1",
                "literal-provider-key",
                "main-bot-token",
                "mcp-env-secret",
                "provider-key-from-env",
                "worker-token-from-env",
            ]
        );
    }

    #[test]
    fn secret_values_reads_the_project_config_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("agentos.jsonc"),
            r#"{ "server": { "gateway": { "discord": { "bot_token": "file-bot-token" } } } }"#,
        )
        .expect("config");
        assert!(
            Config::secret_values(dir.path()).contains(&"file-bot-token".to_owned()),
            "the bot token in the project file is found"
        );
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;

    fn entry(
        kind: Option<ProviderKind>,
        base_url: Option<&str>,
        headers: Option<std::collections::HashMap<String, String>>,
    ) -> ProviderEntry {
        ProviderEntry {
            kind,
            base_url: base_url.map(String::from),
            api_key_env: None,
            api_key: None,
            headers,
            ..ProviderEntry::default()
        }
    }

    #[test]
    fn opencode_gateway_detected() {
        assert!(opencode_gateway("https://opencode.ai/zen/go/v1"));
        assert!(opencode_gateway(
            "https://OPENCODE.AI/inference/go/openai/v1"
        ));
        assert!(!opencode_gateway("https://api.openai.com/v1"));
    }

    #[test]
    fn headers_sort_deterministically() {
        let mut headers = std::collections::HashMap::new();
        headers.insert("z-header".to_owned(), "1".to_owned());
        headers.insert("a-header".to_owned(), "2".to_owned());
        let provider = construct_provider(
            "t",
            &entry(
                Some(ProviderKind::OpenAiCompatible),
                Some("https://example.com/v1"),
                Some(headers),
            ),
        )
        .unwrap();
        let _ = provider; // construction success is the contract; header
        // order is asserted at the HTTP layer
    }

    // The auto-injection behavior is covered end-to-end in
    // crates/agentos/tests/provider_headers.rs (local HTTP server
    // capturing request headers).

    fn quiet_hours_from(jsonc: &str) -> Result<Option<(u16, u16, i32)>, String> {
        let text = format!(
            r#"{{ "server": {{ "gateway": {{ "discord": {{ "quiet_hours": {jsonc} }} }} }} }}"#
        );
        let config: Config = json5::from_str(&text).map_err(|error| error.to_string())?;
        let discord = config
            .server
            .and_then(|server| server.gateway)
            .and_then(|gateway| gateway.discord)
            .expect("discord section");
        Ok(discord
            .quiet_hours
            .map(|quiet| quiet.minutes().expect("validated at load")))
    }

    #[test]
    fn quiet_hours_parse_and_validate_at_load() {
        assert_eq!(
            quiet_hours_from(r#"{ start: "22:00", end: "07:00", utc_offset: "+07:00" }"#),
            Ok(Some((22 * 60, 7 * 60, 7 * 60)))
        );
        assert_eq!(
            quiet_hours_from(r#"{ start: "09:30", end: "17:45", utc_offset: "-05:30" }"#),
            Ok(Some((9 * 60 + 30, 17 * 60 + 45, -(5 * 60 + 30))))
        );
        assert_eq!(
            quiet_hours_from(r#"{ start: "00:00", end: "23:59" }"#),
            Ok(Some((0, 23 * 60 + 59, 0))),
            "utc_offset defaults to +00:00"
        );
        for (bad, needle) in [
            (
                r#"{ start: "24:00", end: "07:00" }"#,
                "quiet_hours.start \"24:00\"",
            ),
            (
                r#"{ start: "7:00", end: "08:00" }"#,
                "quiet_hours.start \"7:00\"",
            ),
            (
                r#"{ start: "22:00", end: "07:60" }"#,
                "quiet_hours.end \"07:60\"",
            ),
            (
                r#"{ start: "22:00", end: "22:00" }"#,
                "window would be empty",
            ),
            (
                r#"{ start: "22:00", end: "07:00", utc_offset: "07:00" }"#,
                "quiet_hours.utc_offset \"07:00\"",
            ),
            (
                r#"{ start: "22:00", end: "07:00", utc_offset: "+15:00" }"#,
                "quiet_hours.utc_offset \"+15:00\"",
            ),
            (r#"{ start: "22:00" }"#, "missing field `end`"),
            (
                r#"{ start: "22:00", end: "07:00", tz: "x" }"#,
                "unknown field `tz`",
            ),
        ] {
            let error = quiet_hours_from(bad).expect_err(bad);
            assert!(error.contains(needle), "{bad}: {error}");
        }
    }

    #[test]
    fn the_digest_hour_is_checked_at_load() {
        let digest = |jsonc: &str| -> Result<ServerDigestSection, String> {
            let text = format!(r#"{{ "server": {{ "digest": {jsonc} }} }}"#);
            let config: Config = json5::from_str(&text).map_err(|error| error.to_string())?;
            Ok(config
                .server
                .and_then(|server| server.digest)
                .expect("digest section"))
        };
        let section = digest(r#"{ enabled: false, hour_utc: 23 }"#).expect("valid");
        assert_eq!((section.enabled, section.hour_utc), (Some(false), Some(23)));
        let section = digest("{}").expect("empty");
        assert_eq!((section.enabled, section.hour_utc), (None, None));
        let error = digest(r#"{ hour_utc: 24 }"#).expect_err("24 is not an hour");
        assert!(error.contains("digest.hour_utc 24"), "{error}");
        let error = digest(r#"{ channel: "1" }"#).expect_err("unknown key");
        assert!(error.contains("unknown field `channel`"), "{error}");
    }
}
