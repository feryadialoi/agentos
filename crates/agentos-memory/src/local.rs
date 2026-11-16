use std::path::Path;
use std::str::FromStr;

use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

use crate::{
    MAX_RECORDED_CHARS, Memory, MemoryError, MemoryScope, NewFact, Recalled, Remembered, Turn,
    clip_chars,
};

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

/// Adds the per-user column to databases created before memory was per
/// user (`CREATE TABLE IF NOT EXISTS` never alters a table). Existing rows
/// keep `user_id` NULL: they are legacy rows, shared by every user of the
/// same bot, role and guild until they expire or are forgotten. New rows
/// always carry a user id.
async fn migrate_user_id(pool: &SqlitePool) -> Result<(), MemoryError> {
    for (check, alter) in [
        (
            "SELECT COUNT(*) FROM pragma_table_info('memory_messages') WHERE name = 'user_id'",
            "ALTER TABLE memory_messages ADD COLUMN user_id TEXT",
        ),
        (
            "SELECT COUNT(*) FROM pragma_table_info('memory_facts') WHERE name = 'user_id'",
            "ALTER TABLE memory_facts ADD COLUMN user_id TEXT",
        ),
    ] {
        let present: i64 = sqlx::query_scalar(check)
            .fetch_one(pool)
            .await
            .map_err(backend)?;
        if present == 0 {
            sqlx::query(alter).execute(pool).await.map_err(backend)?;
        }
    }
    sqlx::raw_sql(
        "CREATE INDEX IF NOT EXISTS ix_memory_facts_user
             ON memory_facts (installation_id, principal_id, guild_id, user_id, status);
         CREATE INDEX IF NOT EXISTS ix_memory_messages_user
             ON memory_messages (installation_id, principal_id, guild_id, user_id);",
    )
    .execute(pool)
    .await
    .map_err(backend)?;
    Ok(())
}

/// Rows deleted per statement by [`LocalMemory::prune`].
pub const PRUNE_BATCH: i64 = 500;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// How long [`LocalMemory::prune`] keeps rows. A window of 0 keeps them
/// forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    /// Recorded messages older than this many days are deleted.
    pub message_days: u32,
    /// Facts forgotten or superseded more than this many days ago are
    /// deleted.
    pub forgotten_fact_days: u32,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            message_days: 180,
            forgotten_fact_days: 30,
        }
    }
}

impl Retention {
    /// True when both windows are 0.
    pub fn is_off(&self) -> bool {
        self.message_days == 0 && self.forgotten_fact_days == 0
    }
}

/// Rows one [`LocalMemory::prune`] deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pruned {
    pub messages: u64,
    pub facts: u64,
}

