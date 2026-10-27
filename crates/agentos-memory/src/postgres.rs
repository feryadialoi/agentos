use pgvector::Vector;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{
    ConversationEvent, CoreMemory, EpisodicHit, MemoryError, MemoryFact, MemoryScope, MemoryStore,
    NewMemoryFact,
};

const EMBEDDING_DIMENSION: usize = 1536;

const MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS conversation_events (
    id TEXT PRIMARY KEY,
    installation_id TEXT NOT NULL,
    principal_id TEXT NOT NULL,
    guild_id TEXT,
    channel_id TEXT NOT NULL,
    thread_id TEXT,
    session_id TEXT NOT NULL,
    author_id TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'system')),
    content TEXT NOT NULL,
    reply_to_event_id TEXT,
    occurred_at_ms BIGINT NOT NULL,
    edited_at_ms BIGINT,
    deleted_at_ms BIGINT,
    search_document tsvector GENERATED ALWAYS AS
        (to_tsvector('english', content)) STORED
);
CREATE INDEX IF NOT EXISTS ix_conversation_events_scope_time
    ON conversation_events (installation_id, principal_id, guild_id, occurred_at_ms DESC);
CREATE INDEX IF NOT EXISTS ix_conversation_events_search
    ON conversation_events USING GIN (search_document);
ALTER TABLE conversation_events
    DROP CONSTRAINT IF EXISTS conversation_events_reply_to_event_id_fkey;

CREATE TABLE IF NOT EXISTS memory_facts (
    id UUID PRIMARY KEY,
    installation_id TEXT NOT NULL,
    principal_id TEXT NOT NULL,
    guild_id TEXT,
    kind TEXT NOT NULL,
    subject TEXT NOT NULL,
    value TEXT NOT NULL,
    source_event_ids JSONB NOT NULL DEFAULT '[]'::jsonb,
    confidence REAL NOT NULL CHECK (confidence BETWEEN 0 AND 1),
    importance REAL NOT NULL CHECK (importance BETWEEN 0 AND 1),
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'superseded', 'forgotten')),
    valid_from_ms BIGINT,
    valid_until_ms BIGINT,
    supersedes UUID REFERENCES memory_facts(id),
    embedding vector(1536),
    created_at_ms BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_memory_facts_scope
    ON memory_facts (installation_id, principal_id, guild_id, status, importance DESC);
CREATE INDEX IF NOT EXISTS ix_memory_facts_embedding
    ON memory_facts USING hnsw (embedding vector_cosine_ops)
    WHERE embedding IS NOT NULL AND status = 'active';
"#;

pub struct PostgresMemoryStore {
    pool: PgPool,
}

impl PostgresMemoryStore {
    pub async fn connect(database_url: &str) -> Result<Self, MemoryError> {
        let pool = PgPool::connect(database_url).await.map_err(backend)?;
        Self::from_pool(pool).await
    }

    pub async fn from_pool(pool: PgPool) -> Result<Self, MemoryError> {
        let vector_installed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'vector')",
        )
        .fetch_one(&pool)
        .await
        .map_err(backend)?;
        if !vector_installed {
            return Err(MemoryError::MissingVectorExtension);
        }
        sqlx::raw_sql(MIGRATION)
            .execute(&pool)
            .await
            .map_err(backend)?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

