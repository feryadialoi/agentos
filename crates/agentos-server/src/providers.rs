//! Provider + model registry (v0.12): the server-side source of truth
//! for model providers beyond the config file — verification, model
//! discovery, enable/disable, aliases, purposes, server defaults, and
//! readiness, all over typed HTTP.
//!
//! Trust model: the server process owns credentials. Config-file
//! providers (`agentos.jsonc`) keep their credentials in the file; the
//! registry records only metadata for them. Registry-added providers
//! store either an environment-variable reference (preferred) or an
//! inline secret in the same SQLite database — the same trust domain the
//! config file already uses for inline `apiKey`. Secrets are never
//! returned by reads (masked hints only), never logged, and every
//! mutation writes an audit row.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use agentos_core::provider::{Provider, ProviderError};

// ----------------------------------------------------------------- catalog

/// Live provider instances the server can route model specs against:
/// seeded from `agentos.jsonc` at startup, extended at runtime through
/// the registry endpoints. Shared with [`crate::workflows::WorkflowApi`]
/// so newly added providers reach the next started workflow.
#[derive(Default)]
pub struct ProviderCatalog {
    inner: std::sync::RwLock<BTreeMap<String, Arc<dyn Provider>>>,
}

impl ProviderCatalog {
    pub fn upsert(&self, name: &str, provider: Arc<dyn Provider>) {
        self.inner
            .write()
            .expect("provider catalog lock")
            .insert(name.to_owned(), provider);
    }

    pub fn remove(&self, name: &str) -> bool {
        self.inner
            .write()
            .expect("provider catalog lock")
            .remove(name)
            .is_some()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Provider>> {
        self.inner
            .read()
            .expect("provider catalog lock")
            .get(name)
            .cloned()
    }

    /// Ordered snapshot for engine wiring.
    pub fn snapshot(&self) -> Vec<(String, Arc<dyn Provider>)> {
        self.inner
            .read()
            .expect("provider catalog lock")
            .iter()
            .map(|(name, provider)| (name.clone(), provider.clone()))
            .collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.inner
            .read()
            .expect("provider catalog lock")
            .keys()
            .cloned()
            .collect()
    }
}

impl std::fmt::Debug for ProviderCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderCatalog")
            .field("providers", &self.names())
            .finish()
    }
}

// ---------------------------------------------------------------- registry

const KINDS: &[&str] = &["openai", "anthropic", "openai-compatible", "claude-code"];

/// Purposes an operator can mark a model for.
pub const MODEL_PURPOSES: &[&str] = &["coding", "planning", "review", "low-cost"];

/// Verification statuses (also the wire values).
pub const VERIFY_CONNECTED: &str = "connected";
pub const VERIFY_AUTH_FAILED: &str = "auth_failed";
pub const VERIFY_UNREACHABLE: &str = "unreachable";
pub const VERIFY_NO_MODELS: &str = "no_models";
pub const VERIFY_DEGRADED: &str = "degraded";
pub const VERIFY_DISABLED: &str = "disabled";