/// Rows older than this (milliseconds), or `None` when the window is off.
fn cutoff(now_ms: u64, days: u32) -> Option<i64> {
    (days > 0).then(|| now_ms.saturating_sub(u64::from(days) * DAY_MS) as i64)
}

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
        migrate_user_id(&pool).await?;
        // Retention deletes by age; without this each batch scans the table.
        sqlx::raw_sql(
            "CREATE INDEX IF NOT EXISTS ix_memory_messages_time
                 ON memory_messages (occurred_at_ms);",
        )
        .execute(&pool)
        .await
        .map_err(backend)?;
        Ok(Self { pool })
    }

    /// Deletes recorded messages older than `retention.message_days` and
    /// facts forgotten or superseded more than
    /// `retention.forgotten_fact_days` ago, as of `now_ms`. Active facts are
    /// never deleted, expired or not. A window of 0 keeps everything.
    /// Deletes run in batches of [`PRUNE_BATCH`] rows, each its own short
    /// transaction, so the write lock is never held for long; the FTS
    /// triggers remove the matching index rows.
    pub async fn prune(&self, retention: Retention, now_ms: u64) -> Result<Pruned, MemoryError> {
        let mut pruned = Pruned::default();
        if let Some(cutoff) = cutoff(now_ms, retention.message_days) {
            pruned.messages = self
                .delete_in_batches(
                    "DELETE FROM memory_messages WHERE rowid IN
                       (SELECT rowid FROM memory_messages WHERE occurred_at_ms < ?1 LIMIT ?2)",
                    cutoff,
                )
                .await?;
        }
        if let Some(cutoff) = cutoff(now_ms, retention.forgotten_fact_days) {
            pruned.facts = self
                .delete_in_batches(
                    "DELETE FROM memory_facts WHERE rowid IN
                       (SELECT rowid FROM memory_facts
                         WHERE status IN ('forgotten', 'superseded') AND updated_at_ms < ?1
                         LIMIT ?2)",
                    cutoff,
                )
                .await?;
        }
        Ok(pruned)
    }

    async fn delete_in_batches(&self, sql: &'static str, cutoff: i64) -> Result<u64, MemoryError> {
        let mut total = 0;
        loop {
            let deleted = sqlx::query(sql)
                .bind(cutoff)
                .bind(PRUNE_BATCH)
                .execute(&self.pool)
                .await
                .map_err(backend)?
                .rows_affected();
            total += deleted;
            if deleted < PRUNE_BATCH as u64 {
                return Ok(total);
            }
            // Let turns' writes in between batches.
            tokio::task::yield_now().await;
        }
    }

    async fn recall_facts(
        &self,
        scope: &MemoryScope,
        query: Option<&str>,
        grams: &[String],
        limit: u32,
    ) -> Result<Vec<Recalled>, MemoryError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let guild = guild(scope);
        let now = now_ms() as i64;
        let mut found = Vec::new();
        // The caller's own facts plus legacy (user-less) facts of the same
        // bot, role and guild.
        if let Some(query) = query {
            let rows = sqlx::query(
                "SELECT f.id, f.subject, f.kind, f.value FROM memory_facts_fts
                 JOIN memory_facts f ON f.rowid = memory_facts_fts.rowid
                 WHERE memory_facts_fts MATCH ?1
                   AND f.installation_id = ?2 AND f.principal_id = ?3 AND f.guild_id = ?4
                   AND (f.user_id = ?7 OR f.user_id IS NULL)
                   AND f.status = 'active'
                   AND (f.expires_at_ms IS NULL OR f.expires_at_ms > ?5)
                 ORDER BY bm25(memory_facts_fts)
                          * (1.0 + 1.0 / (1.0 + max(?5 - f.updated_at_ms, 0) / 86400000.0))
                 LIMIT ?6",
            )
            .bind(query)
            .bind(&scope.installation_id)
            .bind(&scope.principal_id)
            .bind(&guild)
            .bind(now)
            .bind(i64::from(limit))
            .bind(&scope.user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(backend)?;
            for row in &rows {
                found.push(fact_from_row(row)?);
            }
        }
        if !grams.is_empty() {
            found.extend(self.recall_facts_by_grams(scope, grams, limit).await?);
        }
        let core = sqlx::query(
            "SELECT id, subject, kind, value FROM memory_facts
             WHERE installation_id = ?1 AND principal_id = ?2 AND guild_id = ?3
               AND (user_id = ?6 OR user_id IS NULL)
               AND status = 'active'
               AND (expires_at_ms IS NULL OR expires_at_ms > ?4)
             ORDER BY importance DESC, updated_at_ms DESC LIMIT ?5",
        )
        .bind(&scope.installation_id)
        .bind(&scope.principal_id)
        .bind(&guild)
        .bind(now)
        .bind(i64::from(limit))
        .bind(&scope.user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?;
        for row in &core {
            found.push(fact_from_row(row)?);
        }

        let mut seen = std::collections::HashSet::new();
        let mut facts = Vec::new();
        for fact in found {
            let Recalled::Fact { id, .. } = &fact else {
                continue;
            };
            if !seen.insert(id.clone()) {
                continue;
            }
            facts.push(fact);
            if facts.len() == limit as usize {
                break;
            }
        }
        Ok(facts)
    }

    /// Facts that contain CJK character pairs of the query, best match
    /// first. The `unicode61` tokenizer keeps a run of CJK characters (no
    /// spaces between words) as one token, so MATCH finds a word only when
    /// it is the whole run; this reads the same scope with LIKE instead.
    async fn recall_facts_by_grams(
        &self,
        scope: &MemoryScope,
        grams: &[String],
        limit: u32,
    ) -> Result<Vec<Recalled>, MemoryError> {
        let likes = vec!["(subject || ' ' || value) LIKE ?"; grams.len()].join(" OR ");
        let sql = format!(
            "SELECT id, subject, kind, value FROM memory_facts
             WHERE installation_id = ? AND principal_id = ? AND guild_id = ?
               AND (user_id = ? OR user_id IS NULL)
               AND status = 'active'
               AND (expires_at_ms IS NULL OR expires_at_ms > ?)
               AND ({likes})
             ORDER BY updated_at_ms DESC LIMIT {GRAM_SCAN_ROWS}"
        );
        // Only `?` placeholders are built into the SQL; the pairs are bound.
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&scope.installation_id)
            .bind(&scope.principal_id)
            .bind(guild(scope))
            .bind(&scope.user_id)
            .bind(now_ms() as i64);
        for gram in grams {
            query = query.bind(format!("%{gram}%"));
        }
        let rows = query.fetch_all(&self.pool).await.map_err(backend)?;
        let mut scored = Vec::new();
        for row in &rows {
            let fact = fact_from_row(row)?;
            if let Recalled::Fact { subject, value, .. } = &fact {
                scored.push((gram_score(grams, &format!("{subject} {value}")), fact));
            }
        }
        // Stable: equal scores keep the newest first.
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        Ok(scored
            .into_iter()
            .take(limit as usize)
            .map(|(_, fact)| fact)
            .collect())
    }

    async fn recall_messages(
        &self,
        scope: &MemoryScope,
        query: Option<&str>,
        grams: &[String],
        limit: u32,
    ) -> Result<Vec<Recalled>, MemoryError> {
        // Verbatim messages stay in the conversation (channel or thread)
        // they were said in; facts are the guild-wide layer.
        let Some(conversation) = &scope.conversation else {
            return Ok(Vec::new());
        };
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        if let Some(query) = query {
            found = self
                .messages_by_match(scope, conversation, query, limit)
                .await?;
        }
        if !grams.is_empty() {
            let by_grams = self
                .messages_by_grams(scope, conversation, grams, limit)
                .await?;
            let known: std::collections::HashSet<String> = found
                .iter()
                .filter_map(|item| match item {
                    Recalled::Message { id, .. } => Some(id.clone()),
                    Recalled::Fact { .. } => None,
                })
                .collect();
            found.extend(by_grams.into_iter().filter(|item| match item {
                Recalled::Message { id, .. } => !known.contains(id),
                Recalled::Fact { .. } => false,
            }));
        }
        // The same message said again (other case, spacing or punctuation)
        // is one item: the best ranked copy.
        let mut said = std::collections::HashSet::new();
        found.retain(|item| match item {
            Recalled::Message { content, .. } => said.insert(alphanumerics(content)),
            Recalled::Fact { .. } => true,
        });
        found.truncate(limit as usize);
        Ok(found)
    }

    async fn messages_by_match(
        &self,
        scope: &MemoryScope,
        conversation: &str,
        query: &str,
        limit: u32,
    ) -> Result<Vec<Recalled>, MemoryError> {
        let rows = sqlx::query(
            "SELECT m.id, m.author_id, m.content, m.occurred_at_ms FROM memory_messages_fts
             JOIN memory_messages m ON m.rowid = memory_messages_fts.rowid
             WHERE memory_messages_fts MATCH ?1
               AND m.installation_id = ?2 AND m.principal_id = ?3 AND m.guild_id = ?4
               AND (m.user_id = ?6 OR m.user_id IS NULL)
               AND COALESCE(m.thread_id, m.channel_id) = ?7
             ORDER BY bm25(memory_messages_fts)
                      * (1.0 + 1.0 / (1.0 + max(?8 - m.occurred_at_ms, 0) / 86400000.0))
             LIMIT ?5",
        )
        .bind(query)
        .bind(&scope.installation_id)
        .bind(&scope.principal_id)
        .bind(guild(scope))
        // Repeats are dropped afterwards, so read more than `limit`.
        .bind(i64::from(limit.saturating_mul(4)))
        .bind(&scope.user_id)
        .bind(conversation)
        .bind(now_ms() as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?;
        rows.iter().map(message_from_row).collect()
    }

    /// The message counterpart of [`Self::recall_facts_by_grams`].
    async fn messages_by_grams(
        &self,
        scope: &MemoryScope,
        conversation: &str,
        grams: &[String],
        limit: u32,
    ) -> Result<Vec<Recalled>, MemoryError> {
        let likes = vec!["m.content LIKE ?"; grams.len()].join(" OR ");
        let sql = format!(
            "SELECT m.id, m.author_id, m.content, m.occurred_at_ms FROM memory_messages m
             WHERE m.installation_id = ? AND m.principal_id = ? AND m.guild_id = ?
               AND (m.user_id = ? OR m.user_id IS NULL)
               AND COALESCE(m.thread_id, m.channel_id) = ?
               AND ({likes})
             ORDER BY m.occurred_at_ms DESC LIMIT {GRAM_SCAN_ROWS}"
        );
        // Only `?` placeholders are built into the SQL; the pairs are bound.
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&scope.installation_id)
            .bind(&scope.principal_id)
            .bind(guild(scope))
            .bind(&scope.user_id)
            .bind(conversation);
        for gram in grams {
            query = query.bind(format!("%{gram}%"));
        }
        let rows = query.fetch_all(&self.pool).await.map_err(backend)?;
        let mut scored = Vec::new();
        for row in &rows {
            let message = message_from_row(row)?;
            if let Recalled::Message { content, .. } = &message {
                scored.push((gram_score(grams, content), message));
            }
        }
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        Ok(scored
            .into_iter()
            .take(limit as usize)
            .map(|(_, message)| message)
            .collect())
    }
}

