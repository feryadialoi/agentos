use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    MAX_RECORDED_CHARS, Memory, MemoryError, MemoryScope, NewFact, Recalled, Remembered, Turn,
    clip_chars,
};

/// Connection settings for a MemoryOS server.
#[derive(Debug, Clone)]
pub struct MemoryOsConfig {
    /// Base URL, such as `http://localhost:8080`.
    pub url: String,
    pub api_key: String,
    /// Base MemoryOS scope, such as `agent:agentos`. Each caller gets
    /// `<base>.<installation>.<principal>.<guild or _>.<user>`; see
    /// [`MemoryOsMemory::scope_for`].
    pub scope: String,
    /// Per request. A slow MemoryOS never stalls a turn past this.
    pub timeout: Duration,
}

/// Memory backed by a MemoryOS server: fact reconciliation, local
/// embeddings, reranking, quarantine and history.
pub struct MemoryOsMemory {
    http: reqwest::Client,
    base: String,
    api_key: String,
    scope_kind: String,
    scope_base: String,
}

impl MemoryOsMemory {
    /// Builds the client. Only a malformed configuration is an error; a
    /// server that is down now is not, since it may come back. Check
    /// [`Self::ready`] for a health signal and wrap the backend in
    /// [`crate::GuardedMemory`] so outages pause memory instead of
    /// stalling turns.
    pub fn new(config: MemoryOsConfig) -> Result<Self, MemoryError> {
        let (scope_kind, scope_base) = config
            .scope
            .split_once(':')
            .filter(|(kind, base)| {
                matches!(*kind, "agent" | "user" | "shared") && !base.is_empty() && valid_id(base)
            })
            .map(|(kind, base)| (kind.to_owned(), base.to_owned()))
            .ok_or_else(|| {
                MemoryError::InvalidInput(format!(
                    "memory scope {:?} must look like agent:<id>, user:<id> or shared:<id>",
                    config.scope
                ))
            })?;
        let http = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(backend)?;
        Ok(Self {
            http,
            base: config.url.trim_end_matches('/').to_owned(),
            api_key: config.api_key,
            scope_kind,
            scope_base,
        })
    }

    /// Checks `/readyz`. A health signal only: memory keeps working (or
    /// pausing) through the breaker whatever this says at startup.
    pub async fn ready(&self) -> Result<(), MemoryError> {
        let response = self
            .http
            .get(format!("{}/readyz", self.base))
            .send()
            .await
            .map_err(|error| {
                MemoryError::Unavailable(format!("memoryos is not reachable: {error}"))
            })?;
        if !response.status().is_success() {
            return Err(MemoryError::Unavailable(format!(
                "memoryos is not ready: HTTP {}",
                response.status()
            )));
        }
        Ok(())
    }

    /// The MemoryOS scope every new write of this caller goes to:
    /// `<kind>:<base>.<installation>.<principal>.<guild or _>.<user>`.
    ///
    /// Parts are sanitized to `[A-Za-z0-9_-]`, so the dots split them
    /// unambiguously. It always has four parts after the base, while the
    /// legacy scope ([`Self::legacy_scope_for`]) has two or three, so the
    /// two never collide. `_` is never a Discord guild id.
    pub fn scope_for(&self, scope: &MemoryScope) -> Result<String, MemoryError> {
        scope.check()?;
        let guild = scope
            .guild_id
            .as_deref()
            .map_or_else(|| "_".into(), sanitize);
        self.scope_id(format!(
            "{}.{}.{}.{guild}.{}",
            self.scope_base,
            sanitize(&scope.installation_id),
            sanitize(&scope.principal_id),
            sanitize(&scope.user_id)
        ))
    }

    /// The scope used before memory was per user:
    /// `<kind>:<base>.<installation>.<principal>[.<guild>]`. Read-only:
    /// recall still reads it, every write goes to [`Self::scope_for`], and
    /// only the owner principal may forget or supersede a fact in it.
    pub fn legacy_scope_for(&self, scope: &MemoryScope) -> Result<String, MemoryError> {
        let mut id = format!(
            "{}.{}.{}",
            self.scope_base,
            sanitize(&scope.installation_id),
            sanitize(&scope.principal_id)
        );
        if let Some(guild) = &scope.guild_id {
            id.push('.');
            id.push_str(&sanitize(guild));
        }
        self.scope_id(id)
    }

