use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Memory, MemoryError, MemoryScope, NewFact, Recalled, Remembered, Turn};

/// Connection settings for a MemoryOS server.
#[derive(Debug, Clone)]
pub struct MemoryOsConfig {
    /// Base URL, such as `http://localhost:8080`.
    pub url: String,
    pub api_key: String,
    /// Base MemoryOS scope, such as `agent:agentos`. Each caller gets
    /// `<base>.<installation>.<principal>[.<guild>]`.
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
    /// Builds the client and checks `/readyz`. An unreachable server is an
    /// error: callers decide to run without memory, never to fall back
    /// silently to another backend.
    pub async fn connect(config: MemoryOsConfig) -> Result<Self, MemoryError> {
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
        let memory = Self {
            http,
            base: config.url.trim_end_matches('/').to_owned(),
            api_key: config.api_key,
            scope_kind,
            scope_base,
        };
        let response = memory
            .http
            .get(format!("{}/readyz", memory.base))
            .send()
            .await
            .map_err(|error| MemoryError::Backend(format!("memoryos is not reachable: {error}")))?;
        if !response.status().is_success() {
            return Err(MemoryError::Backend(format!(
                "memoryos is not ready: HTTP {}",
                response.status()
            )));
        }
        Ok(memory)
    }

    /// The MemoryOS scope string for an AgentOS caller.
    pub fn scope_for(&self, scope: &MemoryScope) -> Result<String, MemoryError> {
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
        if id.len() > 128 {
            return Err(MemoryError::InvalidInput(format!(
                "memoryos scope id is longer than 128 characters: {id}"
            )));
        }
        Ok(format!("{}:{id}", self.scope_kind))
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, MemoryError> {
        let response = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.api_key)
            .json(body)
            .send()
            .await
            .map_err(backend)?;
        read(response).await
    }

    async fn get(&self, path: &str) -> Result<Option<Value>, MemoryError> {
        let response = self
            .http
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(backend)?;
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
            "content": format!("{} ({}): {}", turn.author_id, turn.role, turn.content),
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
        let body = json!({
            "scopes": [self.scope_for(scope)?],
            "query": query,
            "limit": limit.clamp(1, 100),
        });
        let response: RecallResponse =
            serde_json::from_value(self.post("/v1/recall", &body).await?).map_err(backend)?;
        Ok(response
            .facts
            .into_iter()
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
            if uuid::Uuid::parse_str(previous).is_err() {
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
        if uuid::Uuid::parse_str(id).is_err() {
            return Ok(false);
        }
        // The API key may cover every caller's scope, so the fact's own
        // scope is checked here before it is retracted.
        let Some(fact) = self.get(&format!("/v1/facts/{id}")).await? else {
            return Ok(false);
        };
        let fact: FactBody = serde_json::from_value(fact).map_err(backend)?;
        if fact.scope != self.scope_for(scope)? || fact.status != "active" {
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

async fn read(response: reqwest::Response) -> Result<Value, MemoryError> {
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(body);
    }
    let message = body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("no error message");
    if status == reqwest::StatusCode::BAD_REQUEST {
        return Err(MemoryError::InvalidInput(message.to_owned()));
    }
    Err(MemoryError::Backend(format!(
        "memoryos HTTP {status}: {message}"
    )))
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
