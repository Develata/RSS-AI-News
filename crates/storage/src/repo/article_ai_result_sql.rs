//! article_ai_results 共享 SQL 字符串。
//!
//! W11-P3-E-3：除两条 claim 路径（PG 加 `FOR UPDATE SKIP LOCKED`，§6.4 契约）
//! 外，所有 const 跨方言完全等价。const 由 [`super::article_ai_result_impl`] 的
//! sqlite_*/pg_* helper 共享。

pub(super) const INSERT_AI_PENDING_SQL: &str = r#"
INSERT INTO article_ai_results (
    article_id, prompt_version, output_schema_version, model_id, input_origin, state
)
VALUES ($1, $2, $3, $4, 'live', 'pending')
ON CONFLICT(article_id, prompt_version, output_schema_version, model_id) DO NOTHING
RETURNING id
"#;

pub(super) const INSERT_BACKFILL_PENDING_SQL: &str = r#"
INSERT INTO article_ai_results (
    article_id, prompt_version, output_schema_version, model_id, input_origin, input_json, input_sha256, state
)
VALUES ($1, $2, $3, $4, 'pinned', $5, $6, 'pending')
ON CONFLICT(article_id, prompt_version, output_schema_version, model_id) DO NOTHING
RETURNING id
"#;

// Even a stripped task/definition may have historical attempts. Never
// send such a row through the live fast path on any claim path.
macro_rules! with_ai_claim_projection {
    ($claim:literal) => {
        concat!(
            $claim,
            r#"
RETURNING id, article_id, prompt_version, output_schema_version, model_id,
    CASE WHEN input_origin='live' AND (
             input_json IS NOT NULL OR input_sha256 IS NOT NULL OR EXISTS (
                 SELECT 1 FROM ai_backfill_definitions d
                 WHERE d.prompt_version=article_ai_results.prompt_version
             ) OR EXISTS (
                 SELECT 1 FROM ai_backfill_attempts h
                 WHERE h.ai_result_id=article_ai_results.id
             )
         ) THEN 'invalid' ELSE input_origin END AS input_origin, attempt_count
"#
        )
    };
}

/// SQLite claim. SQLite stores times as RFC3339 TEXT with a variable-width
/// fraction, so text order is not instant order within a second; the lease
/// predicate compares `julianday()` instants. `$2` is written through
/// `sqlite_stored_deadline` (UTC, rounded up to the ms) and `$5` is
/// `sqlite_instant_cutoff(now)` (rounded down), so the comparison is exact
/// and never early. Text unparseable by `julianday()` (NULL) falls back to the
/// old text comparison via `COALESCE` (same rule as `feed_entries`).
pub(super) const CLAIM_AI_PENDING_SQLITE_SQL: &str = with_ai_claim_projection!(
    r#"
UPDATE article_ai_results
SET state = 'running',
    lease_owner = $1,
    lease_expires_at = $2,
    attempt_count = attempt_count + 1,
    started_at = COALESCE(started_at, $3),
    updated_at = $4
WHERE id IN (
    SELECT aar.id
    FROM article_ai_results aar
    JOIN articles a ON a.id = aar.article_id
    JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
    JOIN feed_sources fs ON fs.id = fe.source_id
    WHERE aar.state = 'pending' AND aar.input_block_reason IS NULL
      AND (aar.lease_expires_at IS NULL
           OR COALESCE(julianday(aar.lease_expires_at) < julianday($5),
                       aar.lease_expires_at < $5))
      AND aar.attempt_count < $6
      AND fs.category_key = $7
    ORDER BY aar.id ASC
    LIMIT $8
)
"#
);