    fn scope_id(&self, id: String) -> Result<String, MemoryError> {
        if id.len() > 128 {
            return Err(MemoryError::InvalidInput(format!(
                "memoryos scope id is longer than 128 characters: {id}"
            )));
        }
        Ok(format!("{}:{id}", self.scope_kind))
    }

    /// Fetches a fact and returns it only when this caller may change it:
    /// active, and either in the caller's own scope or, for the owner
    /// principal, in the legacy scope. The API key may cover every caller's
    /// scope, so this check is the boundary.
    async fn editable_fact(
        &self,
        scope: &MemoryScope,
        id: &str,
    ) -> Result<Option<FactBody>, MemoryError> {
        if uuid::Uuid::parse_str(id).is_err() {
            return Ok(None);
        }
        let Some(fact) = self.get(&format!("/v1/facts/{id}")).await? else {
            return Ok(None);
        };
        let fact: FactBody = serde_json::from_value(fact).map_err(backend)?;
        let own = fact.scope == self.scope_for(scope)?;
        let legacy = scope.may_edit_legacy() && fact.scope == self.legacy_scope_for(scope)?;
        Ok(((own || legacy) && fact.status == "active").then_some(fact))
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, MemoryError> {
        let response = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.api_key)
            .json(body)
            .send()
            .await
            .map_err(transport)?;
        read(response).await
    }

    async fn get(&self, path: &str) -> Result<Option<Value>, MemoryError> {
        let response = self
            .http
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(transport)?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        read(response).await.map(Some)
    }
}

#[derive(Deserialize)]
struct RecallResponse {
    facts: Vec<ScoredFact>,
}

#[derive(Deserialize)]
struct ScoredFact {
    fact: FactBody,
}

#[derive(Deserialize)]
struct FactBody {
    id: String,
    scope: String,
    predicate: String,
    statement: String,
    status: String,
}

#[derive(Deserialize)]
struct CommitResponse {
    facts: Vec<CommittedFact>,
}

#[derive(Deserialize)]
struct CommittedFact {
    id: String,
    status: String,
    #[serde(default)]
    corroborated: bool,
}

