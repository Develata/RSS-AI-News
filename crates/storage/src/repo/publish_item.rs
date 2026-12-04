use std::num::NonZeroU32;

use async_trait::async_trait;
use rss_ai_news_domain::{Score0To100, model::PublishItem};
use sqlx::{FromRow, PgPool, SqlitePool};
use time::OffsetDateTime;

use crate::{StorageError, StoragePool};

#[derive(Debug, Clone, FromRow)]
pub struct PublishCandidateRow {
    pub article_id: i64,
    pub article_ai_result_id: Option<i64>,
    pub title: String,
    pub canonical_link: String,
    pub summary: String,
    pub tags_json: String,
    pub importance_score: Option<i32>,
    pub source_display_name: String,
    pub category_key: String,
    pub published_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone)]
pub struct FreezeSnapshotItem {
    pub position: i64,
    pub article_id: i64,
    pub article_ai_result_id: Option<i64>,
    pub frozen_title: String,
    pub frozen_summary: String,
    pub frozen_tags_json: String,
    pub frozen_score: Option<i32>,
    pub frozen_canonical_link: String,
    pub frozen_source_display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreezeSnapshotStatus {
    Frozen,
    PublishRecordConflict,
    /// The article is neither `persisted` (to promote) nor `ready_for_publish`
    /// any more; nothing was written.
    ArticleStateConflict {
        article_id: i64,
    },
    /// The article was frozen into another, not-failed publish record after
    /// selection (lost a concurrent freeze); nothing was written.
    ArticleOwnershipConflict {
        article_id: i64,
        owner_record_id: i64,
    },
}

/// An article of a record's snapshot that another, winning snapshot also
/// holds (ADR 0012 §2, P-B1). Only data written before migration 0008 can
/// contain such a pair: every later freeze re-checks ownership inside its
/// transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotOwnershipConflict {
    pub article_id: i64,
    pub owner_record_id: i64,
}

#[derive(Debug, Clone)]
pub struct FreezeSnapshotOutcome {
    pub status: FreezeSnapshotStatus,
    pub item_ids: Vec<i64>,
}

#[async_trait]
pub trait PublishItemRepository: Send + Sync {
    async fn select_ai_path_candidates(
        &self,
        category_key: &str,
        min_importance_score: i32,
        published_since: OffsetDateTime,
        published_until: OffsetDateTime,
        max_items: NonZeroU32,
    ) -> Result<Vec<PublishCandidateRow>, StorageError>;

    async fn select_ai_off_passthrough_candidates(
        &self,
        category_key: &str,
        published_since: OffsetDateTime,
        published_until: OffsetDateTime,
        max_items: NonZeroU32,
    ) -> Result<Vec<PublishCandidateRow>, StorageError>;

    async fn freeze_snapshot(
        &self,
        publish_record_id: i64,
        owner: &str,
        items: Vec<FreezeSnapshotItem>,
        ai_off_promote_article_ids: Vec<i64>,
        now: OffsetDateTime,
    ) -> Result<FreezeSnapshotOutcome, StorageError>;

    async fn list_by_publish_record(
        &self,
        publish_record_id: i64,
    ) -> Result<Vec<PublishItem>, StorageError>;

    /// First article of `publish_record_id`'s snapshot that another
    /// not-`failed` record also holds and keeps: an owner already
    /// `published_*` (its articles are `published`) always wins, otherwise the
    /// lower record id wins. store_local and remote call this before writing
    /// externally, so of two legacy snapshots sharing an article only the
    /// winner reaches a file or GitHub.
    async fn find_snapshot_ownership_conflict(
        &self,
        publish_record_id: i64,
    ) -> Result<Option<SnapshotOwnershipConflict>, StorageError>;
}

#[derive(Debug, Clone)]
pub struct PublishItemRepo {
    pool: StoragePool,
}

impl PublishItemRepo {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool: StoragePool::Sqlite(pool),
        }
    }

    /// W11-P3-C-4：PG 入口；旧 `new(SqlitePool)` thin wrapper 保留兼容。
    pub fn new_with_storage(pool: StoragePool) -> Self {
        Self { pool }
    }
}

// ── 共享 SQL ───────────────────────────────────────────────────

