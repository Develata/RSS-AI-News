//! Backfill input provenance. Storage owns atomicity, not the rendering format.
use super::article_ai_result::{ArticleAiResultRepo, ClaimedAiResult};
use crate::{StorageError, StoragePool};
use async_trait::async_trait;
use sqlx::FromRow;

pub struct HashedInput {
    pub json: String,
    pub sha256: String,
}

#[derive(FromRow)]
pub struct StoredInput {
    pub has_attempts: bool,
    pub kind: String,
    pub version_tag: String,
    pub description: String,
    pub payload_sha256: String,
    pub input_json: Option<String>,
    pub input_sha256: Option<String>,
    pub definition_json: Option<String>,
    pub definition_sha256: Option<String>,
}

impl StoredInput {
    pub fn is_builtin_live(&self) -> bool {
        !self.has_attempts
            && self.input_json.is_none()
            && self.input_sha256.is_none()
            && self.definition_json.is_none()
            && super::rule_version::is_builtin_prompt(
                &self.kind,
                &self.version_tag,
                &self.description,
                &self.payload_sha256,
            )
    }
}

#[derive(FromRow)]
pub struct HeldInput {
    pub input_block_reason: String,
    #[sqlx(flatten)]
    pub task: ClaimedAiResult,
    #[sqlx(flatten)]
    pub input: StoredInput,
}

pub struct Attempt<'a> {
    pub proof: &'a StoredInput,
    pub category_key: &'a str,
    /// Read again after waiting for storage. A pre-lock timestamp alone
    /// cannot establish permission to send.
    pub clock: &'a (dyn Fn() -> time::OffsetDateTime + Sync),
    /// Minimum time for this hop, including the caller's receipt allowance.
    pub required_lease: std::time::Duration,
    pub model_index: i64,
    pub model_id: &'a str,
    pub request_sha256: &'a str,
    pub min_importance_score: i32,
}

impl Attempt<'_> {
    pub fn has_time(&self, end: time::OffsetDateTime, now: time::OffsetDateTime) -> bool {
        end > now && end - now >= self.required_lease
    }
}

const FINISH_ATTEMPT: &str = "UPDATE ai_backfill_attempts SET outcome=$1
    WHERE ai_result_id=$2 AND attempt_count=$3 AND model_index=$4 AND outcome='unknown'";

#[async_trait]
pub trait AiInputRepository {
    /// A reused tag must denote exactly the same experiment.
    async fn register_experiment(
        &self,
        tag: &str,
        description: &str,
        template_sha: &str,
        definition: &HashedInput,
    ) -> Result<i64, StorageError>;
    async fn stored_input(&self, id: i64) -> Result<StoredInput, StorageError>;
    async fn hold_input(
        &self,
        task: &ClaimedAiResult,
        owner: &str,
        reason: &str,
    ) -> Result<bool, StorageError>;
    async fn held_inputs(&self, category: &str, after: i64)
    -> Result<Vec<HeldInput>, StorageError>;
    async fn change_hold(
        &self,
        task: &ClaimedAiResult,
        previous: &str,
        reason: Option<&str>,
    ) -> Result<(), StorageError>;
    async fn begin_attempt(
        &self,
        task: &ClaimedAiResult,
        owner: &str,
        attempt: &Attempt<'_>,
    ) -> Result<Option<time::OffsetDateTime>, StorageError>;
    async fn finish_attempt(
        &self,
        task: &ClaimedAiResult,
        index: i64,
        outcome: &str,
    ) -> Result<(), StorageError>;
}

// All statements use portable SQL, with parameters in first-occurrence order.
macro_rules! dispatch {
    ($repo:expr, $pool:ident, $body:block) => {
        match &$repo.pool {
            StoragePool::Sqlite($pool) => $body,
            StoragePool::Postgres($pool) => $body,
        }
    };
}