fn fact_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<Recalled, MemoryError> {
    Ok(Recalled::Fact {
        id: row.try_get("id").map_err(backend)?,
        subject: row.try_get("subject").map_err(backend)?,
        kind: row.try_get("kind").map_err(backend)?,
        value: row.try_get("value").map_err(backend)?,
    })
}

fn message_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<Recalled, MemoryError> {
    Ok(Recalled::Message {
        id: row.try_get("id").map_err(backend)?,
        author_id: row.try_get("author_id").map_err(backend)?,
        content: row.try_get("content").map_err(backend)?,
        occurred_at_ms: row
            .try_get::<i64, _>("occurred_at_ms")
            .map_err(backend)?
            .max(0) as u64,
    })
}

#[async_trait::async_trait]
impl Memory for LocalMemory {
    fn backend(&self) -> &'static str {
        "local"
    }

    async fn record(&self, scope: &MemoryScope, turn: &Turn) -> Result<(), MemoryError> {
        scope.check()?;
        // An edit replaces the content only for the same user's row.
        sqlx::query(
            "INSERT INTO memory_messages
             (id, installation_id, principal_id, guild_id, session_id, channel_id, thread_id,
              author_id, role, content, reply_to_id, occurred_at_ms, user_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
             ON CONFLICT (installation_id, principal_id, guild_id, id)
             DO UPDATE SET content = excluded.content
             WHERE memory_messages.user_id = excluded.user_id",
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
        .bind(clip_chars(&turn.content, MAX_RECORDED_CHARS))
        .bind(&turn.reply_to_id)
        .bind(turn.occurred_at_ms as i64)
        .bind(&scope.user_id)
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
        scope.check()?;
        let limit = limit.min(100);
        let fts = fts_query(query);
        let grams = cjk_grams(query);
        let messages = self
            .recall_messages(scope, fts.as_deref(), &grams, limit / 3)
            .await?;
        let fact_limit = limit.saturating_sub(messages.len() as u32);
        let mut out = self
            .recall_facts(scope, fts.as_deref(), &grams, fact_limit)
            .await?;
        out.extend(messages);
        Ok(out)
    }

    async fn remember(
        &self,
        scope: &MemoryScope,
        fact: &NewFact,
    ) -> Result<Remembered, MemoryError> {
        scope.check()?;
        validate(fact)?;
        let guild = guild(scope);
        let now = now_ms() as i64;
        // IMMEDIATE takes the write lock up front, so two saves of the same
        // fact cannot both pass the duplicate check, and a reader never has
        // to upgrade to a writer mid-transaction (which fails with BUSY).
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(backend)?;
        // Facts this one replaces without the model having said so.
        let mut reworded: Vec<String> = Vec::new();
        if fact.supersedes.is_none() {
            // Only the caller's own facts count as a repeat: a new write
            // always lands in the per-user scope, never on a legacy row.
            let same_subject = sqlx::query(
                "SELECT id, kind, value FROM memory_facts
                 WHERE installation_id = ?1 AND principal_id = ?2 AND guild_id = ?3
                   AND user_id = ?4
                   AND status = 'active'
                   AND (expires_at_ms IS NULL OR expires_at_ms > ?5)
                   AND lower(trim(subject)) = lower(trim(?6))",
            )
            .bind(&scope.installation_id)
            .bind(&scope.principal_id)
            .bind(&guild)
            .bind(&scope.user_id)
            .bind(now)
            .bind(&fact.subject)
            .fetch_all(&mut *transaction)
            .await
            .map_err(backend)?;
            let kind = fact.kind.trim().to_lowercase();
            let letters = alphanumerics(&fact.value);
            let words = content_tokens(&fact.value);
            for row in &same_subject {
                let other_kind: String = row.try_get("kind").map_err(backend)?;
                if other_kind.trim().to_lowercase() != kind {
                    continue;
                }
                let other_value: String = row.try_get("value").map_err(backend)?;
                let id: String = row.try_get("id").map_err(backend)?;
                // Same words, other case, spacing or punctuation: a repeat.
                if alphanumerics(&other_value) == letters {
                    return Ok(Remembered {
                        id,
                        status: "corroborated".into(),
                    });
                }
                // Mostly the same words with something changed: a
                // correction the model saved without `supersedes`.
                if jaccard(&words, &content_tokens(&other_value)) >= SAME_FACT {
                    reworded.push(id);
                }
            }
        }
        for old in &reworded {
            sqlx::query(
                "UPDATE memory_facts SET status = 'superseded', updated_at_ms = ?2 WHERE id = ?1",
            )
            .bind(old)
            .bind(now)
            .execute(&mut *transaction)
            .await
            .map_err(backend)?;
        }
        if let Some(previous) = &fact.supersedes {
            let updated = sqlx::query(
                "UPDATE memory_facts SET status = 'superseded', updated_at_ms = ?5
                 WHERE id = ?1 AND installation_id = ?2 AND principal_id = ?3
                   AND guild_id = ?4 AND status = 'active'
                   AND (user_id = ?6 OR (user_id IS NULL AND ?7))",
            )
            .bind(previous)
            .bind(&scope.installation_id)
            .bind(&scope.principal_id)
            .bind(&guild)
            .bind(now)
            .bind(&scope.user_id)
            .bind(scope.may_edit_legacy())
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
              supersedes, expires_at_ms, created_at_ms, updated_at_ms, user_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11,?12)",
        )
        .bind(&id)
        .bind(&scope.installation_id)
        .bind(&scope.principal_id)
        .bind(&guild)
        .bind(fact.subject.trim())
        .bind(fact.kind.trim())
        .bind(fact.value.trim())
        .bind(fact.importance.clamp(0.0, 1.0))
        .bind(fact.supersedes.as_ref().or(reworded.first()))
        .bind(fact.expires_at_ms.map(|v| v as i64))
        .bind(now)
        .bind(&scope.user_id)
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
        scope.check()?;
        let guild = guild(scope);
        let now = now_ms() as i64;
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(backend)?;
        // Own facts, or a legacy (user-less) fact when the caller is the
        // owner: a legacy row has no user, so no one else can claim it.
        // An id that was since replaced forgets the fact that replaced it:
        // the person means the thing, not one version of it.
        let mut id = id.to_owned();
        let mut hops = 0;
        let target = loop {
            let row = sqlx::query(
                "SELECT status, subject, value, user_id FROM memory_facts
                 WHERE id = ?1 AND installation_id = ?2 AND principal_id = ?3
                   AND guild_id = ?4 AND status IN ('active', 'superseded')
                   AND (user_id = ?5 OR (user_id IS NULL AND ?6))",
            )
            .bind(&id)
            .bind(&scope.installation_id)
            .bind(&scope.principal_id)
            .bind(&guild)
            .bind(&scope.user_id)
            .bind(scope.may_edit_legacy())
            .fetch_optional(&mut *transaction)
            .await
            .map_err(backend)?;
            let Some(row) = row else {
                return Ok(false);
            };
            let status: String = row.try_get("status").map_err(backend)?;
            if status == "active" {
                break row;
            }
            hops += 1;
            let next: Option<String> = sqlx::query_scalar(
                "SELECT id FROM memory_facts
                 WHERE supersedes = ?1 AND installation_id = ?2 AND principal_id = ?3
                   AND guild_id = ?4 AND status IN ('active', 'superseded')
                 ORDER BY created_at_ms DESC, rowid DESC LIMIT 1",
            )
            .bind(&id)
            .bind(&scope.installation_id)
            .bind(&scope.principal_id)
            .bind(&guild)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(backend)?;
            match next {
                Some(next) if hops < 16 => id = next,
                _ => return Ok(false),
            }
        };
        sqlx::query(
            "UPDATE memory_facts SET status = 'forgotten', updated_at_ms = ?2 WHERE id = ?1",
        )
        .bind(&id)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(backend)?;
        let echoes = Echoes {
            installation_id: &scope.installation_id,
            principal_id: &scope.principal_id,
            guild: &guild,
            owner: target
                .try_get::<Option<String>, _>("user_id")
                .map_err(backend)?,
            forgotten_id: &id,
            subject: target.try_get("subject").map_err(backend)?,
            value: target.try_get("value").map_err(backend)?,
        };
        echoes.forget(&mut transaction, now).await?;
        transaction.commit().await.map_err(backend)?;
        Ok(true)
    }
}