/// PG claim. `FOR UPDATE OF aar`: only the AI rows are locked / skipped. A
/// bare `FOR UPDATE` would lock every joined table, so a source or article
/// row locked by another transaction would hide claimable AI rows and the
/// worker would read the empty batch as an exhausted queue.
pub(super) const CLAIM_AI_PENDING_PG_SQL: &str = with_ai_claim_projection!(
    r#"
UPDATE article_ai_results
SET state = 'running',
    lease_owner = $1,
    lease_expires_at = $2,
    attempt_count = attempt_count + 1,
    started_at = COALESCE(started_at, $3),
    updated_at = $4
WHERE id IN (
    SELECT aar.id
    FROM article_ai_results aar
    JOIN articles a ON a.id = aar.article_id
    JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
    JOIN feed_sources fs ON fs.id = fe.source_id
    WHERE aar.state = 'pending' AND aar.input_block_reason IS NULL
      AND (aar.lease_expires_at IS NULL OR aar.lease_expires_at < $5)
      AND aar.attempt_count < $6
      AND fs.category_key = $7
    ORDER BY aar.id ASC
    LIMIT $8
    FOR UPDATE OF aar SKIP LOCKED
)
"#
);

// ── C9: publish-window ("fresh") share ────────────────────────────────
// "Fresh" = the article would be eligible if publish froze now:
// `published_since <= COALESCE(fe.published_at, fe.discovered_at) <= now`
// (the freeze's bounds, `flows/publish/freeze.rs`; R2-S1: a future-dated
// article is not fresh, today's freeze cannot select it). SQLite compares and
// orders that source time by `julianday()` instant (a text fallback decides
// membership only); the window bounds are `sqlite_window_bounds` (rounded
// inward to whole ms). The
// backlog claim is the exact complement (R2-B1), so the two sides never
// compete for the same task.

// A side is claimed in two steps inside the batch transaction (R2-S2): the
// ordered candidate ids are selected, then each is claimed by id in that
// order — `UPDATE … RETURNING` returns rows in an unspecified order, so a
// single statement would not hand the flow the oldest task first. Binds of
// the selects: `$1` lease cutoff (`now`; SQLite `sqlite_instant_cutoff`),
// `$2` attempt budget, `$3` category, `$4` limit, `$5` / `$6` window bounds.

/// SQLite fresh candidates: pending tasks of in-window articles, oldest
/// source **instant** first (they leave the window first), ties by article
/// id (Incident 2), then task id. Lease, attempt and category predicates are
/// those of [`CLAIM_AI_PENDING_SQLITE_SQL`]. The text fallback only decides
/// membership of values `julianday()` cannot parse; it never orders.
pub(super) const SELECT_FRESH_CLAIM_CANDIDATES_SQLITE_SQL: &str = r#"
SELECT aar.id
FROM article_ai_results aar
JOIN articles a ON a.id = aar.article_id
JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
JOIN feed_sources fs ON fs.id = fe.source_id
WHERE aar.state = 'pending' AND aar.input_block_reason IS NULL
  AND (aar.lease_expires_at IS NULL
       OR COALESCE(julianday(aar.lease_expires_at) < julianday($1),
                   aar.lease_expires_at < $1))
  AND aar.attempt_count < $2
  AND fs.category_key = $3
  AND COALESCE(julianday(COALESCE(fe.published_at, fe.discovered_at)) >= julianday($5),
               COALESCE(fe.published_at, fe.discovered_at) >= $5)
  AND COALESCE(julianday(COALESCE(fe.published_at, fe.discovered_at)) <= julianday($6),
               COALESCE(fe.published_at, fe.discovered_at) <= $6)
ORDER BY julianday(COALESCE(fe.published_at, fe.discovered_at)) ASC, a.id ASC, aar.id ASC
LIMIT $4
"#;