const SELECT_AI_PATH_CANDIDATES_SQL: &str = r#"
WITH ranked AS (
    SELECT id, article_id, importance_score,
           ROW_NUMBER() OVER (
               PARTITION BY article_id
               ORDER BY importance_score DESC, id ASC
           ) AS rn
    FROM article_ai_results
    WHERE state = 'succeeded'
      AND keep_decision = 1
      AND importance_score IS NOT NULL
      AND importance_score >= $1
)
SELECT a.id AS article_id,
       aar.id AS article_ai_result_id,
       a.title,
       a.canonical_link,
       COALESCE(aar.summary, '') AS summary,
       COALESCE(aar.tags_json, '[]') AS tags_json,
       aar.importance_score,
       fs.display_name AS source_display_name,
       fs.category_key,
       fe.published_at
FROM articles a
JOIN ranked top ON top.article_id = a.id AND top.rn = 1
JOIN article_ai_results aar ON aar.id = top.id
JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
JOIN feed_sources fs ON fs.id = fe.source_id
WHERE a.state = 'ready_for_publish'
  AND fs.category_key = $2
  AND COALESCE(fe.published_at, fe.discovered_at) >= $3
  AND COALESCE(fe.published_at, fe.discovered_at) <= $4
  AND NOT EXISTS (
      -- Snapshot ownership (ADR 0012): an article frozen into another
      -- publish record that has not failed belongs to that snapshot; so
      -- does one of a failed-unknown record (failed, marked: its report
      -- may have landed) until the settle finds its report or an
      -- operator confirms the outcome with `publish-audit` (R6, B1, R8 D1).
      SELECT 1
      FROM publish_items owned
      JOIN publish_records owner_record ON owner_record.id = owned.publish_record_id
      WHERE owned.article_id = a.id
        AND (owner_record.state <> 'failed'
             OR owner_record.last_error_kind = 'remote_write_unverified')
  )
ORDER BY aar.importance_score DESC, a.created_at DESC, a.id ASC
LIMIT $5
"#;

/// PG 上 `NULL AS article_ai_result_id` / `NULL AS importance_score` 需要显式 cast，
/// 否则 sqlx decode 到 `Option<i64>` / `Option<i32>` 时 PG 返回的 column 类型不明
/// 会触发 "column 'article_ai_result_id' is unknown type" 之类失败。
/// SQLite 的动态类型对此不敏感，故 SQLite/PG 两套 SQL：PG 加 `::BIGINT` / `::INTEGER`。
const SELECT_AI_OFF_PASSTHROUGH_SQLITE_SQL: &str = r#"
SELECT a.id AS article_id,
       NULL AS article_ai_result_id,
       a.title,
       a.canonical_link,
       COALESCE(fe.summary_raw, '') AS summary,
       '[]' AS tags_json,
       NULL AS importance_score,
       fs.display_name AS source_display_name,
       fs.category_key,
       fe.published_at
FROM articles a
JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
JOIN feed_sources fs ON fs.id = fe.source_id
WHERE fs.category_key = $1
  AND a.state IN ('persisted', 'ready_for_publish')
  AND COALESCE(fe.published_at, fe.discovered_at) >= $2
  AND COALESCE(fe.published_at, fe.discovered_at) <= $3
  AND NOT EXISTS (
      SELECT 1 FROM article_ai_results aar WHERE aar.article_id = a.id
  )
  AND NOT EXISTS (
      -- Snapshot ownership (ADR 0012): an article frozen into another
      -- publish record that has not failed belongs to that snapshot; so
      -- does one of a failed-unknown record (failed, marked: its report
      -- may have landed) until the settle finds its report or an
      -- operator confirms the outcome with `publish-audit` (R6, B1, R8 D1).
      SELECT 1
      FROM publish_items owned
      JOIN publish_records owner_record ON owner_record.id = owned.publish_record_id
      WHERE owned.article_id = a.id
        AND (owner_record.state <> 'failed'
             OR owner_record.last_error_kind = 'remote_write_unverified')
  )
ORDER BY a.created_at DESC, a.id ASC
LIMIT $4
"#;

const SELECT_AI_OFF_PASSTHROUGH_PG_SQL: &str = r#"
SELECT a.id AS article_id,
       NULL::BIGINT AS article_ai_result_id,
       a.title,
       a.canonical_link,
       COALESCE(fe.summary_raw, '') AS summary,
       '[]' AS tags_json,
       NULL::INTEGER AS importance_score,
       fs.display_name AS source_display_name,
       fs.category_key,
       fe.published_at