#[async_trait::async_trait]
impl MemoryStore for PostgresMemoryStore {
    async fn append_event(&self, event: &ConversationEvent) -> Result<(), MemoryError> {
        sqlx::query(
            "INSERT INTO conversation_events
             (id, installation_id, principal_id, guild_id, channel_id, thread_id, session_id,
              author_id, role, content, reply_to_event_id, occurred_at_ms, edited_at_ms, deleted_at_ms)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)
             ON CONFLICT (id) DO UPDATE SET content=EXCLUDED.content,
                 edited_at_ms=EXCLUDED.edited_at_ms, deleted_at_ms=EXCLUDED.deleted_at_ms",
        )
        .bind(&event.id)
        .bind(&event.scope.installation_id)
        .bind(&event.scope.principal_id)
        .bind(&event.scope.guild_id)
        .bind(&event.channel_id)
        .bind(&event.thread_id)
        .bind(&event.session_id)
        .bind(&event.author_id)
        .bind(&event.role)
        .bind(&event.content)
        .bind(&event.reply_to_event_id)
        .bind(event.occurred_at_ms as i64)
        .bind(event.edited_at_ms.map(|v| v as i64))
        .bind(event.deleted_at_ms.map(|v| v as i64))
        .execute(&self.pool)
        .await
        .map_err(backend)?;
        Ok(())
    }

    async fn upsert_fact(&self, fact: &NewMemoryFact) -> Result<MemoryFact, MemoryError> {
        validate_embedding(fact.embedding.as_deref())?;
        let id = Uuid::now_v7();
        let now = now_ms();
        let embedding = fact.embedding.clone().map(Vector::from);
        let mut transaction = self.pool.begin().await.map_err(backend)?;
        if let Some(previous) = fact.supersedes {
            let updated = sqlx::query(
                "UPDATE memory_facts SET status='superseded', updated_at_ms=$5
                 WHERE id=$1 AND installation_id=$2 AND principal_id=$3
                   AND guild_id IS NOT DISTINCT FROM $4 AND status='active'",
            )
            .bind(previous)
            .bind(&fact.scope.installation_id)
            .bind(&fact.scope.principal_id)
            .bind(&fact.scope.guild_id)
            .bind(now as i64)
            .execute(&mut *transaction)
            .await
            .map_err(backend)?;
            if updated.rows_affected() == 0 {
                return Err(MemoryError::InvalidSupersedes(previous));
            }
        }
        sqlx::query(
            "INSERT INTO memory_facts
             (id, installation_id, principal_id, guild_id, kind, subject, value,
              source_event_ids, confidence, importance, valid_from_ms, valid_until_ms,
              supersedes, embedding, created_at_ms, updated_at_ms)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$15)",
        )
        .bind(id)
        .bind(&fact.scope.installation_id)
        .bind(&fact.scope.principal_id)
        .bind(&fact.scope.guild_id)
        .bind(&fact.kind)
        .bind(&fact.subject)
        .bind(&fact.value)
        .bind(serde_json::json!(fact.source_event_ids))
        .bind(fact.confidence.clamp(0.0, 1.0))
        .bind(fact.importance.clamp(0.0, 1.0))
        .bind(fact.valid_from_ms.map(|v| v as i64))
        .bind(fact.valid_until_ms.map(|v| v as i64))
        .bind(fact.supersedes)
        .bind(embedding)
        .bind(now as i64)
        .execute(&mut *transaction)
        .await
        .map_err(backend)?;
        transaction.commit().await.map_err(backend)?;
        Ok(MemoryFact {
            id,
            kind: fact.kind.clone(),
            subject: fact.subject.clone(),
            value: fact.value.clone(),
            confidence: fact.confidence.clamp(0.0, 1.0),
            importance: fact.importance.clamp(0.0, 1.0),
            created_at_ms: now,
        })
    }

    async fn core_memory(
        &self,
        scope: &MemoryScope,
        limit: u32,
    ) -> Result<Vec<CoreMemory>, MemoryError> {
        let rows = sqlx::query(
            "SELECT id, kind, subject, value, confidence, importance
             FROM memory_facts
             WHERE installation_id=$1 AND principal_id=$2
               AND guild_id IS NOT DISTINCT FROM $3 AND status='active'
               AND (valid_until_ms IS NULL OR valid_until_ms > $4)
             ORDER BY importance DESC, updated_at_ms DESC LIMIT $5",
        )
        .bind(&scope.installation_id)
        .bind(&scope.principal_id)
        .bind(&scope.guild_id)
        .bind(now_ms() as i64)
        .bind(i64::from(limit.min(100)))
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?;
        rows.into_iter()
            .map(|row| {
                Ok(CoreMemory {
                    id: row.try_get("id").map_err(backend)?,
                    kind: row.try_get("kind").map_err(backend)?,
                    subject: row.try_get("subject").map_err(backend)?,
                    value: row.try_get("value").map_err(backend)?,
                    confidence: row.try_get("confidence").map_err(backend)?,
                    importance: row.try_get("importance").map_err(backend)?,
                })
            })
            .collect()
    }

    async fn search_episodes(
        &self,
        scope: &MemoryScope,
        query: &str,
        embedding: Option<&[f32]>,
        limit: u32,
    ) -> Result<Vec<EpisodicHit>, MemoryError> {
        validate_embedding(embedding)?;
        let embedding = embedding.map(|values| Vector::from(values.to_vec()));
        let rows = sqlx::query(
            "WITH lexical AS (
                 SELECT id, row_number() OVER
                     (ORDER BY ts_rank_cd(search_document, websearch_to_tsquery('english',$4)) DESC) rank
                 FROM conversation_events
                 WHERE installation_id=$1 AND principal_id=$2
                   AND guild_id IS NOT DISTINCT FROM $3 AND deleted_at_ms IS NULL
                   AND search_document @@ websearch_to_tsquery('english',$4)
                 LIMIT 50
             ), semantic_facts AS (
                 SELECT id, row_number() OVER (ORDER BY embedding <=> $5) rank,
                        embedding <=> $5 distance
                 FROM memory_facts
                 WHERE installation_id=$1 AND principal_id=$2
                   AND guild_id IS NOT DISTINCT FROM $3 AND status='active'
                   AND embedding IS NOT NULL AND $5::vector IS NOT NULL
                 LIMIT 50
             ), semantic AS (
                 SELECT source.id, MIN(s.rank) rank, MIN(s.distance) distance
                 FROM semantic_facts s
                 JOIN memory_facts f ON f.id=s.id
                 JOIN LATERAL jsonb_array_elements_text(f.source_event_ids) source(id) ON true
                 GROUP BY source.id
             )
             SELECT e.id, e.session_id, e.author_id, e.content, e.occurred_at_ms,
                    l.rank lexical_rank, s.distance::real semantic_distance,
                    (COALESCE(1.0 / (60 + l.rank), 0.0)
                     + COALESCE(1.0 / (60 + s.rank), 0.0))::real score
             FROM conversation_events e
             LEFT JOIN lexical l ON l.id=e.id
             LEFT JOIN semantic s ON s.id=e.id
             WHERE l.id IS NOT NULL OR s.id IS NOT NULL
             ORDER BY score DESC LIMIT $6",
        )
        .bind(&scope.installation_id)
        .bind(&scope.principal_id)
        .bind(&scope.guild_id)
        .bind(query)
        .bind(embedding)
        .bind(i64::from(limit.min(50)))
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?;
        rows.into_iter().map(episode_from_row).collect()
    }

    async fn forget_fact(&self, scope: &MemoryScope, id: Uuid) -> Result<bool, MemoryError> {
        let result = sqlx::query(
            "UPDATE memory_facts SET status='forgotten', embedding=NULL, updated_at_ms=$2
             WHERE id=$1 AND status <> 'forgotten' AND installation_id=$3
               AND principal_id=$4 AND guild_id IS NOT DISTINCT FROM $5",
        )
        .bind(id)
        .bind(now_ms() as i64)
        .bind(&scope.installation_id)
        .bind(&scope.principal_id)
        .bind(&scope.guild_id)
        .execute(&self.pool)
        .await
        .map_err(backend)?;
        Ok(result.rows_affected() == 1)
    }
}