/// PG fresh candidates; `FOR UPDATE OF aar SKIP LOCKED` as in
/// [`CLAIM_AI_PENDING_PG_SQL`] (the locks are held until the batch commits).
pub(super) const SELECT_FRESH_CLAIM_CANDIDATES_PG_SQL: &str = r#"
SELECT aar.id
FROM article_ai_results aar
JOIN articles a ON a.id = aar.article_id
JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
JOIN feed_sources fs ON fs.id = fe.source_id
WHERE aar.state = 'pending' AND aar.input_block_reason IS NULL
  AND (aar.lease_expires_at IS NULL OR aar.lease_expires_at < $1)
  AND aar.attempt_count < $2
  AND fs.category_key = $3
  AND COALESCE(fe.published_at, fe.discovered_at) >= $5
  AND COALESCE(fe.published_at, fe.discovered_at) <= $6
ORDER BY COALESCE(fe.published_at, fe.discovered_at) ASC, a.id ASC, aar.id ASC
LIMIT $4
FOR UPDATE OF aar SKIP LOCKED
"#;

/// SQLite backlog candidates (R2-B1): pending tasks of articles **outside**
/// the window — the complement of the fresh side — by task id.
pub(super) const SELECT_BACKLOG_CLAIM_CANDIDATES_SQLITE_SQL: &str = r#"
SELECT aar.id
FROM article_ai_results aar
JOIN articles a ON a.id = aar.article_id
JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
JOIN feed_sources fs ON fs.id = fe.source_id
WHERE aar.state = 'pending' AND aar.input_block_reason IS NULL
  AND (aar.lease_expires_at IS NULL
       OR COALESCE(julianday(aar.lease_expires_at) < julianday($1),
                   aar.lease_expires_at < $1))
  AND aar.attempt_count < $2
  AND fs.category_key = $3
  AND NOT (COALESCE(julianday(COALESCE(fe.published_at, fe.discovered_at)) >= julianday($5),
                    COALESCE(fe.published_at, fe.discovered_at) >= $5)
           AND COALESCE(julianday(COALESCE(fe.published_at, fe.discovered_at)) <= julianday($6),
                        COALESCE(fe.published_at, fe.discovered_at) <= $6))
ORDER BY aar.id ASC
LIMIT $4
"#;

/// PG backlog candidates; locking as in [`SELECT_FRESH_CLAIM_CANDIDATES_PG_SQL`].
pub(super) const SELECT_BACKLOG_CLAIM_CANDIDATES_PG_SQL: &str = r#"
SELECT aar.id
FROM article_ai_results aar
JOIN articles a ON a.id = aar.article_id
JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
JOIN feed_sources fs ON fs.id = fe.source_id
WHERE aar.state = 'pending' AND aar.input_block_reason IS NULL
  AND (aar.lease_expires_at IS NULL OR aar.lease_expires_at < $1)
  AND aar.attempt_count < $2
  AND fs.category_key = $3
  AND NOT (COALESCE(fe.published_at, fe.discovered_at) >= $5
           AND COALESCE(fe.published_at, fe.discovered_at) <= $6)
ORDER BY aar.id ASC
LIMIT $4
FOR UPDATE OF aar SKIP LOCKED
"#;

/// Claims one selected candidate (both dialects). The batch transaction
/// holds the write lock (SQLite `BEGIN IMMEDIATE`) or the row lock (PG), so
/// the row is still `pending`; the predicate only keeps the statement safe.
pub(super) const CLAIM_AI_BY_ID_SQL: &str = with_ai_claim_projection!(
    r#"
UPDATE article_ai_results
SET state = 'running',
    lease_owner = $1,
    lease_expires_at = $2,
    attempt_count = attempt_count + 1,
    started_at = COALESCE(started_at, $3),
    updated_at = $3
WHERE id = $4 AND state = 'pending' AND input_block_reason IS NULL
"#
);

/// C9 / R2-B1 batch-size-1 alternation state (migration 0009).
pub(super) const SELECT_SHARE_SIDE_SQL: &str =
    "SELECT last_side FROM ai_fresh_share_state WHERE category_key = $1 AND stage = $2";