/// Two facts about the same subject whose words overlap at least this much
/// (Jaccard) say the same thing.
const SAME_FACT: f64 = 0.6;
/// Share of a forgotten fact's own words a message must contain to count as
/// saying that fact.
const SAME_MESSAGE: f64 = 0.75;
/// Most messages of one person read when forgetting.
const ECHO_SCAN_ROWS: u32 = 5_000;

/// The words of `text` that carry meaning: lowercased, without common
/// words and lone letters; a CJK run counts as its character pairs.
fn content_tokens(text: &str) -> std::collections::HashSet<String> {
    let mut tokens = std::collections::HashSet::new();
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        if word.chars().any(is_cjk) {
            tokens.extend(cjk_pairs(word));
            continue;
        }
        let lower = word.to_lowercase();
        let lone_letter = lower.len() == 1 && lower.chars().all(|c| c.is_ascii_alphabetic());
        if !lone_letter && !STOPWORDS.contains(&lower.as_str()) {
            tokens.insert(lower);
        }
    }
    tokens
}

/// Only the letters and digits of `text`, lowercased: two texts that differ
/// in case, spacing or punctuation are the same thing said twice.
fn alphanumerics(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn jaccard(a: &std::collections::HashSet<String>, b: &std::collections::HashSet<String>) -> f64 {
    let shared = a.intersection(b).count();
    let total = a.len() + b.len() - shared;
    if total == 0 {
        0.0
    } else {
        shared as f64 / total as f64
    }
}

/// What a forget also has to remove: the person asked for the fact to be
/// gone, not for one row of it.
struct Echoes<'a> {
    installation_id: &'a str,
    principal_id: &'a str,
    guild: &'a str,
    /// The forgotten fact's user; `None` for a legacy fact.
    owner: Option<String>,
    forgotten_id: &'a str,
    subject: String,
    value: String,
}

