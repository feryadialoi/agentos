use std::path::Path;
use std::str::FromStr;

use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

use crate::{Memory, MemoryError, MemoryScope, NewFact, Recalled, Remembered, Turn};

const MAX_VALUE_CHARS: usize = 2_000;

const MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS memory_messages (
    rowid INTEGER PRIMARY KEY,
    id TEXT NOT NULL,
    installation_id TEXT NOT NULL,
    principal_id TEXT NOT NULL,
    guild_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    thread_id TEXT,
    author_id TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'system')),
    content TEXT NOT NULL,
    reply_to_id TEXT,
    occurred_at_ms INTEGER NOT NULL,
    UNIQUE (installation_id, principal_id, guild_id, id)
);
CREATE VIRTUAL TABLE IF NOT EXISTS memory_messages_fts USING fts5(
    content, content='memory_messages', content_rowid='rowid',
    tokenize='porter unicode61'
);
CREATE TRIGGER IF NOT EXISTS memory_messages_ai AFTER INSERT ON memory_messages BEGIN
    INSERT INTO memory_messages_fts(rowid, content) VALUES (new.rowid, new.content);
END;
CREATE TRIGGER IF NOT EXISTS memory_messages_ad AFTER DELETE ON memory_messages BEGIN
    INSERT INTO memory_messages_fts(memory_messages_fts, rowid, content)
        VALUES ('delete', old.rowid, old.content);
END;
CREATE TRIGGER IF NOT EXISTS memory_messages_au AFTER UPDATE ON memory_messages BEGIN
    INSERT INTO memory_messages_fts(memory_messages_fts, rowid, content)
        VALUES ('delete', old.rowid, old.content);
    INSERT INTO memory_messages_fts(rowid, content) VALUES (new.rowid, new.content);
END;

CREATE TABLE IF NOT EXISTS memory_facts (
    rowid INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    installation_id TEXT NOT NULL,
    principal_id TEXT NOT NULL,
    guild_id TEXT NOT NULL,
    subject TEXT NOT NULL,
    kind TEXT NOT NULL,
    value TEXT NOT NULL,
    importance REAL NOT NULL CHECK (importance BETWEEN 0 AND 1),
    status TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'superseded', 'forgotten')),
    supersedes TEXT,
    expires_at_ms INTEGER,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_memory_facts_scope
    ON memory_facts (installation_id, principal_id, guild_id, status, importance DESC);
CREATE VIRTUAL TABLE IF NOT EXISTS memory_facts_fts USING fts5(
    subject, value, content='memory_facts', content_rowid='rowid',
    tokenize='porter unicode61'
);
CREATE TRIGGER IF NOT EXISTS memory_facts_ai AFTER INSERT ON memory_facts BEGIN
    INSERT INTO memory_facts_fts(rowid, subject, value)
        VALUES (new.rowid, new.subject, new.value);
END;
CREATE TRIGGER IF NOT EXISTS memory_facts_ad AFTER DELETE ON memory_facts BEGIN
    INSERT INTO memory_facts_fts(memory_facts_fts, rowid, subject, value)
        VALUES ('delete', old.rowid, old.subject, old.value);
END;
CREATE TRIGGER IF NOT EXISTS memory_facts_au AFTER UPDATE ON memory_facts BEGIN
    INSERT INTO memory_facts_fts(memory_facts_fts, rowid, subject, value)
        VALUES ('delete', old.rowid, old.subject, old.value);
    INSERT INTO memory_facts_fts(rowid, subject, value)
        VALUES (new.rowid, new.subject, new.value);
END;
"#;

/// Standalone memory: one SQLite file with FTS5 keyword search. Needs no
/// setup and works whichever session store the deployment uses.
pub struct LocalMemory {
    pool: SqlitePool,
}