pub(super) const UPSERT_SHARE_SIDE_SQL: &str = r#"
INSERT INTO ai_fresh_share_state (category_key, stage, last_side, updated_at)
VALUES ($1, $2, $3, $4)
ON CONFLICT (category_key, stage)
DO UPDATE SET last_side = excluded.last_side, updated_at = excluded.updated_at
"#;

pub(super) const RELEASE_AI_SUCCESS_SQL: &str = r#"
UPDATE article_ai_results
SET state = $1, summary = $2, tags_json = $3, importance_score = $4,
    keep_decision = $5, raw_response_artifact_id = $6, tokens_in = $7,
    tokens_out = $8, cost_micro_usd = $9, latency_ms = $10,
    effective_model_id = $11,
    lease_owner = NULL, lease_expires_at = NULL,
    last_error = NULL, last_error_kind = NULL,
    completed_at = $12, updated_at = $13
WHERE id = $14 AND lease_owner = $15
"#;

pub(super) const RELEASE_AI_FAILURE_SQL: &str = r#"
UPDATE article_ai_results
SET state = $1, lease_owner = NULL, lease_expires_at = NULL,
    last_error = $2, last_error_kind = $3, updated_at = $4
WHERE id = $5 AND lease_owner = $6
"#;

/// W15 §3 折叠：retryable 失败时按预算决定回队 / 转终态，规则收口在 SQL，
/// 任何 flow 都不可能造出"耗尽仍回 pending"的卡死行。`RETURNING state`
/// 供调用方判定走向。claim 过滤 `attempt_count < max` 发生在自增前，
/// 故 release 时 `attempt_count >= max` 当且仅当本次是预算内最后一次尝试。
pub(super) const RELEASE_AI_RETRYABLE_FAILURE_SQL: &str = r#"
UPDATE article_ai_results
SET state = CASE WHEN attempt_count >= $1 THEN 'permanent_failed' ELSE 'pending' END,
    lease_owner = NULL, lease_expires_at = NULL,
    last_error = $2, last_error_kind = $3, updated_at = $4
WHERE id = $5 AND lease_owner = $6
RETURNING state
"#;

pub(super) const RECLAIM_AI_LEASES_SQL: &str = r#"
UPDATE article_ai_results
SET state = 'pending',
    lease_owner = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE lease_expires_at IS NOT NULL
  AND lease_expires_at < $2
  AND state = 'running'
"#;

/// SQLite variant: instant comparison (see [`CLAIM_AI_PENDING_SQLITE_SQL`]);
/// `$2` is `sqlite_instant_cutoff(now)`.
pub(super) const RECLAIM_AI_LEASES_SQLITE_SQL: &str = r#"
UPDATE article_ai_results
SET state = 'pending',
    lease_owner = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE lease_expires_at IS NOT NULL
  AND COALESCE(julianday(lease_expires_at) < julianday($2), lease_expires_at < $2)
  AND state = 'running'
"#;

/// W15 §4 sweep：预算耗尽且 claim 永远不会再领取的 pending 行 → 终态。
/// COALESCE 保留行上既有真实错误（retryable release 已写过），仅对从未留过
/// 错误的行落兜底文案。
pub(super) const TERMINALIZE_EXHAUSTED_AI_SQL: &str = r#"
UPDATE article_ai_results
SET state = 'permanent_failed',
    last_error = COALESCE(last_error, 'retry budget exhausted'),
    last_error_kind = COALESCE(last_error_kind, 'retry_budget_exhausted'),
    lease_owner = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE state = 'pending' AND input_block_reason IS NULL
  AND attempt_count >= $2
  AND (lease_expires_at IS NULL OR lease_expires_at < $3)
"#;

