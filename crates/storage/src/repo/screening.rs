//! Screening uses the article as the serialization point. Never hold a
//! transaction across a Jev request. PostgreSQL locks quota groups first.
use super::ai_input::HashedInput;
use super::article_ai_result_impl::{pg_upsert_share_side, sqlite_upsert_share_side};
use super::article_ai_result_sql::{INSERT_AI_PENDING_SQL, INSERT_BACKFILL_PENDING_SQL};
use crate::{
    ClaimedDecision, DecisionIdentity, InsertPendingOutcome, NewAiResult, ShareMark, StorageError,
    StoragePool,
};
use time::{Duration, OffsetDateTime};

#[derive(sqlx::FromRow, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub state_sha256: Option<String>,
    article_updated_at: String,
    content_hash: String,
    pub source_key: String,
    pub id: Option<i64>,
    pub state: Option<String>,
    pub lease_expires_at: Option<OffsetDateTime>,
    pub answers_json: Option<String>,
    pub reported_model: Option<String>,
    pub requested_model: Option<String>,
    pub provider: Option<String>,
    pub category_key: Option<String>,
    pub last_error_kind: Option<String>,
}
impl Evidence {
    pub fn running(&self) -> bool {
        self.state.as_deref() == Some("running")
    }
    pub fn expired(&self, now: OffsetDateTime) -> bool {
        self.running() && self.lease_expires_at.is_some_and(|end| end < now)
    }
}
pub struct Verdict {
    pub evidence: Evidence,
    pub action: &'static str,
    pub workflow: &'static str,
    pub mode: &'static str,
    pub route: String,
    pub pass: bool,
    pub reason: &'static str,
    pub evidence_reason: &'static str,
    pub approval_status: &'static str,
    pub score: Option<f64>,
    pub keep: Option<f64>,
    pub importance: Option<f64>,
    pub answers_sha256: Option<String>,
    pub fingerprint: String,
    pub quota: Option<(u32, u32)>,
}

#[derive(Clone)]
pub struct ScreeningRepo(pub StoragePool);
const EVIDENCE: &str = r#"
SELECT fs.source_key,CAST(a.updated_at AS TEXT) AS article_updated_at,a.content_hash,
    d.id,d.state,d.lease_expires_at,d.state_sha256,d.answers_json,d.reported_model,d.requested_model,
    d.provider,d.category_key,d.last_error_kind
FROM articles a
JOIN feed_entries fe ON fe.id=a.origin_feed_entry_id
JOIN feed_sources fs ON fs.id=fe.source_id
LEFT JOIN decision_results d ON d.article_id=a.id AND d.policy_version=$3 AND d.execution_key=$4
WHERE a.id=$1 AND fs.category_key=$2 AND a.state='persisted'
  AND NOT EXISTS(SELECT 1 FROM article_ai_results r WHERE r.article_id=a.id)
"#;

const NEW_DECISION: &str = r#"
INSERT INTO decision_results(article_id,category_key,policy_version,execution_key,provider,requested_model,state,created_at,updated_at)
SELECT a.id,$2,$3,$4,'jev',$5,'pending',$6,$6
FROM articles a JOIN feed_entries fe ON fe.id=a.origin_feed_entry_id
JOIN feed_sources fs ON fs.id=fe.source_id
WHERE a.id=$1 AND fs.category_key=$2 AND a.state='persisted'
  AND NOT EXISTS(SELECT 1 FROM article_ai_results r WHERE r.article_id=a.id)
ON CONFLICT(article_id,policy_version,execution_key) DO NOTHING"#;

const CLAIM_ONE: &str = r#"
UPDATE decision_results SET state='running',lease_owner=$6,lease_expires_at=$7,
 attempt_count=attempt_count+1, started_at=COALESCE(started_at,$8),updated_at=$8
WHERE article_id=$1 AND category_key=$2 AND policy_version=$3 AND execution_key=$4
 AND provider='jev' AND requested_model=$5 AND state='pending' AND attempt_count<$9
 AND lease_owner IS NULL AND lease_expires_at IS NULL
 AND EXISTS(SELECT 1 FROM articles WHERE id=$1 AND state='persisted')
 AND NOT EXISTS(SELECT 1 FROM article_ai_results r WHERE r.article_id=$1)