FROM articles a
JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
JOIN feed_sources fs ON fs.id = fe.source_id
WHERE fs.category_key = $1
  AND a.state IN ('persisted', 'ready_for_publish')
  AND COALESCE(fe.published_at, fe.discovered_at) >= $2
  AND COALESCE(fe.published_at, fe.discovered_at) <= $3
  AND NOT EXISTS (
      SELECT 1 FROM article_ai_results aar WHERE aar.article_id = a.id
  )
  AND NOT EXISTS (
      -- Snapshot ownership (ADR 0012): an article frozen into another
      -- publish record that has not failed belongs to that snapshot; so
      -- does one of a failed-unknown record (failed, marked: its report
      -- may have landed) until the settle finds its report or an
      -- operator confirms the outcome with `publish-audit` (R6, B1, R8 D1).
      SELECT 1
      FROM publish_items owned
      JOIN publish_records owner_record ON owner_record.id = owned.publish_record_id
      WHERE owned.article_id = a.id
        AND (owner_record.state <> 'failed'
             OR owner_record.last_error_kind = 'remote_write_unverified')
  )
ORDER BY a.created_at DESC, a.id ASC
LIMIT $4
"#;

const PROMOTE_ARTICLE_READY_FOR_PUBLISH_SQL: &str = r#"
UPDATE articles
SET state = 'ready_for_publish', updated_at = $1
WHERE id = $2 AND state = 'persisted'
"#;

const SELECT_ARTICLE_STATE_SQL: &str = "SELECT state FROM articles WHERE id = $1";

/// Another publish record that already owns the article: one that has not
/// failed, or a failed-unknown one (failed, marked: its report may have
/// landed; R7 L4). Checked inside the freeze transaction after selection,
/// so a record that became failed-unknown between the selection and the
/// freeze still keeps the article out of the new snapshot.
const SELECT_ACTIVE_SNAPSHOT_OWNER_SQL: &str = r#"
SELECT owner_record.id
FROM publish_items owned
JOIN publish_records owner_record ON owner_record.id = owned.publish_record_id
WHERE owned.article_id = $1
  AND owner_record.id <> $2
  AND (owner_record.state <> 'failed'
       OR owner_record.last_error_kind = 'remote_write_unverified')
ORDER BY owner_record.id
LIMIT 1
"#;

/// PostgreSQL: lock the snapshot's articles in id order before the ownership
/// check, so two concurrent freezes of the same article serialise (the second
/// blocks, then sees the first's committed items) without deadlocking.
const SET_READ_COMMITTED_PG_SQL: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";

const LOCK_ARTICLES_FOR_FREEZE_PG_SQL: &str =
    "SELECT id FROM articles WHERE id = ANY($1) ORDER BY id FOR UPDATE";

const INSERT_PUBLISH_ITEM_SQL: &str = r#"
INSERT INTO publish_items (
    publish_record_id, position, article_id, article_ai_result_id,
    frozen_title, frozen_summary, frozen_tags_json, frozen_score,
    frozen_canonical_link, frozen_source_display_name
)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
RETURNING id
"#;

const FREEZE_PUBLISH_RECORD_SQL: &str = r#"
UPDATE publish_records
SET state = 'snapshot_frozen',
    snapshot_frozen_at = $1,
    lease_owner = NULL,
    lease_expires_at = NULL,
    stage_attempt_count = 0,
    next_attempt_at = NULL,
    unverified_write_path = NULL,
    unverified_write_blob_shas = NULL,
    unverified_write_authorized_at = NULL,
    last_error = NULL,
    last_error_kind = NULL,
    updated_at = $2
WHERE id = $3 AND lease_owner = $4 AND state = 'pending'
"#;

/// The rank of a record holding an article (R3F-P-B1, R7 L4): published
/// first, then failed-unknown (its report may already carry the article),
/// then every other holder.
macro_rules! holder_rank {
    ($record:literal) => {
        concat!(
            "CASE WHEN ",
            $record,
            ".state IN ('published_local', 'published_remote') THEN 0 WHEN ",
            $record,
            ".state = 'failed' AND ",
            $record,
            ".last_error_kind = 'remote_write_unverified' THEN 1 ELSE 2 END"
        )
    };
}