/// SQLite variant of [`TERMINALIZE_EXHAUSTED_AI_SQL`]: instant comparison;
/// `$3` is `sqlite_instant_cutoff(now)`.
pub(super) const TERMINALIZE_EXHAUSTED_AI_SQLITE_SQL: &str = r#"
UPDATE article_ai_results
SET state = 'permanent_failed',
    last_error = COALESCE(last_error, 'retry budget exhausted'),
    last_error_kind = COALESCE(last_error_kind, 'retry_budget_exhausted'),
    lease_owner = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE state = 'pending' AND input_block_reason IS NULL
  AND attempt_count >= $2
  AND (lease_expires_at IS NULL
       OR COALESCE(julianday(lease_expires_at) < julianday($3), lease_expires_at < $3))
"#;

pub(super) const ADVANCE_ARTICLE_TO_AI_PENDING_SQL: &str = r#"
UPDATE articles
SET state = 'ai_pending', updated_at = $1
WHERE id = $2 AND state = 'persisted'
"#;

pub(super) const SELECT_ARTICLE_STATE_SQL: &str = "SELECT state FROM articles WHERE id = $1";

/// The existing row of one AI identity (task_gen / backfill conflict branch).
pub(super) const SELECT_AI_IDENTITY_ROW_SQLITE_SQL: &str = r#"
SELECT id, state, keep_decision, importance_score
FROM article_ai_results
WHERE article_id = $1 AND prompt_version = $2 AND output_schema_version = $3 AND model_id = $4
"#;

/// PG: lock the existing row so a concurrent success release (which updates
/// this row first, then reads the article) serialises with the reconcile.
pub(super) const SELECT_AI_IDENTITY_ROW_PG_SQL: &str = r#"
SELECT id, state, keep_decision, importance_score
FROM article_ai_results
WHERE article_id = $1 AND prompt_version = $2 AND output_schema_version = $3 AND model_id = $4
FOR UPDATE
"#;

pub(super) const ADVANCE_PERSISTED_ARTICLE_SQL: &str = r#"
UPDATE articles
SET state = $1, updated_at = $2
WHERE id = $3 AND state = 'persisted'
"#;

/// Success-release article transition (both dialects), DR-S6. The guard is
/// the transition table, so it holds against the row as committed when the
/// UPDATE runs, not as the transaction read it earlier:
///
/// | from                           | `$1` allowed                      |
/// |--------------------------------|-----------------------------------|
/// | `ai_pending`                   | any derived state                 |
/// | `ai_done`, `publish_skipped`   | `ai_done`, `ready_for_publish`    |
///
/// The derived state (`*_compute_article_advance`): a kept result →
/// `ready_for_publish` when its score reaches the threshold, else `ai_done`,
/// also when it has no score (DR-R8-3: selection never picks a NULL score);
/// a filtering result → `publish_skipped` unless another result succeeded.
///
/// So a kept result that completes after the article's filtering result
/// corrects the filter-first `publish_skipped` (plan/08 §5.2: any kept
/// result → at least `ai_done`), and `publish_skipped` is entered only from
/// `ai_pending`: an `ai_done` article always has a succeeded result, so a
/// filtering result that read `ai_pending` before a concurrent kept result
/// committed (PostgreSQL READ COMMITTED re-evaluates this WHERE on the new
/// row) matches nothing instead of overwriting it. `ready_for_publish`,
/// `published` and `retired` never match.
pub(super) const ADVANCE_ARTICLE_FROM_AI_PHASE_SQL: &str = r#"
UPDATE articles
SET state = $1, updated_at = $2
WHERE id = $3
  AND (state = 'ai_pending'
       OR (state IN ('ai_done', 'publish_skipped') AND $1 IN ('ai_done', 'ready_for_publish')))
"#;

pub(super) const OTHER_SUCCEEDED_AI_EXISTS_SQL: &str = r#"
SELECT CASE WHEN EXISTS (
    SELECT 1
    FROM article_ai_results
    WHERE article_id = $1 AND state = 'succeeded' AND id != $2
) THEN 1 ELSE 0 END
"#;