RETURNING id,article_id,policy_version,execution_key,attempt_count"#;

const SAVE: &str = r#"
INSERT INTO screening_outcomes(article_id,category_key,source_key,route_name,action,workflow,mode,verdict,reason,
    decision_result_id,answers_sha256,policy_version,execution_key,reported_model,
    score,keep_probability,importance_expected,rule_fingerprint,ai_result_id,created_at,
    evidence_reason,approval_status,quota_status)
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23)"#;

// A prefetch may finish between ai-run and freeze. Check the article, not
// just a transient running lease. A first live task and its verdict commit
// together, so a concurrent handoff to the LLM cannot open a gap.
macro_rules! unfinished {
    ($dialect:ident, $sources:literal) => {
        concat!(publish_entries!($dialect), r#"
        SELECT EXISTS (
            SELECT 1 FROM articles a
            JOIN publish_entries fe ON fe.id=a.origin_feed_entry_id
            JOIN feed_sources fs ON fs.id=fe.source_id
            WHERE fs.category_key=$1 AND fe.source_time BETWEEN $2 AND $3
              AND fs.source_key "#, $sources, r#"
              AND (
                (a.state='persisted'
                 AND NOT EXISTS (SELECT 1 FROM article_ai_results r WHERE r.article_id=a.id)
                 AND ($5 OR EXISTS (
                    SELECT 1 FROM decision_results d
                    WHERE d.article_id=a.id AND d.policy_version=$6 AND d.execution_key=$7
                 )))
                OR (a.state='ai_pending' AND EXISTS (
                    SELECT 1 FROM screening_outcomes s
                    JOIN article_ai_results r ON r.id=s.ai_result_id AND r.article_id=s.article_id
                    WHERE s.article_id=a.id AND s.action IN ('gate','top_k')
                      AND r.input_origin='live' AND r.state IN ('pending','running')
                ))
              )
        )"#)
    };
}

impl ScreeningRepo {
    /// Same inclusive source-time bounds as AI publication. Never claim
    /// evidence or mutate the report while checking its readiness.
    pub async fn awaiting_publication(
        &self,
        key: &DecisionIdentity,
        sources: &[&str],
        since: OffsetDateTime,
        until: OffsetDateTime,
        require_prefetch: bool,
    ) -> Result<bool, StorageError> {
        if sources.is_empty() {
            return Ok(false);
        }
        macro_rules! read {
            ($pool:expr, $sql:expr, $start:expr, $end:expr, $keys:expr) => {
                sqlx::query_scalar::<_, bool>($sql)
                    .bind(&key.category_key)
                    .bind($start)
                    .bind($end)
                    .bind($keys)
                    .bind(require_prefetch)
                    .bind(&key.policy_version)
                    .bind(&key.execution_key)
                    .fetch_one($pool)
                    .await?
            };
        }
        Ok(match &self.0 {
            StoragePool::Sqlite(p) => read!(
                p,
                unfinished!(sqlite, "IN (SELECT value FROM json_each($4))"),
                super::sqlite_publish_since(since),
                super::sqlite_publish_until(until),
                sqlx::types::Json(sources)
            ),
            StoragePool::Postgres(p) => {
                read!(p, unfinished!(pg, "= ANY($4)"), since, until, sources)
            }
        })
    }

    pub async fn evidence(
        &self,
        id: i64,
        key: &DecisionIdentity,
    ) -> Result<Option<Evidence>, StorageError> {
        macro_rules! read {
            ($pool:expr) => {
                sqlx::query_as::<_, Evidence>(EVIDENCE)
                    .bind(id)
                    .bind(&key.category_key)
                    .bind(&key.policy_version)
                    .bind(&key.execution_key)
                    .fetch_optional($pool)
                    .await?
            };
        }
        Ok(match &self.0 {
            StoragePool::Sqlite(p) => read!(p),
            StoragePool::Postgres(p) => read!(p),
        })
    }

    pub async fn claim(
        &self,
        id: i64,
        key: &DecisionIdentity,
        model: &str,
        owner: &str,
        lease_seconds: u32,
        max_attempts: u32,
    ) -> Result<Option<ClaimedDecision>, StorageError> {
        let now = OffsetDateTime::now_utc();
        let expiry = now + Duration::seconds(lease_seconds.into());
        macro_rules! claim {
            ($pool:expr,$expiry:expr) => {{
                let mut tx = $pool.begin().await?;
                sqlx::query(NEW_DECISION)
                    .bind(id)
                    .bind(&key.category_key)
                    .bind(&key.policy_version)
                    .bind(&key.execution_key)
                    .bind(model)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                let row = sqlx::query_as::<_, ClaimedDecision>(CLAIM_ONE)
                    .bind(id)
                    .bind(&key.category_key)
                    .bind(&key.policy_version)
                    .bind(&key.execution_key)
                    .bind(model)
                    .bind(owner)
                    .bind($expiry)
                    .bind(now)
                    .bind(i64::from(max_attempts))
                    .fetch_optional(&mut *tx)
                    .await?;
                tx.commit().await?;
                row
            }};
        }
        Ok(match &self.0 {
            StoragePool::Sqlite(p) => claim!(p, super::sqlite_stored_deadline(expiry)),
            StoragePool::Postgres(p) => claim!(p, expiry),
        })
    }

    pub async fn commit(
        &self,
        key: &DecisionIdentity,
        item: &NewAiResult,
        input: Option<&HashedInput>,
        v: &Verdict,
        mark: Option<&ShareMark<'_>>,
        now: OffsetDateTime,
    ) -> Result<InsertPendingOutcome, StorageError> {
        let id = item.article_id;
        let ev = &v.evidence;
        macro_rules! write {
            ($tx:expr, $lock:literal, $decision_lock:literal, $since:literal, $mark:ident) => {{
                let mut tx = $tx;
                let state = sqlx::query_scalar::<_, String>($lock)
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
                // A shadow worker may claim a pending row without advancing
                // the article. Serialize that claim with our final evidence read.
                if v.action != "llm" && let Some(decision_id) = ev.id {
                    sqlx::query($decision_lock).bind(decision_id).execute(&mut *tx).await?;
                }
                let fresh = sqlx::query_as::<_, Evidence>(EVIDENCE)
                    .bind(id)
                    .bind(&key.category_key)
                    .bind(&key.policy_version)
                    .bind(&key.execution_key)
                    .fetch_optional(&mut *tx)
                    .await?;
                if state.as_deref() != Some("persisted") || fresh.is_none() {
                    tx.rollback().await?;
                    return Ok(InsertPendingOutcome {
                        ai_result_id: None,
                        article_advanced: false,
                        article_already_advanced: true,
                        reconciled: false,
                    });
                }
                let fresh = fresh.unwrap();
                if fresh.source_key != ev.source_key || (v.action != "llm" && &fresh != ev) {
                    return Err(StorageError::Conflict {
                        table: "decision_results".into(),
                        key: id.to_string(),
                    });
                }
                if v.action != "llm" && fresh.running() {
                    // The decision row is locked and still matches the read
                    // above. Reclaim just this expired owner atomically with
                    // the observation and task. Never authorize a skip here.
                    if input.is_some() || v.mode != "observe" || !fresh.expired(now)
                        || fresh.category_key.as_deref() != Some(key.category_key.as_str()) {
                        return Err(StorageError::Conflict {
                            table: "decision_results".into(), key: id.to_string(),
                        });
                    }
                    sqlx::query("UPDATE decision_results SET state='pending', lease_owner=NULL,
                         lease_expires_at=NULL, updated_at=$1 WHERE id=$2 AND state='running'")
                        .bind(now).bind(fresh.id).execute(&mut *tx).await?;
                }
                let mut pass = v.pass;
                let mut reason = v.reason;
                if let Some((limit, hours)) = v.quota
                    && pass
                {
                    let used:i64=sqlx::query_scalar(concat!("SELECT COUNT(*) FROM screening_outcomes WHERE category_key=$1 AND route_name=$2 AND action='top_k' AND verdict='pass' AND ", $since))
                                .bind(&key.category_key).bind(&v.route).bind(now-Duration::hours(hours.into()))
                                .fetch_one(&mut *tx).await?;
                    if used >= i64::from(limit) {
                        pass = false;
                        reason = "below_quota";
                    }
                }
                let quota_status = match (v.quota, v.pass, pass) {
                    (None, _, _) => "not_applicable",
                    (Some(_), false, _) => "not_considered",
                    (Some(_), true, true) => "in_quota",
                    (Some(_), true, false) => "below_quota",
                };
                let blocked = !pass && v.mode == "enforce";
                let task: Option<i64> = if blocked {
                    None
                } else if let Some(input) = input {
                    Some(
                        sqlx::query_scalar(INSERT_BACKFILL_PENDING_SQL)
                            .bind(id)
                            .bind(item.prompt_version)
                            .bind(item.output_schema_version)
                            .bind(&item.model_id)
                            .bind(&input.json)
                            .bind(&input.sha256)
                            .fetch_one(&mut *tx)
                            .await?,
                    )
                } else {
                    Some(
                        sqlx::query_scalar(INSERT_AI_PENDING_SQL)
                            .bind(id)
                            .bind(item.prompt_version)
                            .bind(item.output_schema_version)
                            .bind(&item.model_id)
                            .fetch_one(&mut *tx)
                            .await?,
                    )
                };
                sqlx::query(SAVE)
                    .bind(id)
                    .bind(&key.category_key)
                    .bind(&ev.source_key)
                    .bind(&v.route)
                    .bind(v.action)
                    .bind(v.workflow)
                    .bind(v.mode)
                    .bind(if pass { "pass" } else { "skip" })
                    .bind(reason)
                    .bind(ev.id)
                    .bind(&v.answers_sha256)
                    .bind(&key.policy_version)
                    .bind(&key.execution_key)
                    .bind(&ev.reported_model)
                    .bind(v.score)
                    .bind(v.keep)
                    .bind(v.importance)
                    .bind(&v.fingerprint)
                    .bind(task)
                    .bind(now)
                    .bind(v.evidence_reason)
                    .bind(v.approval_status)
                    .bind(quota_status)
                    .execute(&mut *tx)
                    .await?;
                let changed = sqlx::query(
                    "UPDATE articles SET state=$1, updated_at=$2 WHERE id=$3 AND state='persisted'",
                )
                .bind(if blocked {
                    "publish_skipped"
                } else {
                    "ai_pending"
                })
                .bind(now)
                .bind(id)
                .execute(&mut *tx)
                .await?;
                if changed.rows_affected() != 1 {
                    return Err(StorageError::Conflict {
                        table: "articles".into(),
                        key: id.to_string(),
                    });
                }
                if let Some(mark) = mark {
                    $mark(&mut tx, mark, now).await?;
                }
                tx.commit().await?;
                InsertPendingOutcome {
                    ai_result_id: task,
                    article_advanced: true,
                    article_already_advanced: false,
                    reconciled: false,
                }
            }};
        }
        Ok(match &self.0 {
            StoragePool::Sqlite(p) => write!(
                p.begin_with("BEGIN IMMEDIATE").await?,
                "SELECT state FROM articles WHERE id=$1",
                "SELECT id FROM decision_results WHERE id=$1",
                "julianday(created_at)>julianday($3)",
                sqlite_upsert_share_side
            ),
            StoragePool::Postgres(p) => write!(
                {
                    let mut tx = p.begin().await?;
                    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                        .execute(&mut *tx)
                        .await?;
                    if v.quota.is_some() {
                        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1),hashtext($2))")
                            .bind(&key.category_key)
                            .bind(&v.route)
                            .execute(&mut *tx)
                            .await?;
                    }
                    tx
                },
                "SELECT state FROM articles WHERE id=$1 FOR UPDATE",
                "SELECT id FROM decision_results WHERE id=$1 FOR UPDATE",
                "created_at>$3",
                pg_upsert_share_side
            ),
        })
    }
}