/// Same text on both dialects. One ranking of the records holding an
/// article (R3F-P-B1, ADR 0012 §2): published records first, then
/// failed-unknown records (R7 L4: a snapshot frozen before its articles'
/// earlier record became failed-unknown waits until that record is
/// settled), then the lowest record id. Plain `failed` records hold
/// nothing. Record `$1` loses an article to every holder ranked above it,
/// and the reported owner is the top-ranked one, so every loser names the
/// same winner (a published holder even when a lower unpublished one exists).
const SELECT_SNAPSHOT_OWNERSHIP_CONFLICT_SQL: &str = concat!(
    "SELECT mine.article_id AS article_id, owner_record.id AS owner_record_id \
     FROM publish_items mine \
     JOIN publish_records mine_record ON mine_record.id = mine.publish_record_id \
     JOIN publish_items theirs \
       ON theirs.article_id = mine.article_id \
      AND theirs.publish_record_id <> mine.publish_record_id \
     JOIN publish_records owner_record ON owner_record.id = theirs.publish_record_id \
     WHERE mine.publish_record_id = $1 \
       AND (owner_record.state <> 'failed' \
            OR owner_record.last_error_kind = 'remote_write_unverified') \
       AND (",
    holder_rank!("owner_record"),
    " < ",
    holder_rank!("mine_record"),
    " OR (",
    holder_rank!("owner_record"),
    " = ",
    holder_rank!("mine_record"),
    " AND owner_record.id < mine_record.id)) \
     ORDER BY mine.position ASC, mine.article_id ASC, ",
    holder_rank!("owner_record"),
    " ASC, owner_record.id ASC LIMIT 1"
);

const LIST_PUBLISH_ITEMS_BY_RECORD_SQL: &str = r#"
SELECT id, publish_record_id, position, article_id, article_ai_result_id,
       frozen_title, frozen_summary, frozen_tags_json, frozen_score,
       frozen_canonical_link, frozen_source_display_name, created_at
FROM publish_items
WHERE publish_record_id = $1
ORDER BY position ASC, id ASC
"#;

// ── trait 实现：按 backend 分发 ─────────────────────────────────

#[async_trait]
impl PublishItemRepository for PublishItemRepo {
    async fn select_ai_path_candidates(
        &self,
        category_key: &str,
        min_importance_score: i32,
        published_since: OffsetDateTime,
        published_until: OffsetDateTime,
        max_items: NonZeroU32,
    ) -> Result<Vec<PublishCandidateRow>, StorageError> {
        match &self.pool {
            StoragePool::Sqlite(p) => {
                sqlite_select_ai_path_candidates(
                    p,
                    category_key,
                    min_importance_score,
                    published_since,
                    published_until,
                    max_items,
                )
                .await
            }
            StoragePool::Postgres(p) => {
                pg_select_ai_path_candidates(
                    p,
                    category_key,
                    min_importance_score,
                    published_since,
                    published_until,
                    max_items,
                )
                .await
            }
        }
    }

    async fn select_ai_off_passthrough_candidates(
        &self,
        category_key: &str,
        published_since: OffsetDateTime,
        published_until: OffsetDateTime,
        max_items: NonZeroU32,
    ) -> Result<Vec<PublishCandidateRow>, StorageError> {
        match &self.pool {
            StoragePool::Sqlite(p) => {
                sqlite_select_ai_off_passthrough_candidates(
                    p,
                    category_key,
                    published_since,
                    published_until,
                    max_items,
                )
                .await
            }
            StoragePool::Postgres(p) => {
                pg_select_ai_off_passthrough_candidates(
                    p,
                    category_key,
                    published_since,
                    published_until,
                    max_items,
                )
                .await
            }
        }
    }

    async fn freeze_snapshot(
        &self,
        publish_record_id: i64,
        owner: &str,
        items: Vec<FreezeSnapshotItem>,
        ai_off_promote_article_ids: Vec<i64>,
        now: OffsetDateTime,
    ) -> Result<FreezeSnapshotOutcome, StorageError> {
        match &self.pool {
            StoragePool::Sqlite(p) => {
                sqlite_freeze_snapshot(
                    p,
                    publish_record_id,
                    owner,
                    items,
                    ai_off_promote_article_ids,
                    now,
                )
                .await
            }
            StoragePool::Postgres(p) => {
                pg_freeze_snapshot(
                    p,
                    publish_record_id,
                    owner,
                    items,
                    ai_off_promote_article_ids,
                    now,
                )
                .await
            }
        }
    }