fn episode_from_row(row: sqlx::postgres::PgRow) -> Result<EpisodicHit, MemoryError> {
    Ok(EpisodicHit {
        event_id: row.try_get("id").map_err(backend)?,
        session_id: row.try_get("session_id").map_err(backend)?,
        author_id: row.try_get("author_id").map_err(backend)?,
        content: row.try_get("content").map_err(backend)?,
        occurred_at_ms: row
            .try_get::<i64, _>("occurred_at_ms")
            .map_err(backend)?
            .max(0) as u64,
        lexical_rank: row
            .try_get::<Option<i64>, _>("lexical_rank")
            .map_err(backend)?
            .map(|rank| rank as f32),
        semantic_distance: row.try_get("semantic_distance").map_err(backend)?,
        score: row.try_get("score").map_err(backend)?,
    })
}

fn validate_embedding(embedding: Option<&[f32]>) -> Result<(), MemoryError> {
    if let Some(values) = embedding {
        if values.len() != EMBEDDING_DIMENSION {
            return Err(MemoryError::EmbeddingDimension(values.len()));
        }
    }
    Ok(())
}

fn now_ms() -> u64 {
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
    use super::{EMBEDDING_DIMENSION, validate_embedding};
    use crate::MemoryError;

    #[test]
    fn embedding_dimension_is_explicit_and_enforced() {
        assert!(validate_embedding(None).is_ok());
        assert!(validate_embedding(Some(&vec![0.0; EMBEDDING_DIMENSION])).is_ok());
        assert!(matches!(
            validate_embedding(Some(&[0.0; 3])),
            Err(MemoryError::EmbeddingDimension(3))
        ));
    }
}