impl Echoes<'_> {
    /// Forgets the same person's other active facts that say the same thing
    /// in other words (same subject, [`SAME_FACT`] word overlap), and
    /// deletes their recorded messages that state it (at least
    /// [`SAME_MESSAGE`] of the fact's words that are not its subject). A
    /// message that only mentions the topic stays.
    async fn forget(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        now: i64,
    ) -> Result<(), MemoryError> {
        let words = content_tokens(&self.value);
        // Fewer words cannot tell "the same" from "similar".
        if words.len() < 3 {
            return Ok(());
        }
        let subject = self.subject.trim().to_lowercase();
        let others = sqlx::query(
            "SELECT id, subject, value FROM memory_facts
             WHERE installation_id = ?1 AND principal_id = ?2 AND guild_id = ?3
               AND user_id IS ?4 AND status = 'active' AND id != ?5",
        )
        .bind(self.installation_id)
        .bind(self.principal_id)
        .bind(self.guild)
        .bind(&self.owner)
        .bind(self.forgotten_id)
        .fetch_all(&mut **transaction)
        .await
        .map_err(backend)?;
        for row in &others {
            let other_subject: String = row.try_get("subject").map_err(backend)?;
            let other_value: String = row.try_get("value").map_err(backend)?;
            if other_subject.trim().to_lowercase() != subject
                || jaccard(&words, &content_tokens(&other_value)) < SAME_FACT
            {
                continue;
            }
            let other_id: String = row.try_get("id").map_err(backend)?;
            sqlx::query(
                "UPDATE memory_facts SET status = 'forgotten', updated_at_ms = ?2 WHERE id = ?1",
            )
            .bind(other_id)
            .bind(now)
            .execute(&mut **transaction)
            .await
            .map_err(backend)?;
        }

        let subject_words = content_tokens(&self.subject);
        let distinctive: Vec<&String> = words.difference(&subject_words).collect();
        // One word is too little to tell a statement from a mention.
        if distinctive.len() < 2 {
            return Ok(());
        }
        let needed = (distinctive.len() as f64 * SAME_MESSAGE).ceil() as usize;
        let messages = sqlx::query(
            "SELECT rowid, content FROM memory_messages
             WHERE installation_id = ?1 AND principal_id = ?2 AND guild_id = ?3
               AND user_id IS ?4
             ORDER BY occurred_at_ms DESC LIMIT ?5",
        )
        .bind(self.installation_id)
        .bind(self.principal_id)
        .bind(self.guild)
        .bind(&self.owner)
        .bind(i64::from(ECHO_SCAN_ROWS))
        .fetch_all(&mut **transaction)
        .await
        .map_err(backend)?;
        for row in &messages {
            let content: String = row.try_get("content").map_err(backend)?;
            let message_words = content_tokens(&content);
            let stated = distinctive
                .iter()
                .filter(|word| message_words.contains(word.as_str()))
                .count();
            if stated >= needed {
                let rowid: i64 = row.try_get("rowid").map_err(backend)?;
                sqlx::query("DELETE FROM memory_messages WHERE rowid = ?1")
                    .bind(rowid)
                    .execute(&mut **transaction)
                    .await
                    .map_err(backend)?;
            }
        }
        Ok(())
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

/// Rows a CJK pair search reads before scoring them.
const GRAM_SCAN_ROWS: u32 = 200;
/// Most CJK pairs one query searches for.
const MAX_GRAMS: usize = 24;
/// Most words one FTS5 query carries.
const MAX_TERMS: usize = 40;

/// Words too common to tell facts apart. They are dropped from a query
/// unless that would leave nothing, so a long question keeps the words that
/// matter instead of the first 32 words.
const STOPWORDS: &[&str] = &[
    "a", "about", "after", "again", "all", "also", "am", "an", "and", "any", "are", "as", "at",
    "be", "been", "but", "by", "can", "could", "did", "do", "does", "for", "from", "had", "has",
    "have", "he", "her", "here", "him", "his", "how", "i", "if", "in", "into", "is", "it", "its",
    "just", "me", "my", "no", "not", "of", "on", "or", "our", "out", "she", "should", "so", "than",
    "that", "the", "their", "them", "then", "there", "these", "they", "this", "those", "to", "too",
    "up", "us", "was", "we", "were", "what", "when", "where", "which", "who", "why", "will",
    "with", "would", "you", "your", "yang", "dan", "di", "ke", "dari", "itu", "ini", "apa",
    "siapa", "kapan", "saya", "aku", "ada",
];

/// Turns free text into a safe FTS5 query: each word quoted, joined by OR,
/// so user punctuation and operators (`OR`, `NOT`, `NEAR(`, `*`, `col:`)
/// can never be read as FTS5 syntax. Common words and repeats are dropped
/// and the most words kept are [`MAX_TERMS`].
fn fts_query(text: &str) -> Option<String> {
    let words: Vec<&str> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let distinct = |keep: &dyn Fn(&str) -> bool| -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        words
            .iter()
            .filter(|word| keep(word))
            .map(|word| word.to_lowercase())
            .filter(|word| seen.insert(word.clone()))
            .take(MAX_TERMS)
            .map(|word| format!("\"{word}\""))
            .collect()
    };
    let mut terms = distinct(&|word| {
        let single_letter = word.len() == 1 && word.chars().all(|c| c.is_ascii_alphabetic());
        !single_letter && !STOPWORDS.contains(&word.to_lowercase().as_str())
    });
    if terms.is_empty() {
        terms = distinct(&|_| true);
    }
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
    )
}

