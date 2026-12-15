//! Upgrade safeguards for work queued before input provenance (0014).
use super::rule_version::BUILTIN_PROMPT;
use crate::{StorageError, StoragePool};
use time::OffsetDateTime;

/// Only run against a populated pre-0014 schema. The old active prompt can
/// also belong to an experiment. Its status cannot prove how a task was made.
pub async fn unproven_count(pool: &StoragePool) -> Result<i64, StorageError> {
    const SQL: &str = "SELECT COUNT(*) FROM article_ai_results r
        WHERE r.state IN ('pending','running') AND NOT EXISTS (
            SELECT 1 FROM rule_versions v WHERE v.id=r.prompt_version
            AND v.kind=$1 AND v.version_tag=$2 AND v.description=$3 AND v.payload_sha256=$4)";
    let (kind, tag, description, sha) = BUILTIN_PROMPT;
    macro_rules! count {
        ($db:expr) => {
            sqlx::query_scalar(SQL)
                .bind(kind)
                .bind(tag)
                .bind(description)
                .bind(sha)
                .fetch_one($db)
                .await?
        };
    }
    Ok(match pool {
        StoragePool::Sqlite(db) => count!(db),
        StoragePool::Postgres(db) => count!(db),
    })
}

/// Record a single operator decision, preserving the original failure, reason,
/// attempts and article. No fresh input may be inferred, even with consent.
pub async fn retire_held(
    pool: &StoragePool,
    category: &str,
    task_id: i64,
    prompt_version: i64,
) -> Result<bool, StorageError> {
    const SQL: &str = "UPDATE article_ai_results AS r
        SET state='permanent_failed', completed_at=$1, updated_at=$1,
            input_block_reason='operator_retired_legacy: ' || input_block_reason
        WHERE r.id=$2 AND r.prompt_version=$3
          AND r.state='pending' AND r.input_origin='legacy' AND r.input_block_reason IS NOT NULL
          AND r.lease_owner IS NULL AND r.lease_expires_at IS NULL AND r.completed_at IS NULL
          AND r.input_json IS NULL AND r.input_sha256 IS NULL
          AND NOT EXISTS (SELECT 1 FROM ai_backfill_attempts h WHERE h.ai_result_id=r.id)
          AND NOT EXISTS (SELECT 1 FROM ai_backfill_definitions d WHERE d.prompt_version=r.prompt_version)
          AND EXISTS (SELECT 1 FROM articles a
                      JOIN feed_entries e ON e.id=a.origin_feed_entry_id
                      JOIN feed_sources s ON s.id=e.source_id
                      WHERE a.id=r.article_id AND s.category_key=$4)
          AND EXISTS (SELECT 1 FROM rule_versions v WHERE v.id=r.prompt_version AND v.kind=$5
                      AND NOT (v.version_tag=$6 AND v.description=$7 AND v.payload_sha256=$8))";
    let (kind, tag, description, sha) = BUILTIN_PROMPT;
    macro_rules! update {
        ($db:expr) => {
            sqlx::query(SQL)
                .bind(OffsetDateTime::now_utc())
                .bind(task_id)
                .bind(prompt_version)
                .bind(category)
                .bind(kind)
                .bind(tag)
                .bind(description)
                .bind(sha)
                .execute($db)
                .await?
                .rows_affected()
                == 1
        };
    }
    Ok(match pool {
        StoragePool::Sqlite(db) => update!(db),
        StoragePool::Postgres(db) => update!(db),
    })
}