impl LocalMemory {
    /// Opens (creating if missing) the memory database at `path`.
    pub async fn open(path: &Path) -> Result<Self, MemoryError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(backend)?;
        }
        let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
            .map_err(backend)?
            .journal_mode(SqliteJournalMode::Wal)
            .create_if_missing(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .map_err(backend)?;
        Self::from_pool(pool).await
    }

    /// In-memory database, for tests.
    pub async fn in_memory() -> Result<Self, MemoryError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:").map_err(backend)?;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(backend)?;
        Self::from_pool(pool).await
    }

    async fn from_pool(pool: SqlitePool) -> Result<Self, MemoryError> {
        sqlx::raw_sql(MIGRATION)
            .execute(&pool)
            .await
            .map_err(backend)?;
        Ok(Self { pool })
    }

    async fn recall_facts(
        &self,
        scope: &MemoryScope,
        query: Option<&str>,
        limit: u32,
    ) -> Result<Vec<Recalled>, MemoryError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let guild = guild(scope);
        let now = now_ms() as i64;
        let mut rows = Vec::new();
        if let Some(query) = query {
            rows = sqlx::query(
                "SELECT f.id, f.subject, f.kind, f.value FROM memory_facts_fts
                 JOIN memory_facts f ON f.rowid = memory_facts_fts.rowid
                 WHERE memory_facts_fts MATCH ?1
                   AND f.installation_id = ?2 AND f.principal_id = ?3 AND f.guild_id = ?4
                   AND f.status = 'active'
                   AND (f.expires_at_ms IS NULL OR f.expires_at_ms > ?5)
                 ORDER BY bm25(memory_facts_fts) LIMIT ?6",
            )
            .bind(query)
            .bind(&scope.installation_id)
            .bind(&scope.principal_id)
            .bind(&guild)
            .bind(now)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await
            .map_err(backend)?;
        }
        let core = sqlx::query(
            "SELECT id, subject, kind, value FROM memory_facts
             WHERE installation_id = ?1 AND principal_id = ?2 AND guild_id = ?3
               AND status = 'active'
               AND (expires_at_ms IS NULL OR expires_at_ms > ?4)
             ORDER BY importance DESC, updated_at_ms DESC LIMIT ?5",
        )
        .bind(&scope.installation_id)
        .bind(&scope.principal_id)
        .bind(&guild)
        .bind(now)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?;
        rows.extend(core);

        let mut seen = std::collections::HashSet::new();
        let mut facts = Vec::new();
        for row in rows {
            let id: String = row.try_get("id").map_err(backend)?;
            if !seen.insert(id.clone()) {
                continue;
            }
            facts.push(Recalled::Fact {
                id,
                subject: row.try_get("subject").map_err(backend)?,
                kind: row.try_get("kind").map_err(backend)?,
                value: row.try_get("value").map_err(backend)?,
            });
            if facts.len() == limit as usize {
                break;
            }
        }
        Ok(facts)
    }

    async fn recall_messages(
        &self,
        scope: &MemoryScope,
        query: &str,
        limit: u32,
    ) -> Result<Vec<Recalled>, MemoryError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT m.id, m.author_id, m.content, m.occurred_at_ms FROM memory_messages_fts
             JOIN memory_messages m ON m.rowid = memory_messages_fts.rowid
             WHERE memory_messages_fts MATCH ?1
               AND m.installation_id = ?2 AND m.principal_id = ?3 AND m.guild_id = ?4
             ORDER BY bm25(memory_messages_fts) LIMIT ?5",
        )
        .bind(query)
        .bind(&scope.installation_id)
        .bind(&scope.principal_id)
        .bind(guild(scope))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?;
        rows.into_iter()
            .map(|row| {
                Ok(Recalled::Message {
                    id: row.try_get("id").map_err(backend)?,
                    author_id: row.try_get("author_id").map_err(backend)?,
                    content: row.try_get("content").map_err(backend)?,
                    occurred_at_ms: row
                        .try_get::<i64, _>("occurred_at_ms")
                        .map_err(backend)?
                        .max(0) as u64,
                })
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl Memory for LocalMemory {
    fn backend(&self) -> &'static str {
        "local"
    }

    async fn record(&self, scope: &MemoryScope, turn: &Turn) -> Result<(), MemoryError> {
        sqlx::query(
            "INSERT INTO memory_messages
             (id, installation_id, principal_id, guild_id, session_id, channel_id, thread_id,
              author_id, role, content, reply_to_id, occurred_at_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
             ON CONFLICT (installation_id, principal_id, guild_id, id)
             DO UPDATE SET content = excluded.content",
        )
        .bind(&turn.id)
        .bind(&scope.installation_id)
        .bind(&scope.principal_id)
        .bind(guild(scope))
        .bind(&turn.session_id)
        .bind(&turn.channel_id)
        .bind(&turn.thread_id)
        .bind(&turn.author_id)
        .bind(&turn.role)
        .bind(&turn.content)
        .bind(&turn.reply_to_id)
        .bind(turn.occurred_at_ms as i64)
        .execute(&self.pool)
        .await
        .map_err(backend)?;
        Ok(())
    }

    async fn recall(
        &self,
        scope: &MemoryScope,
        query: &str,
        limit: u32,
    ) -> Result<Vec<Recalled>, MemoryError> {
        let limit = limit.min(100);
        let fts = fts_query(query);
        let messages = match &fts {
            Some(fts) => self.recall_messages(scope, fts, limit / 3).await?,
            None => Vec::new(),
        };
        let fact_limit = limit.saturating_sub(messages.len() as u32);
        let mut out = self.recall_facts(scope, fts.as_deref(), fact_limit).await?;
        out.extend(messages);
        Ok(out)
    }

    async fn remember(
        &self,
        scope: &MemoryScope,
        fact: &NewFact,
    ) -> Result<Remembered, MemoryError> {
        validate(fact)?;
        let guild = guild(scope);
        let now = now_ms() as i64;
        let mut transaction = self.pool.begin().await.map_err(backend)?;
        if fact.supersedes.is_none() {
            let existing: Option<String> = sqlx::query_scalar(
                "SELECT id FROM memory_facts
                 WHERE installation_id = ?1 AND principal_id = ?2 AND guild_id = ?3
                   AND status = 'active'
                   AND (expires_at_ms IS NULL OR expires_at_ms > ?4)
                   AND lower(trim(subject)) = lower(trim(?5))
                   AND lower(trim(kind)) = lower(trim(?6))
                   AND lower(trim(value)) = lower(trim(?7))
                 LIMIT 1",
            )
            .bind(&scope.installation_id)
            .bind(&scope.principal_id)
            .bind(&guild)
            .bind(now)
            .bind(&fact.subject)
            .bind(&fact.kind)
            .bind(&fact.value)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(backend)?;
            if let Some(id) = existing {
                return Ok(Remembered {
                    id,
                    status: "corroborated".into(),
                });
            }
        }
        if let Some(previous) = &fact.supersedes {
            let updated = sqlx::query(
                "UPDATE memory_facts SET status = 'superseded', updated_at_ms = ?5
                 WHERE id = ?1 AND installation_id = ?2 AND principal_id = ?3
                   AND guild_id = ?4 AND status = 'active'",
            )
            .bind(previous)
            .bind(&scope.installation_id)
            .bind(&scope.principal_id)
            .bind(&guild)
            .bind(now)
            .execute(&mut *transaction)
            .await
            .map_err(backend)?;
            if updated.rows_affected() == 0 {
                return Err(MemoryError::UnknownFact(previous.clone()));
            }
        }
        let id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO memory_facts
             (id, installation_id, principal_id, guild_id, subject, kind, value, importance,
              supersedes, expires_at_ms, created_at_ms, updated_at_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11)",
        )
        .bind(&id)
        .bind(&scope.installation_id)
        .bind(&scope.principal_id)
        .bind(&guild)
        .bind(fact.subject.trim())
        .bind(fact.kind.trim())
        .bind(fact.value.trim())
        .bind(fact.importance.clamp(0.0, 1.0))
        .bind(&fact.supersedes)
        .bind(fact.expires_at_ms.map(|v| v as i64))
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(backend)?;
        transaction.commit().await.map_err(backend)?;
        Ok(Remembered {
            id,
            status: "active".into(),
        })
    }

    async fn forget(&self, scope: &MemoryScope, id: &str) -> Result<bool, MemoryError> {
        let result = sqlx::query(
            "UPDATE memory_facts SET status = 'forgotten', updated_at_ms = ?5
             WHERE id = ?1 AND installation_id = ?2 AND principal_id = ?3
               AND guild_id = ?4 AND status = 'active'",
        )
        .bind(id)
        .bind(&scope.installation_id)
        .bind(&scope.principal_id)
        .bind(guild(scope))
        .bind(now_ms() as i64)
        .execute(&self.pool)
        .await
        .map_err(backend)?;
        Ok(result.rows_affected() == 1)
    }
}

pub(crate) fn validate(fact: &NewFact) -> Result<(), MemoryError> {
    for (name, value) in [
        ("subject", &fact.subject),
        ("kind", &fact.kind),
        ("value", &fact.value),
    ] {
        if value.trim().is_empty() {
            return Err(MemoryError::InvalidInput(format!("{name} is empty")));
        }
    }
    if fact.value.chars().count() > MAX_VALUE_CHARS {
        return Err(MemoryError::InvalidInput(format!(
            "value is longer than {MAX_VALUE_CHARS} characters"
        )));
    }
    Ok(())
}

/// Turns free text into a safe FTS5 query: each word quoted, joined by OR,
/// so user punctuation can never be read as FTS5 syntax.
fn fts_query(text: &str) -> Option<String> {
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(32)
        .map(|word| format!("\"{word}\""))
        .collect();
    (!words.is_empty()).then(|| words.join(" OR "))
}

fn guild(scope: &MemoryScope) -> String {
    scope.guild_id.clone().unwrap_or_default()
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn backend(error: impl std::fmt::Display) -> MemoryError {
    MemoryError::Backend(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::fts_query;

    #[test]
    fn fts_query_quotes_words_and_drops_syntax() {
        assert_eq!(
            fts_query("what's my \"coffee\" -order?").as_deref(),
            Some("\"what\" OR \"s\" OR \"my\" OR \"coffee\" OR \"order\"")
        );
        assert_eq!(fts_query("  ?! "), None);
    }
}