/// R2-S3 reconcile: how many *other* kept (`succeeded`, `keep_decision =
/// 1`) results the article has, and their best score (NULL when none has
/// one). DR-R8-3: a missing score is not counted as 0; a kept result without
/// a score makes the article `ai_done`, never `ready_for_publish`.
pub(super) const BEST_OTHER_KEPT_SCORE_SQL: &str = r#"
SELECT COUNT(*), MAX(importance_score)
FROM article_ai_results
WHERE article_id = $1 AND state = 'succeeded' AND keep_decision = 1 AND id != $2
"#;

// ── DR-S6b: one-time repair of historical `publish_skipped` ───────────
// Before DR-S6 a filtering result that completed first made the article
// `publish_skipped`, and a kept result completing later could not lift it.
// The repair re-derives exactly what the success release now derives
// (plan/08 §5.2): an article of the category (by its origin entry's source),
// created in the window, still `publish_skipped`, with at least one
// `succeeded` kept result (`keep_decision = 1`) becomes `ready_for_publish`
// when the best kept score reaches the category's effective threshold `$4`,
// else `ai_done` (DR-R8-3: a missing score is not a score; kept results
// without one leave `MAX` NULL and the article `ai_done`, as in a release,
// since selection never picks a NULL score). Articles
// without a kept result keep `publish_skipped`; `published`, `retired` and
// every other state never match. Binds: `$1` category, `$2` / `$3` window
// (SQLite: `sqlite_utc_seconds` text), `$4` threshold, `$5` now.

// Start at publish_skipped and check only that article’s origin. Building a
// category-wide IN list twice is expensive even for an empty repair. The same
// scope drives the count and the update. PostgreSQL can plan this as a semi-join.
macro_rules! repair_scope {
    ($window:expr) => {
        concat!(
            r#"
WHERE state = 'publish_skipped'
  AND EXISTS (
      SELECT 1 FROM feed_entries fe
      JOIN feed_sources fs ON fs.id = fe.source_id
      WHERE fe.id = articles.origin_feed_entry_id AND fs.category_key = $1
  )
  AND "#,
            $window
        )
    };
}

macro_rules! repair_skipped {
    ($scope:expr) => {
        concat!(
            r#"
UPDATE articles
SET state = CASE
        WHEN (SELECT MAX(r.importance_score) FROM article_ai_results r
              WHERE r.article_id = articles.id AND r.state = 'succeeded'
                AND r.keep_decision = 1) >= $4
        THEN 'ready_for_publish'
        ELSE 'ai_done'
    END,
    updated_at = $5
"#,
            $scope,
            r#"
  AND EXISTS (SELECT 1 FROM article_ai_results r
              WHERE r.article_id = articles.id AND r.state = 'succeeded' AND r.keep_decision = 1)
RETURNING state = 'ready_for_publish'
"#
        )
    };
}

macro_rules! repair_queries {
    ($count:ident, $update:ident, $window:expr) => {
        pub(super) const $count: &str =
            concat!("SELECT COUNT(*) FROM articles ", repair_scope!($window));
        pub(super) const $update: &str = repair_skipped!(repair_scope!($window));
    };
}

repair_queries!(
    COUNT_PUBLISH_SKIPPED_PG_SQL,
    REPAIR_PUBLISH_SKIPPED_PG_SQL,
    "($2 IS NULL OR created_at >= $2) AND ($3 IS NULL OR created_at < $3)"
);
repair_queries!(
    COUNT_PUBLISH_SKIPPED_SQLITE_SQL,
    REPAIR_PUBLISH_SKIPPED_SQLITE_SQL,
    sqlite_backfill_window!("created_at", "$2", "$3")
);

pub(super) const HELD_SCREENING: &str = "
SELECT EXISTS (SELECT 1 FROM screening_outcomes s
 WHERE s.article_id=$1 AND s.mode='enforce' AND s.verdict='skip'
 AND NOT EXISTS (SELECT 1 FROM article_ai_results WHERE article_id=$1))";