/// The character pairs of every CJK run in `text` (a lone character stays
/// as it is), without repeats, at most [`MAX_GRAMS`].
fn cjk_grams(text: &str) -> Vec<String> {
    let mut grams = cjk_pairs(text);
    grams.truncate(MAX_GRAMS);
    grams
}

/// [`cjk_grams`] without the cap.
fn cjk_pairs(text: &str) -> Vec<String> {
    let mut grams: Vec<String> = Vec::new();
    let mut run: Vec<char> = Vec::new();
    let flush = |run: &mut Vec<char>, grams: &mut Vec<String>| {
        if run.len() == 1 {
            grams.push(run[0].to_string());
        }
        grams.extend(run.windows(2).map(|pair| pair.iter().collect::<String>()));
        run.clear();
    };
    for c in text.chars() {
        if is_cjk(c) {
            run.push(c);
        } else {
            flush(&mut run, &mut grams);
        }
    }
    flush(&mut run, &mut grams);
    let mut seen = std::collections::HashSet::new();
    grams.retain(|gram| seen.insert(gram.clone()));
    grams
}

/// How many of `grams` appear in `text`.
fn gram_score(grams: &[String], text: &str) -> usize {
    grams
        .iter()
        .filter(|gram| text.contains(gram.as_str()))
        .count()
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
    use super::*;

    fn scope(principal: &str, user: &str) -> MemoryScope {
        MemoryScope {
            installation_id: "app".into(),
            principal_id: principal.into(),
            guild_id: Some("guild".into()),
            user_id: user.into(),
            conversation: Some("channel".into()),
        }
    }

    fn fact(value: &str, supersedes: Option<String>) -> NewFact {
        NewFact {
            subject: "team".into(),
            kind: "uses".into(),
            value: value.into(),
            importance: 0.5,
            expires_at_ms: None,
            supersedes,
        }
    }

    /// A database written before memory was per user (`MIGRATION` alone
    /// is that shape), with one legacy message and two legacy facts.
    async fn old_database() -> SqlitePool {
        let options = SqliteConnectOptions::from_str("sqlite::memory:").unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::raw_sql(MIGRATION).execute(&pool).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO memory_messages
               (id, installation_id, principal_id, guild_id, session_id, channel_id,
                author_id, role, content, occurred_at_ms)
               VALUES ('m0', 'app', 'member', 'guild', 's', 'channel', 'x', 'user',
                       'we deploy with kamal', 1);
             INSERT INTO memory_facts
               (id, installation_id, principal_id, guild_id, subject, kind, value,
                importance, created_at_ms, updated_at_ms)
               VALUES ('legacy-member', 'app', 'member', 'guild', 'team', 'uses',
                       'The team deploys with kamal', 0.5, 1, 1),
                      ('legacy-owner', 'app', 'owner', 'guild', 'team', 'uses',
                       'The team deploys with kamal', 0.5, 1, 1),
                      ('legacy-owner-2', 'app', 'owner', 'guild', 'team', 'uses',
                       'The team hosts on hetzner', 0.5, 1, 1);",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    fn ids(items: &[Recalled]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item {
                Recalled::Fact { id, .. } | Recalled::Message { id, .. } => id.clone(),
            })
            .collect()
    }

    #[tokio::test]
    async fn migration_keeps_old_rows_as_shared_read_only_legacy() {
        let pool = old_database().await;
        let memory = LocalMemory::from_pool(pool.clone()).await.unwrap();
        // Idempotent: opening the migrated database again changes nothing.
        let memory_again = LocalMemory::from_pool(pool.clone()).await.unwrap();
        let (rows, legacy): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COUNT(*) FILTER (WHERE user_id IS NULL) FROM memory_facts",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((rows, legacy), (3, 3));

        // Every member still recalls the member legacy rows, as before.
        for user in ["xena", "yuri"] {
            assert_eq!(
                ids(&memory
                    .recall(&scope("member", user), "kamal", 18)
                    .await
                    .unwrap()),
                vec!["legacy-member", "m0"]
            );
        }
        // Another role does not.
        assert_eq!(
            ids(&memory_again
                .recall(&scope("peer", "xena"), "kamal", 18)
                .await
                .unwrap()),
            Vec::<String>::new()
        );

        // A member cannot forget or supersede a legacy fact.
        let xena = scope("member", "xena");
        assert!(!memory.forget(&xena, "legacy-member").await.unwrap());
        assert!(matches!(
            memory
                .remember(&xena, &fact("kamal 2", Some("legacy-member".into())))
                .await,
            Err(MemoryError::UnknownFact(_))
        ));
        // The same words saved by a member become a new per-user row.
        let saved = memory
            .remember(&xena, &fact("The team deploys with kamal", None))
            .await
            .unwrap();
        assert_eq!(saved.status, "active");
        let owner: Option<String> =
            sqlx::query_scalar("SELECT user_id FROM memory_facts WHERE id = ?1")
                .bind(&saved.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(owner.as_deref(), Some("xena"));

        // The owner principal may forget or supersede its legacy facts.
        let olivia = scope("owner", "olivia");
        let replaced = memory
            .remember(
                &olivia,
                &fact("The team deploys with k8s", Some("legacy-owner".into())),
            )
            .await
            .unwrap();
        assert_eq!(replaced.status, "active");
        assert!(memory.forget(&olivia, &replaced.id).await.unwrap());
        assert!(memory.forget(&olivia, "legacy-owner-2").await.unwrap());
    }

    async fn fts_hits(pool: &SqlitePool, table: &str, word: &str) -> i64 {
        let sql = match table {
            "memory_messages_fts" => {
                "SELECT COUNT(*) FROM memory_messages_fts WHERE memory_messages_fts MATCH ?1"
            }
            _ => "SELECT COUNT(*) FROM memory_facts_fts WHERE memory_facts_fts MATCH ?1",
        };
        sqlx::query_scalar(sql)
            .bind(word.to_owned())
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    async fn prune_deletes_old_messages_and_stale_facts_with_their_index_rows() {
        let memory = LocalMemory::in_memory().await.unwrap();
        let pool = memory.pool.clone();
        let now = now_ms();
        let day = DAY_MS;
        // More than two batches of old messages, plus one recent message.
        sqlx::query(
            "INSERT INTO memory_messages
               (id, installation_id, principal_id, guild_id, session_id, channel_id,
                author_id, role, content, occurred_at_ms, user_id)
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             SELECT 'old' || i, 'app', 'member', 'guild', 's', 'channel', 'x', 'user',
                    'ancient walrus ' || i, ?1, 'xena' FROM n",
        )
        .bind((now - 181 * day) as i64)
        .bind(PRUNE_BATCH * 2 + 1)
        .execute(&pool)
        .await
        .unwrap();
        let xena = scope("member", "xena");
        let mut recent = Turn {
            id: "new".into(),
            session_id: "s".into(),
            channel_id: "channel".into(),
            thread_id: None,
            author_id: "x".into(),
            role: "user".into(),
            content: "recent walrus".into(),
            reply_to_id: None,
            occurred_at_ms: now - 100 * day,
        };
        memory.record(&xena, &recent).await.unwrap();

        let kept = memory
            .remember(&xena, &fact("kept otter", None))
            .await
            .unwrap();
        let old = memory
            .remember(&xena, &fact("stale heron", None))
            .await
            .unwrap();
        memory
            .remember(&xena, &fact("newer heron", Some(old.id.clone())))
            .await
            .unwrap();
        let gone = memory
            .remember(&xena, &fact("dropped crane", None))
            .await
            .unwrap();
        assert!(memory.forget(&xena, &gone.id).await.unwrap());

        // 29 days after the facts changed: only messages go.
        let pruned = memory
            .prune(Retention::default(), now + 29 * day)
            .await
            .unwrap();
        assert_eq!(
            pruned,
            Pruned {
                messages: (PRUNE_BATCH * 2 + 1) as u64,
                facts: 0
            }
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM memory_messages").await,
            1
        );
        assert_eq!(fts_hits(&pool, "memory_messages_fts", "ancient").await, 0);
        assert_eq!(fts_hits(&pool, "memory_messages_fts", "recent").await, 1);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM memory_facts").await, 4);

        // 31 days later: superseded and forgotten facts go, active stay.
        let pruned = memory
            .prune(Retention::default(), now + 31 * day)
            .await
            .unwrap();
        assert_eq!(pruned.facts, 2);
        let left: Vec<String> = sqlx::query_scalar("SELECT value FROM memory_facts ORDER BY value")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(left, vec!["kept otter", "newer heron"]);
        assert_eq!(fts_hits(&pool, "memory_facts_fts", "stale").await, 0);
        assert_eq!(fts_hits(&pool, "memory_facts_fts", "dropped").await, 0);
        assert_eq!(fts_hits(&pool, "memory_facts_fts", "otter").await, 1);
        assert!(
            ids(&memory.recall(&xena, "otter", 18).await.unwrap()).contains(&kept.id),
            "active facts stay recallable"
        );

        // A window of 0 keeps everything, however old.
        recent.id = "newer".into();
        recent.occurred_at_ms = 1;
        memory.record(&xena, &recent).await.unwrap();
        let off = Retention {
            message_days: 0,
            forgotten_fact_days: 0,
        };
        assert!(off.is_off());
        assert_eq!(
            memory.prune(off, now + 3650 * day).await.unwrap(),
            Pruned::default()
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM memory_messages").await,
            2
        );
    }

    #[test]
    fn fts_query_quotes_words_and_drops_syntax() {
        assert_eq!(
            fts_query("what's my \"coffee\" -order?").as_deref(),
            Some("\"coffee\" OR \"order\"")
        );
        assert_eq!(fts_query("  ?! "), None);
        // Operators are plain words, never FTS5 syntax.
        assert_eq!(
            fts_query("\"foo\" OR NEAR(").as_deref(),
            Some("\"foo\" OR \"near\"")
        );
        // A question made only of common words still searches.
        assert_eq!(
            fts_query("who am I").as_deref(),
            Some("\"who\" OR \"am\" OR \"i\"")
        );
    }

    #[test]
    fn fts_query_keeps_the_end_of_a_long_question() {
        let long = format!("{} kiln", "morning ".repeat(60));
        assert_eq!(
            fts_query(&long).as_deref(),
            Some("\"morning\" OR \"kiln\""),
            "repeats collapse, so the last word is not cut off"
        );
        let many: String = (0..80).map(|i| format!("w{i} ")).collect();
        assert_eq!(
            fts_query(&many).unwrap().matches(" OR ").count(),
            MAX_TERMS - 1
        );
    }

    #[test]
    fn cjk_grams_are_character_pairs_per_run() {
        assert_eq!(
            cjk_grams("我姐姐住在哪里？"),
            vec!["我姐", "姐姐", "姐住", "住在", "在哪", "哪里"]
        );
        assert_eq!(cjk_grams("猫 and 犬"), vec!["猫", "犬"]);
        assert_eq!(cjk_grams("no cjk here"), Vec::<String>::new());
        assert_eq!(gram_score(&cjk_grams("成都"), "姐姐住在成都"), 1);
    }
}