/// One verified model entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelEntry {
    /// Provider instance name (`opencode`).
    pub provider: String,
    /// Model id as the provider serves it (`glm-5.3-flash`).
    pub model: String,
    /// Operator-chosen display alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// What the model is marked for (subset of [`MODEL_PURPOSES`]).
    #[serde(default)]
    pub purposes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// `verified` (probe passed), `discovered` (listed by discovery),
    /// `failed`, or `unknown` (never verified).
    #[serde(default)]
    pub verify_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_detail: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Server default + fallback model specs (`<instance>/<model>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_model: Option<String>,
}

/// Masked credential display (never the secret itself).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialInfo {
    /// `env` (env-var reference), `stored` (server-side secret), `none`.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// Masked hint like `sk-…9f2a` for stored secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Full provider description served by `GET /api/v1/providers`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInfo {
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// `config` (owned by agentos.jsonc) or `registry` (managed here).
    pub source: String,
    pub enabled: bool,
    pub credential: CredentialInfo,
    /// Last verification outcome, when one was run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerifyState>,
    /// Model-registry summary for this instance.
    pub models: ModelsSummary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyState {
    pub status: String,
    pub checked_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelsSummary {
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub enabled: usize,
    #[serde(default)]
    pub verified: usize,
}

/// Result of one verification run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyResult {
    pub name: String,
    pub status: String,
    pub checked_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Model ids seen through discovery, when discovery succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    /// The model a probe was run against, when probing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Structured model readiness used by workflow validation + start gating.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelReadiness {
    /// Full spec as referenced (`opencode/glm-5.3-flash`).
    pub spec: String,
    /// `ready`, `not_ready` (blocks start), `unknown` (cannot verify
    /// here — start proceeds with a recorded warning).
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Durable registry state: SQLite-backed with an in-memory fallback for
/// memory-store deployments (tests, embedded SDKs).
pub struct ProviderRegistry {
    pool: Option<sqlx::SqlitePool>,
    /// In-memory mirror used when no SQLite pool exists (and the source
    /// of truth when reading, so one code path covers both).
    providers: std::sync::Mutex<BTreeMap<String, ProviderRow>>,
    models: std::sync::Mutex<Vec<ModelEntry>>,
    defaults: std::sync::Mutex<ModelDefaults>,
    verifies: std::sync::Mutex<BTreeMap<String, VerifyState>>,
}

/// One registry provider row (secrets excluded from any Serialize).
#[derive(Debug, Clone)]
pub struct ProviderRow {
    pub name: String,
    pub kind: String,
    pub base_url: Option<String>,
    pub credential_env: Option<String>,
    pub credential_secret: Option<String>,
    pub credential_hint: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub capabilities: Option<serde_json::Value>,
    pub enabled: bool,
    /// `config` rows are owned by agentos.jsonc (read-only here).
    pub source: String,
}

impl ProviderRegistry {
    /// Opens the registry, runs migrations, and **loads persisted rows
    /// into the in-memory mirrors** — UI-added providers, verified
    /// models, defaults, and verification state all survive restarts.
    pub async fn open(pool: Option<sqlx::SqlitePool>) -> Result<Self, String> {
        if let Some(pool) = &pool {
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS provider_registry (\
                 name TEXT PRIMARY KEY, kind TEXT NOT NULL, base_url TEXT, \
                 credential_env TEXT, credential_secret TEXT, credential_hint TEXT, \
                 headers_json TEXT, capabilities_json TEXT, \
                 enabled INTEGER NOT NULL DEFAULT 1, source TEXT NOT NULL DEFAULT 'registry')",
            )
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS model_registry (\
                 provider TEXT NOT NULL, model TEXT NOT NULL, alias TEXT, \
                 enabled INTEGER NOT NULL DEFAULT 1, purposes_json TEXT NOT NULL DEFAULT '[]', \
                 context_window INTEGER, verify_status TEXT NOT NULL DEFAULT 'unknown', \
                 verified_at_ms INTEGER, verify_detail TEXT, \
                 PRIMARY KEY (provider, model))",
            )
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS model_defaults (\
                 id INTEGER PRIMARY KEY CHECK (id = 1), \
                 default_model TEXT, fallback_model TEXT)",
            )
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS provider_verify (\
                 name TEXT PRIMARY KEY, status TEXT NOT NULL, detail TEXT, \
                 checked_at_ms INTEGER NOT NULL)",
            )
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
        let registry = Self {
            pool,
            providers: std::sync::Mutex::new(BTreeMap::new()),
            models: std::sync::Mutex::new(Vec::new()),
            defaults: std::sync::Mutex::new(ModelDefaults::default()),
            verifies: std::sync::Mutex::new(BTreeMap::new()),
        };
        registry.load_persisted().await?;
        Ok(registry)
    }

    /// Hydrates the in-memory mirrors from SQLite (single read pass).
    async fn load_persisted(&self) -> Result<(), String> {
        let Some(pool) = &self.pool else {
            return Ok(());
        };
        type ProviderSqlRow = (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
            String,
        );
        let provider_rows: Vec<ProviderSqlRow> = sqlx::query_as(
            "SELECT name, kind, base_url, credential_env, credential_secret, credential_hint, \
                 headers_json, capabilities_json, enabled, source FROM provider_registry",
        )
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
        {
            let mut providers = self.providers.lock().expect("registry lock");
            for (
                name,
                kind,
                base_url,
                credential_env,
                credential_secret,
                credential_hint,
                headers_json,
                capabilities_json,
                enabled,
                source,
            ) in provider_rows
            {
                let headers = headers_json
                    .as_deref()
                    .and_then(|json| serde_json::from_str::<BTreeMap<String, String>>(json).ok())
                    .unwrap_or_default();
                let capabilities = capabilities_json
                    .as_deref()
                    .and_then(|json| serde_json::from_str(json).ok());
                providers.insert(
                    name.clone(),
                    ProviderRow {
                        name,
                        kind,
                        base_url,
                        credential_env,
                        credential_secret,
                        credential_hint,
                        headers,
                        capabilities,
                        enabled: enabled != 0,
                        source,
                    },
                );
            }
        }
        type ModelSqlRow = (
            String,
            String,
            Option<String>,
            i64,
            String,
            Option<i64>,
            String,
            Option<i64>,
            Option<String>,
        );
        let model_rows: Vec<ModelSqlRow> = sqlx::query_as(
            "SELECT provider, model, alias, enabled, purposes_json, context_window, \
                 verify_status, verified_at_ms, verify_detail FROM model_registry",
        )
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
        {
            let mut models = self.models.lock().expect("registry lock");
            for (
                provider,
                model,
                alias,
                enabled,
                purposes_json,
                context_window,
                verify_status,
                verified_at_ms,
                verify_detail,
            ) in model_rows
            {
                let purposes = serde_json::from_str(&purposes_json).unwrap_or_default();
                models.push(ModelEntry {
                    provider,
                    model,
                    alias,
                    enabled: enabled != 0,
                    purposes,
                    context_window: context_window.map(|v| v as u64),
                    verify_status,
                    verified_at_ms: verified_at_ms.map(|v| v as u64),
                    verify_detail,
                });
            }
        }
        if let Ok(row) = sqlx::query_as::<_, (Option<String>, Option<String>)>(
            "SELECT default_model, fallback_model FROM model_defaults WHERE id = 1",
        )
        .fetch_one(pool)
        .await
        {
            *self.defaults.lock().expect("registry lock") = ModelDefaults {
                default_model: row.0,
                fallback_model: row.1,
            };
        }
        let verify_rows: Vec<(String, String, Option<String>, i64)> =
            sqlx::query_as("SELECT name, status, detail, checked_at_ms FROM provider_verify")
                .fetch_all(pool)
                .await
                .map_err(|e| e.to_string())?;
        {
            let mut verifies = self.verifies.lock().expect("registry lock");
            for (name, status, detail, checked_at_ms) in verify_rows {
                verifies.insert(
                    name,
                    VerifyState {
                        status,
                        detail,
                        checked_at_ms: checked_at_ms as u64,
                    },
                );
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------- loading

    /// Loads persisted registry rows and constructs their live providers
    /// into the catalog (restart-survivable UI-added providers).
    pub async fn load_into_catalog(&self, catalog: &ProviderCatalog) {
        let rows = self.provider_rows();
        for row in rows {
            if !row.enabled || row.source != "registry" {
                continue;
            }
            match self.construct(&row) {
                Ok(provider) => catalog.upsert(&row.name, provider),
                Err(error) => {
                    tracing::warn!(
                        provider = %row.name,
                        error = %error,
                        "registry provider failed to construct; it needs re-verification"
                    );
                }
            }
        }
    }

    /// Builds the runtime provider a registry row describes. This is the
    /// same construction path `agentos.jsonc` uses.
    fn construct(&self, row: &ProviderRow) -> Result<Arc<dyn Provider>, String> {
        let entry = agentos::config::ProviderEntry {
            kind: match row.kind.as_str() {
                "openai" => Some(agentos::config::ProviderKind::Openai),
                "anthropic" => Some(agentos::config::ProviderKind::Anthropic),
                "claude-code" => Some(agentos::config::ProviderKind::ClaudeCode),
                _ => Some(agentos::config::ProviderKind::OpenAiCompatible),
            },
            base_url: row.base_url.clone(),
            api_key_env: row.credential_env.clone(),
            api_key: row.credential_secret.clone(),
            headers: (!row.headers.is_empty()).then(|| {
                row.headers
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<std::collections::HashMap<String, String>>()
            }),
            capabilities: row
                .capabilities
                .clone()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("capabilities: {e}"))?,
            command: None,
        };
        agentos::config::construct_provider(&row.name, &entry).map_err(|e| e.to_string())
    }

    // ------------------------------------------------------------ handlers

    pub fn provider_rows(&self) -> Vec<ProviderRow> {
        self.providers
            .lock()
            .expect("registry lock")
            .values()
            .cloned()
            .collect()
    }

    pub fn provider_row(&self, name: &str) -> Option<ProviderRow> {
        self.providers
            .lock()
            .expect("registry lock")
            .get(name)
            .cloned()
    }

    /// Upserts a registry provider row (create + rotate + enable/disable).
    pub async fn upsert_provider(&self, row: ProviderRow) -> Result<(), String> {
        if let Some(pool) = &self.pool {
            let headers_json = serde_json::to_string(&row.headers).ok();
            let capabilities_json = row.capabilities.as_ref().map(|c| c.to_string());
            let _guard = agentos_session::sqlite::global_write_lock().lock().await;
            sqlx::query(
                "INSERT INTO provider_registry (name, kind, base_url, credential_env, \
                 credential_secret, credential_hint, headers_json, capabilities_json, \
                 enabled, source) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(name) DO UPDATE SET kind=excluded.kind, base_url=excluded.base_url, \
                 credential_env=excluded.credential_env, credential_secret=excluded.credential_secret, \
                 credential_hint=excluded.credential_hint, headers_json=excluded.headers_json, \
                 capabilities_json=excluded.capabilities_json, enabled=excluded.enabled, \
                 source=excluded.source",
            )
            .bind(&row.name)
            .bind(&row.kind)
            .bind(&row.base_url)
            .bind(&row.credential_env)
            .bind(&row.credential_secret)
            .bind(&row.credential_hint)
            .bind(headers_json)
            .bind(capabilities_json)
            .bind(i64::from(row.enabled))
            .bind(&row.source)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
        self.providers
            .lock()
            .expect("registry lock")
            .insert(row.name.clone(), row);
        Ok(())
    }

    /// Removes a registry-owned row (config-owned rows are refused).
    pub async fn remove_provider(&self, name: &str) -> Result<bool, String> {
        let row = self.provider_row(name);
        let existed = row.is_some();
        if let (Some(pool), true) = (&self.pool, existed) {
            let _guard = agentos_session::sqlite::global_write_lock().lock().await;
            sqlx::query("DELETE FROM provider_registry WHERE name = ? AND source = 'registry'")
                .bind(name)
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?;
            sqlx::query("DELETE FROM model_registry WHERE provider = ?")
                .bind(name)
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?;
            sqlx::query("DELETE FROM provider_verify WHERE name = ?")
                .bind(name)
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?;
        }
        self.providers.lock().expect("registry lock").remove(name);
        self.verifies.lock().expect("registry lock").remove(name);
        self.models
            .lock()
            .expect("registry lock")
            .retain(|m| m.provider != name);
        Ok(existed)
    }

    /// Seeds a config-file provider's metadata (no credential copies).
    /// Config rows stay in-memory: the file owns them; only verification
    /// state is tracked here.
    pub fn seed_config_provider(
        &self,
        name: &str,
        kind: &str,
        base_url: Option<String>,
        credential_source: Option<String>,
    ) {
        let (env, hint, credential_source) = match credential_source.as_deref() {
            Some(text) if text.starts_with("env:") => (Some(text[4..].to_owned()), None, "env"),
            Some(_) => (None, Some("••••".to_owned()), "stored"),
            None => (None, None, "none"),
        };
        let row = ProviderRow {
            name: name.to_owned(),
            kind: kind.to_owned(),
            base_url,
            credential_env: env,
            credential_secret: None,
            credential_hint: hint,
            headers: BTreeMap::new(),
            capabilities: None,
            enabled: true,
            source: "config".into(),
        };
        self.providers
            .lock()
            .expect("registry lock")
            .insert(name.to_owned(), row);
        let _ = credential_source;
    }

    pub async fn set_verification(&self, name: &str, state: VerifyState) {
        self.verifies
            .lock()
            .expect("registry lock")
            .insert(name.to_owned(), state.clone());
        if let Some(pool) = &self.pool {
            let _guard = agentos_session::sqlite::global_write_lock().lock().await;
            let _ = sqlx::query(
                "INSERT INTO provider_verify (name, status, detail, checked_at_ms) \
                 VALUES (?, ?, ?, ?) \
                 ON CONFLICT(name) DO UPDATE SET status=excluded.status, \
                 detail=excluded.detail, checked_at_ms=excluded.checked_at_ms",
            )
            .bind(name)
            .bind(&state.status)
            .bind(&state.detail)
            .bind(state.checked_at_ms as i64)
            .execute(pool)
            .await;
        }
    }

    pub fn verification(&self, name: &str) -> Option<VerifyState> {
        self.verifies
            .lock()
            .expect("registry lock")
            .get(name)
            .cloned()
    }

    pub fn model_entries(&self, provider: Option<&str>) -> Vec<ModelEntry> {
        self.models
            .lock()
            .expect("registry lock")
            .iter()
            .filter(|m| provider.is_none_or(|p| m.provider == p))
            .cloned()
            .collect()
    }

    pub fn model_entry(&self, provider: &str, model: &str) -> Option<ModelEntry> {
        self.models
            .lock()
            .expect("registry lock")
            .iter()
            .find(|m| m.provider == provider && m.model == model)
            .cloned()
    }

    pub async fn upsert_model(&self, entry: ModelEntry) -> Result<(), String> {
        if let Some(pool) = &self.pool {
            let purposes = serde_json::to_string(&entry.purposes).ok();
            let _guard = agentos_session::sqlite::global_write_lock().lock().await;
            sqlx::query(
                "INSERT INTO model_registry (provider, model, alias, enabled, purposes_json, \
                 context_window, verify_status, verified_at_ms, verify_detail) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(provider, model) DO UPDATE SET alias=excluded.alias, \
                 enabled=excluded.enabled, purposes_json=excluded.purposes_json, \
                 context_window=excluded.context_window, verify_status=excluded.verify_status, \
                 verified_at_ms=excluded.verified_at_ms, verify_detail=excluded.verify_detail",
            )
            .bind(&entry.provider)
            .bind(&entry.model)
            .bind(&entry.alias)
            .bind(i64::from(entry.enabled))
            .bind(purposes)
            .bind(entry.context_window.map(|v| v as i64))
            .bind(&entry.verify_status)
            .bind(entry.verified_at_ms.map(|v| v as i64))
            .bind(&entry.verify_detail)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
        self.models
            .lock()
            .expect("registry lock")
            .retain(|m| !(m.provider == entry.provider && m.model == entry.model));
        self.models.lock().expect("registry lock").push(entry);
        Ok(())
    }

    pub async fn remove_model(&self, provider: &str, model: &str) -> bool {
        if let Some(pool) = &self.pool {
            let _guard = agentos_session::sqlite::global_write_lock().lock().await;
            let _ = sqlx::query("DELETE FROM model_registry WHERE provider = ? AND model = ?")
                .bind(provider)
                .bind(model)
                .execute(pool)
                .await;
        }
        let before = self.models.lock().expect("registry lock").len();
        self.models
            .lock()
            .expect("registry lock")
            .retain(|m| !(m.provider == provider && m.model == model));
        self.models.lock().expect("registry lock").len() < before
    }

    pub fn defaults(&self) -> ModelDefaults {
        self.defaults.lock().expect("registry lock").clone()
    }

    pub async fn set_defaults(&self, defaults: ModelDefaults) -> Result<(), String> {
        if let Some(pool) = &self.pool {
            let _guard = agentos_session::sqlite::global_write_lock().lock().await;
            sqlx::query(
                "INSERT INTO model_defaults (id, default_model, fallback_model) VALUES (1, ?, ?) \
                 ON CONFLICT(id) DO UPDATE SET default_model=excluded.default_model, \
                 fallback_model=excluded.fallback_model",
            )
            .bind(&defaults.default_model)
            .bind(&defaults.fallback_model)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
        *self.defaults.lock().expect("registry lock") = defaults;
        Ok(())
    }

    /// Full provider descriptions for the HTTP surface.
    pub fn provider_infos(&self) -> Vec<ProviderInfo> {
        let models = self.models.lock().expect("registry lock");
        self.provider_rows()
            .into_iter()
            .map(|row| {
                let credential = if let Some(env) = &row.credential_env {
                    CredentialInfo {
                        source: "env".into(),
                        env: Some(env.clone()),
                        hint: None,
                    }
                } else if row.credential_secret.is_some() || row.credential_hint.is_some() {
                    CredentialInfo {
                        source: "stored".into(),
                        env: None,
                        hint: row.credential_hint.clone(),
                    }
                } else {
                    CredentialInfo {
                        source: "none".into(),
                        env: None,
                        hint: None,
                    }
                };
                let entries: Vec<&ModelEntry> =
                    models.iter().filter(|m| m.provider == row.name).collect();
                let name = row.name.clone();
                let verification = self.verification(&name);
                ProviderInfo {
                    models: ModelsSummary {
                        total: entries.len(),
                        enabled: entries.iter().filter(|m| m.enabled).count(),
                        verified: entries
                            .iter()
                            .filter(|m| m.verify_status == "verified")
                            .count(),
                    },
                    name,
                    kind: row.kind,
                    base_url: row.base_url,
                    source: row.source,
                    enabled: row.enabled,
                    credential,
                    verification,
                }
            })
            .collect()
    }
}

/// Appends an operator-action audit row (provider/model mutations). A
/// no-op when the deployment has no SQLite pool (memory mode).
pub async fn audit(
    pool: Option<&sqlx::SqlitePool>,
    action: &str,
    detail: Option<&serde_json::Value>,
) {
    let Some(pool) = pool else { return };
    let _guard = agentos_session::sqlite::global_write_lock().lock().await;
    let _ = sqlx::query(
        "INSERT INTO audit_log (ts_ms, category, actor, execution_id, session_id, action, detail_json) \
         VALUES (?, 'provider', 'operator-over-http', NULL, NULL, ?, ?)",
    )
    .bind(agentos_team::now_ms() as i64)
    .bind(action)
    .bind(detail.map(|d| d.to_string()))
    .execute(pool)
    .await;
}

// ----------------------------------------------------------- verification

/// Maps a provider error to a verification status + operator detail.
pub fn classify_provider_error(error: &ProviderError) -> (&'static str, String) {
    match error {
        ProviderError::Auth(_) => (
            VERIFY_AUTH_FAILED,
            "The credential was rejected by the endpoint; rotate it or fix the environment variable.".into(),
        ),
        ProviderError::Network(_) => (
            VERIFY_UNREACHABLE,
            "The endpoint could not be reached; check the base URL and network.".into(),
        ),
        ProviderError::RateLimited { retry_after } => (
            VERIFY_DEGRADED,
            format!(
                "The endpoint rate-limited verification{}; the credential itself works.",
                retry_after
                    .map(|d| format!(" (retry after {d:?})"))
                    .unwrap_or_default()
            ),
        ),
        ProviderError::Overloaded => (
            VERIFY_DEGRADED,
            "The endpoint is overloaded; the credential itself works.".into(),
        ),
        ProviderError::PlanLimit(detail) => (
            VERIFY_DEGRADED,
            format!("The plan's usage limit is reached ({detail}); the login itself works."),
        ),
        ProviderError::InvalidRequest(detail) | ProviderError::Protocol(detail) => (
            VERIFY_DEGRADED,
            format!("The endpoint answered unexpectedly: {detail}"),
        ),
    }
}

/// Runs a tiny real completion against `provider` (the CLI `provider
/// test` probe): proves reachability, credential, and protocol.
async fn probe(
    provider: &dyn Provider,
    model: &str,
    origin: agentos_core::model::RequestOrigin,
) -> Result<String, ProviderError> {
    let request = agentos_core::model::ModelRequest {
        model: model.to_owned(),
        system: None,
        messages: vec![agentos_core::Message::user_text("Respond with exactly: ok")],
        tools: vec![],
        max_output_tokens: 16,
        temperature: None,
        effort: None,
    };
    let mut stream = provider.complete_stream_for(request, origin).await?;
    use futures::StreamExt;
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        match event {
            Ok(agentos_core::model::ProviderEvent::TextDelta { text: delta, .. }) => {
                text.push_str(&delta);
            }
            Ok(agentos_core::model::ProviderEvent::Completed { .. }) => break,
            Ok(_) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(text)
}

/// Verifies one provider: model discovery when the endpoint supports it,
/// otherwise a probe against an explicit or default model.
// The error is axum's `Response` (128 bytes), returned straight to the handler.
#[allow(clippy::result_large_err)]
pub async fn verify_provider(
    registry: &ProviderRegistry,
    catalog: &ProviderCatalog,
    name: &str,
    requested_model: Option<String>,
    origin: agentos_core::model::RequestOrigin,
) -> Result<VerifyResult, Response> {
    let Some(provider) = catalog.get(name) else {
        return Err(crate::api::ApiError::not_found("provider instance", name).into_response());
    };
    let now = agentos_team::now_ms();
    let result = if provider.capabilities().model_discovery {
        match provider.list_models().await {
            Ok(models) => {
                let status = if models.is_empty() {
                    VERIFY_NO_MODELS
                } else {
                    VERIFY_CONNECTED
                };
                VerifyResult {
                    name: name.to_owned(),
                    status: status.to_owned(),
                    checked_at_ms: now,
                    detail: models
                        .is_empty()
                        .then(|| "The endpoint exposes no models.".to_owned()),
                    models: Some(models),
                    model: None,
                }
            }
            Err(error) => {
                let (status, detail) = classify_provider_error(&error);
                VerifyResult {
                    name: name.to_owned(),
                    status: status.to_owned(),
                    checked_at_ms: now,
                    detail: Some(detail),
                    models: None,
                    model: None,
                }
            }
        }
    } else {
        // Probe: explicit model, else a verified/default registry model.
        let model = requested_model
            .or_else(|| {
                registry
                    .model_entries(Some(name))
                    .into_iter()
                    .find(|m| m.verify_status == "verified" && m.enabled)
                    .map(|m| m.model)
            })
            .or_else(|| {
                registry
                    .defaults()
                    .default_model
                    .filter(|spec| {
                        spec.split_once('/')
                            .map(|(p, _)| p == name)
                            .unwrap_or(false)
                    })
                    .map(|spec| spec.split_once('/').expect("spec has /").1.to_owned())
            });
        match model {
            None => VerifyResult {
                name: name.to_owned(),
                status: VERIFY_DEGRADED.to_owned(),
                checked_at_ms: now,
                detail: Some(
                    "This provider cannot list models; enter a model id and verify it to prove the connection.".into(),
                ),
                models: None,
                model: None,
            },
            Some(model) => match probe(provider.as_ref(), &model, origin).await {
                Ok(_text) => VerifyResult {
                    name: name.to_owned(),
                    status: VERIFY_CONNECTED.to_owned(),
                    checked_at_ms: now,
                    detail: None,
                    models: None,
                    model: Some(model),
                },
                Err(error) => {
                    let (status, detail) = classify_provider_error(&error);
                    VerifyResult {
                        name: name.to_owned(),
                        status: status.to_owned(),
                        checked_at_ms: now,
                        detail: Some(detail),
                        models: None,
                        model: Some(model),
                    }
                }
            },
        }
    };
    registry
        .set_verification(
            name,
            VerifyState {
                status: result.status.clone(),
                checked_at_ms: result.checked_at_ms,
                detail: result.detail.clone(),
            },
        )
        .await;
    // A successful probe verifies that model; discovery marks its models.
    if result.status == VERIFY_CONNECTED {
        let entries: Vec<ModelEntry> = if let Some(models) = &result.models {
            models
                .iter()
                .map(|model| ModelEntry {
                    provider: name.to_owned(),
                    model: model.clone(),
                    alias: None,
                    enabled: false,
                    purposes: vec![],
                    context_window: None,
                    verify_status: "discovered".into(),
                    verified_at_ms: Some(result.checked_at_ms),
                    verify_detail: None,
                })
                .collect()
        } else if let Some(model) = &result.model {
            vec![ModelEntry {
                provider: name.to_owned(),
                model: model.clone(),
                alias: None,
                enabled: true,
                purposes: vec![],
                context_window: None,
                verify_status: "verified".into(),
                verified_at_ms: Some(result.checked_at_ms),
                verify_detail: None,
            }]
        } else {
            Vec::new()
        };
        for entry in entries {
            let existing = registry.model_entry(&entry.provider, &entry.model);
            if existing.is_none() {
                let _ = registry.upsert_model(entry).await;
            }
        }
    }
    Ok(result)
}

/// Classifies the readiness of every model spec a team/workflow uses.
/// Pure (no writes): validation and start gating must be side-effect
/// free. Specs that do not route to a known instance cannot be verified
/// here and come back `unknown` (start proceeds with a warning).
pub async fn model_readiness(
    registry: &ProviderRegistry,
    catalog: &ProviderCatalog,
    specs: &[String],
) -> Vec<ModelReadiness> {
    let mut out: Vec<ModelReadiness> = Vec::new();
    let mut discovery_cache: BTreeMap<String, Option<Vec<String>>> = BTreeMap::new();
    for spec in specs {
        if out.iter().any(|r| r.spec == *spec) {
            continue;
        }
        let Some((instance, model)) = spec.split_once('/') else {
            out.push(ModelReadiness {
                spec: spec.clone(),
                status: "unknown".into(),
                detail: Some(
                    "Routes to the built-in first-party provider; it cannot be verified here."
                        .into(),
                ),
            });
            continue;
        };
        let Some(provider) = catalog.get(instance) else {
            out.push(ModelReadiness {
                spec: spec.clone(),
                status: "not_ready".into(),
                detail: Some(format!(
                    "Provider instance {instance:?} is not configured on the server; add it in Models & providers."
                )),
            });
            continue;
        };
        if let Some(row) = registry.provider_row(instance) {
            if !row.enabled {
                out.push(ModelReadiness {
                    spec: spec.clone(),
                    status: "not_ready".into(),
                    detail: Some(format!("Provider instance {instance:?} is disabled.")),
                });
                continue;
            }
        }
        if let Some(entry) = registry.model_entry(instance, model) {
            if !entry.enabled {
                out.push(ModelReadiness {
                    spec: spec.clone(),
                    status: "not_ready".into(),
                    detail: Some(format!(
                        "{spec} is disabled in the model registry; enable it or pick another model."
                    )),
                });
                continue;
            }
            if entry.verify_status == "failed" {
                out.push(ModelReadiness {
                    spec: spec.clone(),
                    status: "not_ready".into(),
                    detail: Some(format!(
                        "{spec} failed its last verification{}.",
                        entry
                            .verify_detail
                            .as_deref()
                            .map(|d| format!(": {d}"))
                            .unwrap_or_default()
                    )),
                });
                continue;
            }
            if entry.verify_status == "verified" {
                out.push(ModelReadiness {
                    spec: spec.clone(),
                    status: "ready".into(),
                    detail: None,
                });
                continue;
            }
        }
        // No registry verdict: ask discovery when the endpoint supports it.
        if provider.capabilities().model_discovery {
            let models = match discovery_cache.get(instance) {
                Some(cached) => cached.clone(),
                None => {
                    let fresh = provider.list_models().await.ok();
                    discovery_cache.insert(instance.to_owned(), fresh.clone());
                    fresh
                }
            };
            match models {
                Some(list) if list.iter().any(|m| m == model) => out.push(ModelReadiness {
                    spec: spec.clone(),
                    status: "ready".into(),
                    detail: None,
                }),
                Some(_) => out.push(ModelReadiness {
                    spec: spec.clone(),
                    status: "not_ready".into(),
                    detail: Some(format!(
                        "{instance} does not list {model:?}; verify the model in Models & providers or pick one it serves."
                    )),
                }),
                None => out.push(ModelReadiness {
                    spec: spec.clone(),
                    status: "unknown".into(),
                    detail: Some(
                        "Provider discovery is unavailable right now; the model was not verified.".into(),
                    ),
                }),
            }
        } else {
            out.push(ModelReadiness {
                spec: spec.clone(),
                status: "unknown".into(),
                detail: Some(format!(
                    "{instance} cannot list models and {model:?} was never verified; verify it in Models & providers before relying on it."
                )),
            });
        }
    }
    out
}

// ------------------------------------------------------------------ bodies

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertProviderBody {
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub credential: Option<CredentialInput>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub capabilities: Option<serde_json::Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialInput {
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyBody {
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelEntryBody {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub purposes: Vec<String>,
    #[serde(default)]
    pub context_window: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDefaultsBody {
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub fallback_model: Option<String>,
}

/// Structured bad-request with a stable machine code (form UIs branch
/// on these to link the right field or settings surface).
fn provider_error(code: &'static str, message: &str) -> Response {
    crate::api::ApiError {
        status: axum::http::StatusCode::BAD_REQUEST,
        code,
        message: message.to_owned(),
        retry_after: None,
    }
    .into_response()
}

// ----------------------------------------------------------------- routes

pub async fn list_providers(
    State(state): State<Arc<crate::state::ServerState>>,
) -> impl IntoResponse {
    Json(state.provider_registry.provider_infos())
}

pub async fn upsert_provider(
    State(state): State<Arc<crate::state::ServerState>>,
    Json(body): Json<UpsertProviderBody>,
) -> Response {
    let name = body.name.trim().to_owned();
    if name.is_empty() {
        return provider_error("name_required", "Name the provider instance.");
    }
    if !KINDS.contains(&body.kind.as_str()) {
        return provider_error(
            "unsupported_kind",
            &format!("Supported provider types: {}.", KINDS.join(", ")),
        );
    }
    let api_key_env = body.credential.as_ref().and_then(|c| c.api_key_env.clone());
    let api_key = body.credential.as_ref().and_then(|c| c.api_key.clone());
    if api_key_env.is_some() && api_key.is_some() {
        return provider_error(
            "credential_ambiguous",
            "Give either an environment-variable reference or a key, not both.",
        );
    }
    let hint = api_key.as_deref().map(mask_secret);

    let enabled = body.enabled.unwrap_or(true);
    let row = ProviderRow {
        name: name.clone(),
        kind: body.kind.clone(),
        base_url: body.base_url.clone(),
        credential_env: api_key_env,
        credential_secret: api_key,
        credential_hint: hint,
        headers: body.headers.clone().unwrap_or_default(),
        capabilities: body.capabilities.clone(),
        enabled,
        source: "registry".into(),
    };

    // Fail fast: construct now so bad endpoints/credentials never persist.
    let constructed = match state.provider_registry.construct(&row) {
        Ok(provider) => provider,
        Err(error) => {
            return provider_error(
                "provider_construct_failed",
                &format!("The provider configuration is not usable yet: {error}"),
            );
        }
    };

    let existing = state.provider_registry.provider_row(&name);
    if let Some(existing) = &existing {
        if existing.source == "config" {
            return provider_error(
                "provider_owned_by_config",
                "This instance is configured in agentos.jsonc; change it there (the web UI manages providers added here).",
            );
        }
    }
    if state.provider_registry.upsert_provider(row).await.is_err() {
        return crate::api::ApiError::internal("persisting the provider failed".into())
            .into_response();
    }
    state.providers_catalog.upsert(&name, constructed);
    audit(
        state.workflow_pool.as_ref(),
        "provider.upsert",
        Some(&serde_json::json!({
            "name": name,
            "kind": body.kind,
            "credentialRotated": body.credential.is_some(),
        })),
    )
    .await;
    let info = state
        .provider_registry
        .provider_infos()
        .into_iter()
        .find(|p| p.name == name);
    Json(info.expect("just upserted")).into_response()
}

fn mask_secret(secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.len() <= 8 {
        "••••".into()
    } else {
        format!("{}…{}", &trimmed[..3], &trimmed[trimmed.len() - 4..])
    }
}

pub async fn remove_provider(
    State(state): State<Arc<crate::state::ServerState>>,
    Path(name): Path<String>,
) -> Response {
    if let Some(row) = state.provider_registry.provider_row(&name) {
        if row.source == "config" {
            return provider_error(
                "provider_owned_by_config",
                "This instance is configured in agentos.jsonc; remove it there.",
            );
        }
    }
    match state.provider_registry.remove_provider(&name).await {
        Ok(true) => {
            state.providers_catalog.remove(&name);
            audit(
                state.workflow_pool.as_ref(),
                "provider.remove",
                Some(&serde_json::json!({ "name": name })),
            )
            .await;
            (
                axum::http::StatusCode::OK,
                Json(serde_json::json!({ "removed": true })),
            )
                .into_response()
        }
        Ok(false) => crate::api::ApiError::not_found("provider instance", &name).into_response(),
        Err(_) => {
            crate::api::ApiError::internal("persisting the provider failed".into()).into_response()
        }
    }
}

pub async fn verify_provider_handler(
    State(state): State<Arc<crate::state::ServerState>>,
    Path(name): Path<String>,
    body: Option<Json<VerifyBody>>,
) -> Response {
    let model = body.and_then(|Json(body)| body.model);
    match verify_provider(
        &state.provider_registry,
        &state.providers_catalog,
        &name,
        model,
        state.request_origin(),
    )
    .await
    {
        Ok(result) => {
            audit(
                state.workflow_pool.as_ref(),
                "provider.verify",
                Some(&serde_json::json!({ "name": name, "status": result.status })),
            )
            .await;
            Json(result).into_response()
        }
        Err(response) => response,
    }
}

pub async fn provider_models(
    State(state): State<Arc<crate::state::ServerState>>,
    Path(name): Path<String>,
) -> Response {
    let Some(provider) = state.providers_catalog.get(&name) else {
        return crate::api::ApiError::not_found("provider instance", &name).into_response();
    };
    if !provider.capabilities().model_discovery {
        return provider_error(
            "discovery_unsupported",
            "This endpoint cannot list models; verify a model id instead.",
        );
    }
    match provider.list_models().await {
        Ok(models) => Json(serde_json::json!({ "models": models })).into_response(),
        Err(error) => {
            let (status, detail) = classify_provider_error(&error);
            Json(serde_json::json!({ "status": status, "detail": detail })).into_response()
        }
    }
}

pub async fn list_model_registry(
    State(state): State<Arc<crate::state::ServerState>>,
) -> impl IntoResponse {
    Json(serde_json::json!({
        "defaults": state.provider_registry.defaults(),
        "models": state.provider_registry.model_entries(None),
    }))
}

pub async fn upsert_model_entry(
    State(state): State<Arc<crate::state::ServerState>>,
    Json(body): Json<ModelEntryBody>,
) -> Response {
    let model = body.model.trim().to_owned();
    let provider = body.provider.trim().to_owned();
    if model.is_empty() || provider.is_empty() {
        return provider_error("model_required", "Name the provider and the model id.");
    }
    if body
        .purposes
        .iter()
        .any(|p| !MODEL_PURPOSES.contains(&p.as_str()))
    {
        return provider_error(
            "unsupported_purpose",
            &format!("Supported purposes: {}.", MODEL_PURPOSES.join(", ")),
        );
    }
    let existing = state.provider_registry.model_entry(&provider, &model);
    let entry = ModelEntry {
        provider,
        model,
        alias: body.alias,
        enabled: body.enabled,
        purposes: body.purposes,
        context_window: body.context_window,
        verify_status: existing
            .as_ref()
            .map(|e| e.verify_status.clone())
            .unwrap_or_else(|| "unknown".into()),
        verified_at_ms: existing.and_then(|e| e.verified_at_ms),
        verify_detail: None,
    };
    if state
        .provider_registry
        .upsert_model(entry.clone())
        .await
        .is_err()
    {
        return crate::api::ApiError::internal("persisting the model failed".into())
            .into_response();
    }
    audit(
        state.workflow_pool.as_ref(),
        "model.upsert",
        Some(&serde_json::json!({
            "provider": entry.provider, "model": entry.model, "enabled": entry.enabled,
        })),
    )
    .await;
    Json(entry).into_response()
}

pub async fn remove_model_entry(
    State(state): State<Arc<crate::state::ServerState>>,
    Path((provider, model)): Path<(String, String)>,
) -> Response {
    let removed = state
        .provider_registry
        .remove_model(&provider, &model)
        .await;
    audit(
        state.workflow_pool.as_ref(),
        "model.remove",
        Some(&serde_json::json!({ "provider": provider, "model": model })),
    )
    .await;
    Json(serde_json::json!({ "removed": removed })).into_response()
}

pub async fn verify_model_entry(
    State(state): State<Arc<crate::state::ServerState>>,
    Path((provider, model)): Path<(String, String)>,
) -> Response {
    let Some(instance) = state.providers_catalog.get(&provider) else {
        return crate::api::ApiError::not_found("provider instance", &provider).into_response();
    };
    let now = agentos_team::now_ms();
    let origin = state.request_origin();
    let (status, detail) = match probe(instance.as_ref(), &model, origin).await {
        Ok(_) => ("verified".to_owned(), None),
        Err(error) => {
            let (status, text) = classify_provider_error(&error);
            (status.to_owned(), Some(text))
        }
    };
    let existing = state.provider_registry.model_entry(&provider, &model);
    let entry = ModelEntry {
        provider: provider.clone(),
        model: model.clone(),
        alias: existing.as_ref().and_then(|e| e.alias.clone()),
        enabled: existing.as_ref().map(|e| e.enabled).unwrap_or(true),
        purposes: existing
            .as_ref()
            .map(|e| e.purposes.clone())
            .unwrap_or_default(),
        context_window: None,
        verify_status: status.clone(),
        verified_at_ms: Some(now),
        verify_detail: detail.clone(),
    };
    let _ = state.provider_registry.upsert_model(entry).await;
    audit(
        state.workflow_pool.as_ref(),
        "model.verify",
        Some(&serde_json::json!({ "provider": provider, "model": model, "status": status })),
    )
    .await;
    Json(serde_json::json!({
        "provider": provider, "model": model, "verifyStatus": status,
        "verifiedAtMs": now, "detail": detail,
    }))
    .into_response()
}

pub async fn get_model_defaults(
    State(state): State<Arc<crate::state::ServerState>>,
) -> impl IntoResponse {
    Json(state.provider_registry.defaults())
}

pub async fn put_model_defaults(
    State(state): State<Arc<crate::state::ServerState>>,
    Json(body): Json<ModelDefaultsBody>,
) -> Response {
    let defaults = ModelDefaults {
        default_model: body.default_model,
        fallback_model: body.fallback_model,
    };
    if state
        .provider_registry
        .set_defaults(defaults.clone())
        .await
        .is_err()
    {
        return crate::api::ApiError::internal("persisting the defaults failed".into())
            .into_response();
    }
    audit(state.workflow_pool.as_ref(), "defaults.update", None).await;
    Json(defaults).into_response()
}