#[async_trait]
impl AiInputRepository for ArticleAiResultRepo {
    async fn register_experiment(
        &self,
        tag: &str,
        description: &str,
        template_sha: &str,
        definition: &HashedInput,
    ) -> Result<i64, StorageError> {
        dispatch!(self, pool, {
            let mut tx = pool.begin().await?;
            let inserted=sqlx::query_scalar::<_,i64>("INSERT INTO rule_versions (kind,version_tag,description,payload_sha256,status)
                    VALUES ('prompt',$1,$2,$3,'pending') ON CONFLICT(kind,version_tag) DO NOTHING RETURNING id")
                .bind(tag).bind(description).bind(template_sha).fetch_optional(&mut *tx).await?;
            let id = if let Some(id) = inserted {
                sqlx::query("INSERT INTO ai_backfill_definitions (prompt_version,definition_json,definition_sha256) VALUES ($1,$2,$3)")
                    .bind(id).bind(&definition.json).bind(&definition.sha256).execute(&mut *tx).await?;
                id
            } else {
                sqlx::query_scalar::<_,i64>("SELECT v.id FROM rule_versions v JOIN ai_backfill_definitions d ON d.prompt_version=v.id
                    WHERE v.kind='prompt' AND v.version_tag=$1 AND v.status='pending' AND v.payload_sha256=$2
                    AND d.definition_json=$3 AND d.definition_sha256=$4")
                    .bind(tag).bind(template_sha).bind(&definition.json).bind(&definition.sha256)
                    .fetch_optional(&mut *tx).await?.ok_or_else(||StorageError::Conflict {
                        table:"rule_versions".into(),key:format!("prompt {tag:?} 已占用或回填定义不一致，请换用新的 --prompt-version-tag")
                    })?
            };
            tx.commit().await?;
            Ok(id)
        })
    }

    async fn stored_input(&self, id: i64) -> Result<StoredInput, StorageError> {
        dispatch!(self, pool, {
            Ok(sqlx::query_as("SELECT v.kind,v.version_tag,v.description,v.payload_sha256,r.input_json,r.input_sha256,
                    d.definition_json,d.definition_sha256,
                    EXISTS (SELECT 1 FROM ai_backfill_attempts h WHERE h.ai_result_id=r.id) AS has_attempts
                    FROM article_ai_results r
                    JOIN rule_versions v ON v.id=r.prompt_version
                    LEFT JOIN ai_backfill_definitions d ON d.prompt_version=v.id WHERE r.id=$1")
                .bind(id).fetch_one(pool).await?)
        })
    }

    async fn hold_input(
        &self,
        task: &ClaimedAiResult,
        owner: &str,
        reason: &str,
    ) -> Result<bool, StorageError> {
        dispatch!(self, pool, {
            Ok(sqlx::query("UPDATE article_ai_results SET input_block_reason=$1,state='pending',
                    lease_owner=NULL,lease_expires_at=NULL,started_at=CASE WHEN attempt_count=1 THEN NULL ELSE started_at END,
                    attempt_count=attempt_count-1 WHERE id=$2 AND state='running' AND lease_owner=$3 AND attempt_count=$4")
                .bind(reason).bind(task.id).bind(owner).bind(task.attempt_count).execute(pool).await?.rows_affected()==1)
        })
    }

    async fn held_inputs(
        &self,
        category: &str,
        after: i64,
    ) -> Result<Vec<HeldInput>, StorageError> {
        dispatch!(self, pool, {
            Ok(sqlx::query_as("SELECT r.id,r.article_id,r.prompt_version,r.output_schema_version,r.model_id,r.input_origin,r.attempt_count,r.input_block_reason,
                    v.kind,v.version_tag,v.description,v.payload_sha256,r.input_json,r.input_sha256,d.definition_json,d.definition_sha256,
                    EXISTS (SELECT 1 FROM ai_backfill_attempts h WHERE h.ai_result_id=r.id) AS has_attempts
                    FROM article_ai_results r JOIN rule_versions v ON v.id=r.prompt_version
                    LEFT JOIN ai_backfill_definitions d ON d.prompt_version=v.id
                    JOIN articles a ON a.id=r.article_id
                    JOIN feed_entries fe ON fe.id=a.origin_feed_entry_id JOIN feed_sources fs ON fs.id=fe.source_id
                    WHERE r.input_block_reason IS NOT NULL AND r.state='pending' AND fs.category_key=$1 AND r.id>$2 ORDER BY r.id LIMIT 64")
                .bind(category).bind(after).fetch_all(pool).await?)
        })
    }

    async fn change_hold(
        &self,
        task: &ClaimedAiResult,
        previous: &str,
        reason: Option<&str>,
    ) -> Result<(), StorageError> {
        dispatch!(self, pool, {
            sqlx::query(
                "UPDATE article_ai_results SET input_block_reason=$1
                    WHERE id=$2 AND state='pending' AND attempt_count=$3 AND input_block_reason=$4",
            )
            .bind(reason)
            .bind(task.id)
            .bind(task.attempt_count)
            .bind(previous)
            .execute(pool)
            .await?;
            Ok(())
        })
    }

    async fn begin_attempt(
        &self,
        task: &ClaimedAiResult,
        owner: &str,
        attempt: &Attempt<'_>,
    ) -> Result<Option<time::OffsetDateTime>, StorageError> {
        // The admission point is the durable "unknown" receipt. Compare the
        // exact bytes verified before rendering, including on fallback. No
        // transaction or database lock spans the HTTP exchange.
        let started = (attempt.clock)();
        macro_rules! admit {
            ($pool:expr, $expiry:literal, $now:expr, $lock:literal) => {{
                let mut tx = $pool.begin().await?;
                let proof = attempt.proof;
                let inserted = sqlx::query(concat!(
                    "INSERT INTO ai_backfill_attempts
                       (ai_result_id,attempt_count,model_index,model_id,request_sha256,min_importance_score)
                     SELECT r.id,r.attempt_count,$1,$2,$3,$4 FROM article_ai_results r
                     JOIN rule_versions v ON v.id=r.prompt_version
                     JOIN ai_backfill_definitions d ON d.prompt_version=v.id
                     JOIN articles a ON a.id=r.article_id
                     JOIN feed_entries fe ON fe.id=a.origin_feed_entry_id
                     JOIN feed_sources fs ON fs.id=fe.source_id
                     WHERE r.id=$5 AND r.state='running' AND r.lease_owner=$6 AND r.attempt_count=$7
                       AND ", $expiry, "
                       AND r.input_origin='pinned' AND r.input_block_reason IS NULL
                       AND r.article_id=$9 AND r.prompt_version=$10 AND r.output_schema_version=$11
                       AND r.model_id=$12 AND r.input_json=$13 AND r.input_sha256=$14
                       AND d.definition_json=$15 AND d.definition_sha256=$16
                       AND v.kind='prompt' AND v.payload_sha256=$17 AND fs.category_key=$18
                       AND NOT EXISTS (SELECT 1 FROM ai_backfill_attempts h
                           WHERE h.ai_result_id=r.id AND h.model_index=$1
                             AND (h.model_id<>$2 OR h.request_sha256<>$3))",
                    $lock
                ))
                .bind(attempt.model_index).bind(attempt.model_id).bind(attempt.request_sha256)
                .bind(i64::from(attempt.min_importance_score))
                .bind(task.id).bind(owner).bind(task.attempt_count).bind($now)
                .bind(task.article_id).bind(task.prompt_version).bind(task.output_schema_version)
                .bind(&task.model_id).bind(proof.input_json.as_deref()).bind(proof.input_sha256.as_deref())
                .bind(proof.definition_json.as_deref()).bind(proof.definition_sha256.as_deref())
                .bind(&proof.payload_sha256).bind(attempt.category_key)
                .execute(&mut *tx).await?.rows_affected();
                // On insert the PG row locks / SQLite writer lock remain held.
                // Re-read the deadline after all waits. No attempt is exposed
                // to a replacement worker when we already know we cannot send.
                let deadline = sqlx::query_scalar::<_,time::OffsetDateTime>(
                    "SELECT lease_expires_at FROM article_ai_results
                     WHERE id=$1 AND state='running' AND lease_owner=$2 AND attempt_count=$3
                       AND lease_expires_at IS NOT NULL"
                ).bind(task.id).bind(owner).bind(task.attempt_count).fetch_optional(&mut *tx).await?;
                let now = (attempt.clock)();
                if deadline.is_none_or(|end| end <= now || end <= started) {
                    tx.rollback().await?;
                    return Ok(None);
                }
                if inserted != 1 {
                    return Err(StorageError::Conflict {
                        table: "article_ai_results".into(),
                        key: format!("{} 的回填输入或请求身份已变更", task.id),
                    });
                }
                if deadline.is_some_and(|end| !attempt.has_time(end, now)) {
                    // Valid ownership but insufficient time. Keep the verified
                    // request identity without exposing an ambiguous receipt.
                    let updated = sqlx::query(FINISH_ATTEMPT)
                        .bind("not_sent").bind(task.id).bind(task.attempt_count)
                        .bind(attempt.model_index).execute(&mut *tx).await?;
                    if updated.rows_affected()!=1 {
                        return Err(StorageError::Corruption("AI attempt receipt missing".into()));
                    }
                    tx.commit().await?;
                    return Ok(None);
                }
                tx.commit().await?;
                Ok(deadline)
            }};
        }
        match &self.pool {
            StoragePool::Sqlite(pool) => admit!(
                pool,
                "julianday(r.lease_expires_at)>julianday($8)",
                super::sqlite_instant_cutoff(started),
                ""
            ),
            StoragePool::Postgres(pool) => admit!(
                pool,
                "r.lease_expires_at>$8",
                started,
                " FOR SHARE OF r,v,d,a,fe,fs"
            ),
        }
    }

    async fn finish_attempt(
        &self,
        task: &ClaimedAiResult,
        index: i64,
        outcome: &str,
    ) -> Result<(), StorageError> {
        dispatch!(self, pool, {
            if sqlx::query(FINISH_ATTEMPT)
                .bind(outcome)
                .bind(task.id)
                .bind(task.attempt_count)
                .bind(index)
                .execute(pool)
                .await?
                .rows_affected()
                != 1
            {
                return Err(StorageError::Corruption(
                    "AI attempt receipt missing".into(),
                ));
            }
            Ok(())
        })
    }
}