#[async_trait::async_trait]
impl Memory for MemoryOsMemory {
    fn backend(&self) -> &'static str {
        "memoryos"
    }

    async fn record(&self, scope: &MemoryScope, turn: &Turn) -> Result<(), MemoryError> {
        let scope = self.scope_for(scope)?;
        let body = json!({
            "scope": scope,
            "source": "chat",
            "content": format!(
                "{} ({}): {}",
                turn.author_id,
                turn.role,
                clip_chars(&turn.content, MAX_RECORDED_CHARS)
            ),
            "idempotency_key": format!("agentos:turn:{scope}:{}", turn.id),
            "facts": [],
        });
        self.post("/v1/commits", &body).await.map(|_| ())
    }

    async fn recall(
        &self,
        scope: &MemoryScope,
        query: &str,
        limit: u32,
    ) -> Result<Vec<Recalled>, MemoryError> {
        if query.trim().is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        // The caller's own scope plus the read-only legacy scope.
        let scopes = [self.scope_for(scope)?, self.legacy_scope_for(scope)?];
        let body = json!({
            "scopes": scopes,
            "query": query,
            "limit": limit.clamp(1, 100),
        });
        let response: RecallResponse =
            serde_json::from_value(self.post("/v1/recall", &body).await?).map_err(backend)?;
        // The server should only answer from the requested scopes; checked
        // here too, since one API key may cover every caller.
        Ok(response
            .facts
            .into_iter()
            .filter(|scored| scored.fact.status == "active" && scopes.contains(&scored.fact.scope))
            .map(|scored| Recalled::Fact {
                id: scored.fact.id,
                subject: String::new(),
                kind: scored.fact.predicate,
                value: scored.fact.statement,
            })
            .collect())
    }

    async fn remember(
        &self,
        scope: &MemoryScope,
        fact: &NewFact,
    ) -> Result<Remembered, MemoryError> {
        crate::local::validate(fact)?;
        let mut entry = json!({
            "statement": fact.value.trim(),
            "subject": { "name": fact.subject.trim(), "kind": "entity" },
            "predicate": predicate(&fact.kind),
        });
        if let Some(expires) = fact.expires_at_ms {
            entry["expires_at"] = json!(rfc3339_utc(expires));
        }
        if let Some(previous) = &fact.supersedes {
            if self.editable_fact(scope, previous).await?.is_none() {
                return Err(MemoryError::UnknownFact(previous.clone()));
            }
            entry["supersedes"] = json!(previous);
        }
        let body = json!({
            "scope": self.scope_for(scope)?,
            "source": "chat",
            "content": fact.value.trim(),
            "facts": [entry],
        });
        let response: CommitResponse =
            serde_json::from_value(self.post("/v1/commits", &body).await?).map_err(backend)?;
        let committed = response
            .facts
            .into_iter()
            .next()
            .ok_or_else(|| MemoryError::Backend("memoryos returned no fact".into()))?;
        Ok(Remembered {
            id: committed.id,
            status: if committed.corroborated {
                "corroborated".into()
            } else {
                committed.status
            },
        })
    }

    async fn forget(&self, scope: &MemoryScope, id: &str) -> Result<bool, MemoryError> {
        // The API key may cover every caller's scope, so the fact's own
        // scope is checked here before it is retracted.
        if self.editable_fact(scope, id).await?.is_none() {
            return Ok(false);
        }
        self.post(
            &format!("/v1/facts/{id}/invalidate"),
            &json!({ "reason": "forgotten at the user's request" }),
        )
        .await?;
        Ok(true)
    }
}

/// Sorts an HTTP answer into the error classes the breaker acts on:
/// 401/403 auth, 429 rate limit (with `Retry-After` in seconds), 5xx
/// transient, 400 caller error.
async fn read(response: reqwest::Response) -> Result<Value, MemoryError> {
    let status = response.status();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(body);
    }
    let message = body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("no error message");
    let detail = format!("memoryos HTTP {status}: {message}");
    Err(match status.as_u16() {
        400 => MemoryError::InvalidInput(message.to_owned()),
        401 | 403 => MemoryError::Unauthorized(detail),
        429 => MemoryError::RateLimited { retry_after },
        500..=599 => MemoryError::Unavailable(detail),
        _ => MemoryError::Backend(detail),
    })
}

/// A request that got no HTTP answer (timeout, refused connection) is a
/// transient outage.
fn transport(error: reqwest::Error) -> MemoryError {
    MemoryError::Unavailable(error.to_string())
}

fn valid_id(id: &str) -> bool {
    id.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn sanitize(part: &str) -> String {
    let cleaned: String = part
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "_".into()
    } else {
        cleaned
    }
}

fn predicate(kind: &str) -> String {
    let snake: String = kind
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    snake.trim_matches('_').to_owned()
}

/// Milliseconds since the Unix epoch as an RFC 3339 UTC timestamp.
fn rfc3339_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (Howard Hinnant), valid for all dates after 1970.
    let z = days as i64 + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn backend(error: impl std::fmt::Display) -> MemoryError {
    MemoryError::Backend(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{predicate, rfc3339_utc, sanitize};

    #[test]
    fn timestamps_render_as_rfc3339_utc() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(951_782_400_000), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339_utc(1_794_355_199_000), "2026-11-10T23:59:59Z");
    }

    #[test]
    fn scope_parts_and_predicates_are_normalized() {
        assert_eq!(sanitize("gateway:42"), "gateway_42");
        assert_eq!(sanitize(""), "_");
        assert_eq!(predicate(" Works On "), "works_on");
    }
}