    async fn list_by_publish_record(
        &self,
        publish_record_id: i64,
    ) -> Result<Vec<PublishItem>, StorageError> {
        match &self.pool {
            StoragePool::Sqlite(p) => sqlite_list_by_publish_record(p, publish_record_id).await,
            StoragePool::Postgres(p) => pg_list_by_publish_record(p, publish_record_id).await,
        }
    }

    async fn find_snapshot_ownership_conflict(
        &self,
        publish_record_id: i64,
    ) -> Result<Option<SnapshotOwnershipConflict>, StorageError> {
        let row = match &self.pool {
            StoragePool::Sqlite(p) => {
                sqlx::query_as::<_, (i64, i64)>(SELECT_SNAPSHOT_OWNERSHIP_CONFLICT_SQL)
                    .bind(publish_record_id)
                    .fetch_optional(p)
                    .await
            }
            StoragePool::Postgres(p) => {
                sqlx::query_as::<_, (i64, i64)>(SELECT_SNAPSHOT_OWNERSHIP_CONFLICT_SQL)
                    .bind(publish_record_id)
                    .fetch_optional(p)
                    .await
            }
        }
        .map_err(StorageError::from)?;
        Ok(
            row.map(|(article_id, owner_record_id)| SnapshotOwnershipConflict {
                article_id,
                owner_record_id,
            }),
        )
    }
}

fn conflict(status: FreezeSnapshotStatus) -> FreezeSnapshotOutcome {
    FreezeSnapshotOutcome {
        status,
        item_ids: Vec::new(),
    }
}

// ── SQLite helper ──────────────────────────────────────────────

async fn sqlite_select_ai_path_candidates(
    pool: &SqlitePool,
    category_key: &str,
    min_importance_score: i32,
    published_since: OffsetDateTime,
    published_until: OffsetDateTime,
    max_items: NonZeroU32,
) -> Result<Vec<PublishCandidateRow>, StorageError> {
    sqlx::query_as::<_, PublishCandidateRow>(SELECT_AI_PATH_CANDIDATES_SQL)
        .bind(min_importance_score)
        .bind(category_key)
        .bind(published_since)
        .bind(published_until)
        .bind(i64::from(max_items.get()))
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)
}

async fn sqlite_select_ai_off_passthrough_candidates(
    pool: &SqlitePool,
    category_key: &str,
    published_since: OffsetDateTime,
    published_until: OffsetDateTime,
    max_items: NonZeroU32,
) -> Result<Vec<PublishCandidateRow>, StorageError> {
    sqlx::query_as::<_, PublishCandidateRow>(SELECT_AI_OFF_PASSTHROUGH_SQLITE_SQL)
        .bind(category_key)
        .bind(published_since)
        .bind(published_until)
        .bind(i64::from(max_items.get()))
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)
}

async fn sqlite_freeze_snapshot(
    pool: &SqlitePool,
    publish_record_id: i64,
    owner: &str,
    items: Vec<FreezeSnapshotItem>,
    ai_off_promote_article_ids: Vec<i64>,
    now: OffsetDateTime,
) -> Result<FreezeSnapshotOutcome, StorageError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;

    // SQLite: the owner-guarded record UPDATE is the transaction's first
    // statement, so the write lock is held before any read below (no
    // read-then-upgrade busy failure) and freezes are serialised.

    let result = sqlx::query(FREEZE_PUBLISH_RECORD_SQL)
        .bind(now)
        .bind(now)
        .bind(publish_record_id)
        .bind(owner)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    if result.rows_affected() == 0 {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(conflict(FreezeSnapshotStatus::PublishRecordConflict));
    }

    // Ownership re-check inside the transaction: selection ran outside it.
    for item in &items {
        let owner_record_id = sqlx::query_scalar::<_, i64>(SELECT_ACTIVE_SNAPSHOT_OWNER_SQL)
            .bind(item.article_id)
            .bind(publish_record_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(StorageError::from)?;
        if let Some(owner_record_id) = owner_record_id {
            tx.rollback().await.map_err(StorageError::from)?;
            return Ok(conflict(FreezeSnapshotStatus::ArticleOwnershipConflict {
                article_id: item.article_id,
                owner_record_id,
            }));
        }
    }

    // AI-off: promote `persisted` articles; an article already
    // `ready_for_publish` (a leftover of a failed snapshot, unowned per the
    // check above) is kept as is. The state is read inside the transaction.
    for article_id in ai_off_promote_article_ids {
        let promoted = sqlx::query(PROMOTE_ARTICLE_READY_FOR_PUBLISH_SQL)
            .bind(now)
            .bind(article_id)
            .execute(&mut *tx)
            .await
            .map_err(StorageError::from)?
            .rows_affected();
        if promoted == 0 {
            let state = sqlx::query_scalar::<_, String>(SELECT_ARTICLE_STATE_SQL)
                .bind(article_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(StorageError::from)?;
            if state.as_deref() != Some("ready_for_publish") {
                tx.rollback().await.map_err(StorageError::from)?;
                return Ok(conflict(FreezeSnapshotStatus::ArticleStateConflict {
                    article_id,
                }));
            }
        }
    }

    let mut item_ids = Vec::with_capacity(items.len());
    for item in items {
        let id = sqlx::query_scalar::<_, i64>(INSERT_PUBLISH_ITEM_SQL)
            .bind(publish_record_id)
            .bind(item.position)
            .bind(item.article_id)
            .bind(item.article_ai_result_id)
            .bind(item.frozen_title)
            .bind(item.frozen_summary)
            .bind(item.frozen_tags_json)
            .bind(item.frozen_score)
            .bind(item.frozen_canonical_link)
            .bind(item.frozen_source_display_name)
            .fetch_one(&mut *tx)
            .await
            .map_err(StorageError::from)?;
        item_ids.push(id);
    }

    tx.commit().await.map_err(StorageError::from)?;
    Ok(FreezeSnapshotOutcome {
        status: FreezeSnapshotStatus::Frozen,
        item_ids,
    })
}

async fn sqlite_list_by_publish_record(
    pool: &SqlitePool,
    publish_record_id: i64,
) -> Result<Vec<PublishItem>, StorageError> {
    let rows = sqlx::query_as::<_, PublishItemRow>(LIST_PUBLISH_ITEMS_BY_RECORD_SQL)
        .bind(publish_record_id)
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)?;
    rows.into_iter().map(PublishItemRow::try_into).collect()
}

// ── PostgreSQL helper（W11-P3-C-4） ─────────────────────────────

async fn pg_select_ai_path_candidates(
    pool: &PgPool,
    category_key: &str,
    min_importance_score: i32,
    published_since: OffsetDateTime,
    published_until: OffsetDateTime,
    max_items: NonZeroU32,
) -> Result<Vec<PublishCandidateRow>, StorageError> {
    sqlx::query_as::<_, PublishCandidateRow>(SELECT_AI_PATH_CANDIDATES_SQL)
        .bind(min_importance_score)
        .bind(category_key)
        .bind(published_since)
        .bind(published_until)
        .bind(i64::from(max_items.get()))
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)
}

async fn pg_select_ai_off_passthrough_candidates(
    pool: &PgPool,
    category_key: &str,
    published_since: OffsetDateTime,
    published_until: OffsetDateTime,
    max_items: NonZeroU32,
) -> Result<Vec<PublishCandidateRow>, StorageError> {
    sqlx::query_as::<_, PublishCandidateRow>(SELECT_AI_OFF_PASSTHROUGH_PG_SQL)
        .bind(category_key)
        .bind(published_since)
        .bind(published_until)
        .bind(i64::from(max_items.get()))
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)
}

async fn pg_freeze_snapshot(
    pool: &PgPool,
    publish_record_id: i64,
    owner: &str,
    items: Vec<FreezeSnapshotItem>,
    ai_off_promote_article_ids: Vec<i64>,
    now: OffsetDateTime,
) -> Result<FreezeSnapshotOutcome, StorageError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    // The ownership re-check below must see the rival's items committed while
    // this transaction waited on the article lock: READ COMMITTED takes a new
    // snapshot per statement, REPEATABLE READ (a possible database / role
    // default) would keep the one from before the wait and let both freezes
    // commit (R1-P-S4). Must be the transaction's first statement.
    sqlx::query(SET_READ_COMMITTED_PG_SQL)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;

    let result = sqlx::query(FREEZE_PUBLISH_RECORD_SQL)
        .bind(now)
        .bind(now)
        .bind(publish_record_id)
        .bind(owner)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    if result.rows_affected() == 0 {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(conflict(FreezeSnapshotStatus::PublishRecordConflict));
    }

    let article_ids = items.iter().map(|item| item.article_id).collect::<Vec<_>>();
    sqlx::query(LOCK_ARTICLES_FOR_FREEZE_PG_SQL)
        .bind(&article_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(StorageError::from)?;

    // Ownership re-check inside the transaction: selection ran outside it.
    for item in &items {
        let owner_record_id = sqlx::query_scalar::<_, i64>(SELECT_ACTIVE_SNAPSHOT_OWNER_SQL)
            .bind(item.article_id)
            .bind(publish_record_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(StorageError::from)?;
        if let Some(owner_record_id) = owner_record_id {
            tx.rollback().await.map_err(StorageError::from)?;
            return Ok(conflict(FreezeSnapshotStatus::ArticleOwnershipConflict {
                article_id: item.article_id,
                owner_record_id,
            }));
        }
    }

    // AI-off: promote `persisted` articles; an article already
    // `ready_for_publish` (a leftover of a failed snapshot, unowned per the
    // check above) is kept as is. The state is read inside the transaction.
    for article_id in ai_off_promote_article_ids {
        let promoted = sqlx::query(PROMOTE_ARTICLE_READY_FOR_PUBLISH_SQL)
            .bind(now)
            .bind(article_id)
            .execute(&mut *tx)
            .await
            .map_err(StorageError::from)?
            .rows_affected();
        if promoted == 0 {
            let state = sqlx::query_scalar::<_, String>(SELECT_ARTICLE_STATE_SQL)
                .bind(article_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(StorageError::from)?;
            if state.as_deref() != Some("ready_for_publish") {
                tx.rollback().await.map_err(StorageError::from)?;
                return Ok(conflict(FreezeSnapshotStatus::ArticleStateConflict {
                    article_id,
                }));
            }
        }
    }

    let mut item_ids = Vec::with_capacity(items.len());
    for item in items {
        let id = sqlx::query_scalar::<_, i64>(INSERT_PUBLISH_ITEM_SQL)
            .bind(publish_record_id)
            .bind(item.position)
            .bind(item.article_id)
            .bind(item.article_ai_result_id)
            .bind(item.frozen_title)
            .bind(item.frozen_summary)
            .bind(item.frozen_tags_json)
            .bind(item.frozen_score)
            .bind(item.frozen_canonical_link)
            .bind(item.frozen_source_display_name)
            .fetch_one(&mut *tx)
            .await
            .map_err(StorageError::from)?;
        item_ids.push(id);
    }

    tx.commit().await.map_err(StorageError::from)?;
    Ok(FreezeSnapshotOutcome {
        status: FreezeSnapshotStatus::Frozen,
        item_ids,
    })
}

async fn pg_list_by_publish_record(
    pool: &PgPool,
    publish_record_id: i64,
) -> Result<Vec<PublishItem>, StorageError> {
    let rows = sqlx::query_as::<_, PublishItemRow>(LIST_PUBLISH_ITEMS_BY_RECORD_SQL)
        .bind(publish_record_id)
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)?;
    rows.into_iter().map(PublishItemRow::try_into).collect()
}

// ── row 类型 ────────────────────────────────────────────────────

#[derive(Debug, FromRow)]
struct PublishItemRow {
    id: i64,
    publish_record_id: i64,
    position: i64,
    article_id: i64,
    article_ai_result_id: Option<i64>,
    frozen_title: String,
    frozen_summary: String,
    frozen_tags_json: String,
    frozen_score: Option<i32>,
    frozen_canonical_link: String,
    frozen_source_display_name: String,
    created_at: OffsetDateTime,
}

impl TryFrom<PublishItemRow> for PublishItem {
    type Error = StorageError;

    fn try_from(row: PublishItemRow) -> Result<Self, Self::Error> {
        let frozen_score = row
            .frozen_score
            .map(score_from_i32)
            .transpose()
            .map_err(StorageError::Corruption)?;
        Ok(Self {
            id: row.id,
            publish_record_id: row.publish_record_id,
            position: row.position,
            article_id: row.article_id,
            article_ai_result_id: row.article_ai_result_id,
            frozen_title: row.frozen_title,
            frozen_summary: row.frozen_summary,
            frozen_tags_json: row.frozen_tags_json,
            frozen_score,
            frozen_canonical_link: row.frozen_canonical_link,
            frozen_source_display_name: row.frozen_source_display_name,
            created_at: row.created_at,
        })
    }
}

fn score_from_i32(value: i32) -> Result<Score0To100, String> {
    Score0To100::try_from(i64::from(value)).map_err(|error| error.to_string())
}
