//! feed_entries 共享 SQL 字符串。
//!
//! W11-P3-E-2：const 由 [`super::feed_entry_impl`] 的 sqlite_*/pg_* helper 共享。
//! 分叉的只有：`claim_pending_fetch`（PG 加 `FOR UPDATE SKIP LOCKED`，§6.4 契约）、
//! 按时刻比较 TEXT 时间戳的 SQLite 变体（`_SQLITE_SQL` 后缀，见
//! [`CLAIM_PENDING_FETCH_SQLITE_SQL`] 的说明），其余跨方言完全等价。

pub(super) const INSERT_FEED_ENTRY_SQL: &str = r#"
INSERT INTO feed_entries (
    source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
    summary_raw, published_at, discovered_at, state, dedup_decision
)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'pending_fetch', 'fresh')
ON CONFLICT(source_id, feed_entry_uid) DO NOTHING
RETURNING id
"#;

pub(super) const EXISTS_BY_LINK_HASH_SQL: &str =
    "SELECT CASE WHEN EXISTS(SELECT 1 FROM feed_entries WHERE link_hash = $1) THEN 1 ELSE 0 END";

pub(super) const SELECT_FEED_ENTRY_BY_ID_SQL: &str = r#"
SELECT id, source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
       summary_raw, published_at, discovered_at, state, dedup_decision,
       article_id, lease_owner, lease_expires_at, attempt_count, last_error,
       last_error_kind, created_at, updated_at
FROM feed_entries
WHERE id = $1
"#;

/// SQLite stores `OffsetDateTime` as variable-width RFC3339 TEXT. The leading
/// lexical predicate is a safe one-day coarse bound (all RFC3339 offsets are
/// less than 24h) so the existing `(source_id, discovered_at)` index remains
/// usable; the epoch-second + fractional expressions provide exact instant
/// semantics and deterministic ordering across `Z`, offsets and optional
/// fractional digits.
pub(super) const LIST_RECENT_FEED_ENTRIES_SQLITE_SQL: &str = r#"
WITH recent_candidates AS (
    SELECT fe.id,
           fs.source_key,
           fs.priority AS source_priority,
           fe.title_raw AS title,
           fe.normalized_link AS url,
           fe.published_at,
           fe.discovered_at,
           fe.state,
           CAST(
               strftime(
                   '%s',
                   CASE
                       WHEN instr(fe.discovered_at, '.') = 0 THEN fe.discovered_at
                       ELSE substr(fe.discovered_at, 1, instr(fe.discovered_at, '.') - 1)
                            || CASE
                                   WHEN substr(fe.discovered_at, -1) = 'Z' THEN 'Z'
                                   ELSE substr(fe.discovered_at, -6)
                               END
                   END
               ) AS INTEGER
           ) AS discovered_epoch_second,
           CASE
               WHEN instr(fe.discovered_at, '.') = 0 THEN 0.0
               ELSE CAST('0' || substr(fe.discovered_at, instr(fe.discovered_at, '.')) AS REAL)
           END AS discovered_fraction,
           CASE
               WHEN fe.published_at IS NULL THEN NULL
               ELSE CAST(
                   strftime(
                       '%s',
                       CASE
                           WHEN instr(fe.published_at, '.') = 0 THEN fe.published_at
                           ELSE substr(fe.published_at, 1, instr(fe.published_at, '.') - 1)
                                || CASE
                                       WHEN substr(fe.published_at, -1) = 'Z' THEN 'Z'
                                       ELSE substr(fe.published_at, -6)
                                   END
                       END
                   ) AS INTEGER
               )
           END AS published_epoch_second,
           CASE
               WHEN fe.published_at IS NULL THEN NULL
               WHEN instr(fe.published_at, '.') = 0 THEN 0.0
               ELSE CAST('0' || substr(fe.published_at, instr(fe.published_at, '.')) AS REAL)
           END AS published_fraction
    FROM feed_entries AS fe
    JOIN feed_sources AS fs ON fs.id = fe.source_id
    WHERE fs.category_key = $1
      AND fs.status = 'active'
      AND fe.discovered_at >= $2
      AND fe.state <> 'dedup_skipped'
)
SELECT id,
       source_key,
       source_priority,
       title,
       url,
       published_at,
       discovered_at,
       state
FROM recent_candidates
WHERE (discovered_epoch_second > $3
       OR (discovered_epoch_second = $3 AND discovered_fraction >= $4))
  AND ($5 IS NULL
       OR published_epoch_second > $5
       OR (published_epoch_second = $5 AND published_fraction >= $6))
ORDER BY discovered_epoch_second DESC,
         discovered_fraction DESC,
         source_priority ASC,
         id DESC
LIMIT $7
"#;

pub(super) const LIST_RECENT_FEED_ENTRIES_PG_SQL: &str = r#"
SELECT fe.id,
       fs.source_key,
       fs.priority AS source_priority,
       fe.title_raw AS title,
       fe.normalized_link AS url,
       fe.published_at,
       fe.discovered_at,
       fe.state
FROM feed_entries fe
JOIN feed_sources fs ON fs.id = fe.source_id
WHERE fs.category_key = $1
  AND fs.status = 'active'
  AND fe.discovered_at >= $2
  AND ($3::TIMESTAMPTZ IS NULL OR fe.published_at >= $3)
  AND fe.state <> 'dedup_skipped'
ORDER BY fe.discovered_at DESC, fs.priority ASC, fe.id DESC
LIMIT $4
"#;

/// SQLite claim：子查询无 `FOR UPDATE`（语法不支持，整库写锁兜底）。
///
/// `$9` 是可选分类（`ingest --category`）；只领取 `status='active'` 源的条目
/// （A10，plan/09 §2）。源过滤写成 `source_id IN (子查询)` 而非 JOIN，使 PG 版
/// 的 `FOR UPDATE SKIP LOCKED` 只锁 `feed_entries` 行。
///
/// `$8` 是 claim 时刻向下取整到毫秒：`next_attempt_at` 晚于它的行仍在冷却，
/// 在 `LIMIT` 前被过滤、不占批次名额。`$7` 是调用方要排除的 id（JSON 数组）；
/// extract 传本 run 内未确认终态的已领取 id，使失败行不在同一 run 内被重领。
///
/// SQLite 把时间存成小数位数可变的 RFC3339 TEXT，字典序在同一秒内不等于时刻序，
/// 故冷却比较用 `julianday()`。它把时刻舍入到最近的毫秒；release 写入的截止点
/// 已向上取整到毫秒（UTC），`$8` 已向下取整，两侧都无舍入，比较精确。
///
/// lease 过期同理用 `julianday()`：`$4` 与 `$8` 同值（UTC、向下取整到毫秒），
/// `$2` 写入时转 UTC 并向上取整到毫秒。比较是严格 `<`，而 `julianday()` 的舍入
/// 单调，故即使是本修复前写入的未取整 lease 也只会晚判过期（约 ≤ 1.5 ms），不会提前。
///
/// `julianday()` 对它解析不了的文本返回 NULL（例如 `+15:00` 这类合法 RFC3339
/// 偏移），NULL 会让谓词永远不成立、行永远不被领取。四个时间谓词因此都以
/// `COALESCE(<按时刻>, <按文本>)` 回退到本修复前的文本比较，旧值至少保持旧行为。
pub(super) const CLAIM_PENDING_FETCH_SQLITE_SQL: &str = r#"
UPDATE feed_entries
SET state = 'fetching',
    lease_owner = $1,
    lease_expires_at = $2,
    attempt_count = attempt_count + 1,
    updated_at = $3
WHERE id IN (
    SELECT id FROM feed_entries
    WHERE state = 'pending_fetch'
      AND (lease_expires_at IS NULL
           OR COALESCE(julianday(lease_expires_at) < julianday($4), lease_expires_at < $4))
      AND attempt_count < $5
      AND (next_attempt_at IS NULL
           OR COALESCE(julianday(next_attempt_at) <= julianday($8), next_attempt_at <= $8))
      AND id NOT IN (SELECT value FROM json_each($7))
      AND source_id IN (
          SELECT fs.id FROM feed_sources fs
          WHERE fs.status = 'active' AND ($9 IS NULL OR fs.category_key = $9)
      )
    ORDER BY discovered_at ASC
    LIMIT $6
)
RETURNING id, source_id, normalized_link, link_hash, title_raw,
          discovered_at, attempt_count
"#;

/// PG claim：§6.4 契约——子查询 `FOR UPDATE SKIP LOCKED`，让 ingest 多 worker
/// 并发 claim 同一 pending_fetch 池时各自拿到不同候选；否则会序列化等待
/// row lock，等价单 worker。`$7` / `$8` 语义同 SQLite 版（`$7` 为 BIGINT[]）。
pub(super) const CLAIM_PENDING_FETCH_PG_SQL: &str = r#"
UPDATE feed_entries
SET state = 'fetching',
    lease_owner = $1,
    lease_expires_at = $2,
    attempt_count = attempt_count + 1,
    updated_at = $3
WHERE id IN (
    SELECT id FROM feed_entries
    WHERE state = 'pending_fetch'
      AND (lease_expires_at IS NULL OR lease_expires_at < $4)
      AND attempt_count < $5
      AND (next_attempt_at IS NULL OR next_attempt_at <= $8)
      AND id <> ALL($7::BIGINT[])
      AND source_id IN (
          SELECT fs.id FROM feed_sources fs
          WHERE fs.status = 'active' AND ($9::TEXT IS NULL OR fs.category_key = $9)
      )
    ORDER BY discovered_at ASC
    LIMIT $6
    FOR UPDATE SKIP LOCKED
)
RETURNING id, source_id, normalized_link, link_hash, title_raw,
          discovered_at, attempt_count
"#;

pub(super) const RELEASE_SUCCESS_SQL: &str = r#"
UPDATE feed_entries
SET state = 'persisted', article_id = $1, lease_owner = NULL,
    lease_expires_at = NULL, last_error = NULL, last_error_kind = NULL,
    updated_at = $2
WHERE id = $3 AND lease_owner = $4
"#;

pub(super) const RELEASE_FEED_FAILURE_SQL: &str = r#"
UPDATE feed_entries
SET state = $1, lease_owner = NULL, lease_expires_at = NULL,
    last_error = $2, last_error_kind = $3, updated_at = $4
WHERE id = $5 AND lease_owner = $6
"#;

/// W15 §3 折叠：retryable 失败按预算决定回队 / 转终态，规则收口在 SQL。
/// `RETURNING state` 供调用方判定走向。claim 过滤发生在自增前，故 release
/// 时 `attempt_count >= max` 当且仅当本次是预算内最后一次尝试。
/// `next_attempt_at = $7` 与 lease 释放同一条 owner-guarded UPDATE 原子落盘；
/// 折叠成 `failed` 的行也写入（终态不被 claim 读取，backfill reset 会清空）。
pub(super) const RELEASE_FEED_RETRYABLE_FAILURE_SQL: &str = r#"
UPDATE feed_entries
SET state = CASE WHEN attempt_count >= $1 THEN 'failed' ELSE 'pending_fetch' END,
    lease_owner = NULL, lease_expires_at = NULL,
    last_error = $2, last_error_kind = $3, updated_at = $4,
    next_attempt_at = $7
WHERE id = $5 AND lease_owner = $6
RETURNING state
"#;

/// 设计 §5.5 写明 reclaim 不改 state，但 §5.1 只领取 pending_fetch。
/// 这里按 W4b 指令采用方案 A：过期 fetching/extracting 回到 pending_fetch。
pub(super) const RECLAIM_FEED_ENTRY_LEASES_SQL: &str = r#"
UPDATE feed_entries
SET state = 'pending_fetch',
    lease_owner = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE lease_expires_at IS NOT NULL
  AND lease_expires_at < $2
  AND state IN ('fetching', 'extracting')
"#;

/// SQLite 变体：按时刻比较 lease（`julianday()`，理由见
/// [`CLAIM_PENDING_FETCH_SQLITE_SQL`]）。`$2` 为 UTC、向下取整到毫秒的 now。
pub(super) const RECLAIM_FEED_ENTRY_LEASES_SQLITE_SQL: &str = r#"
UPDATE feed_entries
SET state = 'pending_fetch',
    lease_owner = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE lease_expires_at IS NOT NULL
  AND COALESCE(julianday(lease_expires_at) < julianday($2), lease_expires_at < $2)
  AND state IN ('fetching', 'extracting')
"#;

pub(super) const RELEASE_DEDUP_SKIPPED_SQL: &str = r#"
UPDATE feed_entries
SET state = 'dedup_skipped',
    dedup_decision = $1,
    article_id = $2,
    lease_owner = NULL,
    lease_expires_at = NULL,
    last_error = NULL,
    last_error_kind = NULL,
    updated_at = $3
WHERE id = $4 AND lease_owner = $5
"#;

pub(super) const RELEASE_FALLBACK_PERSISTED_SQL: &str = r#"
UPDATE feed_entries
SET state = 'fallback_persisted',
    article_id = $1,
    lease_owner = NULL,
    lease_expires_at = NULL,
    last_error = NULL,
    last_error_kind = NULL,
    updated_at = $2
WHERE id = $3 AND lease_owner = $4
"#;

/// W15 §4 sweep：预算耗尽且 claim 永远不会再领取的 pending_fetch 行 → 终态。
/// COALESCE 保留行上既有真实错误（retryable release 已写过），仅对从未留过
/// 错误的行落兜底文案。
pub(super) const TERMINALIZE_EXHAUSTED_FEED_SQL: &str = r#"
UPDATE feed_entries
SET state = 'failed',
    last_error = COALESCE(last_error, 'retry budget exhausted'),
    last_error_kind = COALESCE(last_error_kind, 'retry_budget_exhausted'),
    lease_owner = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE state = 'pending_fetch'
  AND attempt_count >= $2
  AND (lease_expires_at IS NULL OR lease_expires_at < $3)
"#;

/// SQLite 变体：按时刻比较 lease（同 [`RECLAIM_FEED_ENTRY_LEASES_SQLITE_SQL`]）。
/// `$3` 为 UTC、向下取整到毫秒的 now。
pub(super) const TERMINALIZE_EXHAUSTED_FEED_SQLITE_SQL: &str = r#"
UPDATE feed_entries
SET state = 'failed',
    last_error = COALESCE(last_error, 'retry budget exhausted'),
    last_error_kind = COALESCE(last_error_kind, 'retry_budget_exhausted'),
    lease_owner = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE state = 'pending_fetch'
  AND attempt_count >= $2
  AND (lease_expires_at IS NULL
       OR COALESCE(julianday(lease_expires_at) < julianday($3), lease_expires_at < $3))
"#;

/// `backfill --target extract` window statements (this one and the reset /
/// recover / discovered-count ones below) take an optional category
/// (DR-S7b): `NULL` = every category, else entries whose source belongs to
/// it (`feed_entries.source_id → feed_sources.category_key`).
pub(super) const COUNT_FEED_ENTRIES_IN_WINDOW_SQL: &str = r#"
SELECT COUNT(*) FROM feed_entries
WHERE ($1 IS NULL OR created_at >= $1)
  AND ($2 IS NULL OR created_at < $2)
  AND ($3::TEXT IS NULL
       OR source_id IN (SELECT fs.id FROM feed_sources fs WHERE fs.category_key = $3))
"#;

// 重置目标必须是 'pending_fetch'：extract 的 claim 只认 'pending_fetch'
// （见 CLAIM_PENDING_FETCH_*），且 INSERT 新条目也直接进 'pending_fetch'。
// 'discovered' 在当前管线中无任何消费者（claim/晋升都不认它），重置到该
// 状态会让条目卡死、永不被重抓——backfill extract 因此曾是空操作。
pub(super) const RESET_FAILED_IN_WINDOW_SQL: &str = r#"
UPDATE feed_entries
SET state = 'pending_fetch',
    attempt_count = 0,
    last_error = NULL,
    last_error_kind = NULL,
    lease_owner = NULL,
    lease_expires_at = NULL,
    next_attempt_at = NULL,
    updated_at = $3
WHERE state = 'failed'
  AND ($1 IS NULL OR created_at >= $1)
  AND ($2 IS NULL OR created_at < $2)
  AND ($4::TEXT IS NULL
       OR source_id IN (SELECT fs.id FROM feed_sources fs WHERE fs.category_key = $4))
"#;

// SQLite stores `created_at` as TEXT: rows get `CURRENT_TIMESTAMP`
// (`YYYY-MM-DD HH:MM:SS`) while sqlx writes RFC3339, so a plain comparison is
// textual (`' ' < 'T'`) and shifts the window by a day. Both sides are mapped to
// UTC whole-second `YYYY-MM-DD HH:MM:SS` text (bounds via
// `super::sqlite_utc_seconds`). PostgreSQL's TIMESTAMPTZ keeps the shared SQL.
pub(super) const COUNT_FEED_ENTRIES_IN_WINDOW_SQLITE_SQL: &str = r#"
SELECT COUNT(*) FROM feed_entries
WHERE ($1 IS NULL OR replace(substr(created_at, 1, 19), 'T', ' ') >= $1)
  AND ($2 IS NULL OR replace(substr(created_at, 1, 19), 'T', ' ') < $2)
  AND ($3 IS NULL
       OR source_id IN (SELECT fs.id FROM feed_sources fs WHERE fs.category_key = $3))
"#;

pub(super) const RESET_FAILED_IN_WINDOW_SQLITE_SQL: &str = r#"
UPDATE feed_entries
SET state = 'pending_fetch',
    attempt_count = 0,
    last_error = NULL,
    last_error_kind = NULL,
    lease_owner = NULL,
    lease_expires_at = NULL,
    next_attempt_at = NULL,
    updated_at = $3
WHERE state = 'failed'
  AND ($1 IS NULL OR replace(substr(created_at, 1, 19), 'T', ' ') >= $1)
  AND ($2 IS NULL OR replace(substr(created_at, 1, 19), 'T', ' ') < $2)
  AND ($4 IS NULL
       OR source_id IN (SELECT fs.id FROM feed_sources fs WHERE fs.category_key = $4))
"#;

// DR-S4: `reset_failed_in_window` up to v0.5.2 reset `failed` rows to
// 'discovered', which nothing consumes, so a database that ran
// `backfill --target extract` on those releases still holds such rows. The
// same backfill moves them to 'pending_fetch' when asked to
// (`--include-legacy-discovered`, `ResetFailedFilter::include_legacy_discovered`),
// and only rows the extract claim may safely take: no article (`article_id`, or an article
// originating in the row), no lease, the canonical row of its link
// (`link_dedup_shadow = FALSE`), and no other row of the same link already
// holding an article, by `article_id` or as an article's origin (DR-S4b:
// v0.10.4 inserted the article before pointing its entry at it, so a crash
// could leave only `articles.origin_feed_entry_id`). Every other
// 'discovered' row is left as it is and counted
// (`COUNT_DISCOVERED_IN_WINDOW_*`).
pub(super) const RECOVER_DISCOVERED_IN_WINDOW_SQL: &str = r#"
UPDATE feed_entries
SET state = 'pending_fetch',
    attempt_count = 0,
    last_error = NULL,
    last_error_kind = NULL,
    lease_owner = NULL,
    lease_expires_at = NULL,
    next_attempt_at = NULL,
    updated_at = $3
WHERE state = 'discovered'
  AND article_id IS NULL
  AND lease_owner IS NULL
  AND link_dedup_shadow = FALSE
  AND NOT EXISTS (SELECT 1 FROM articles a WHERE a.origin_feed_entry_id = feed_entries.id)
  AND NOT EXISTS (
      SELECT 1 FROM feed_entries other
      WHERE other.link_hash = feed_entries.link_hash
        AND other.id <> feed_entries.id
        AND (other.article_id IS NOT NULL
             OR EXISTS (SELECT 1 FROM articles sa WHERE sa.origin_feed_entry_id = other.id))
  )
  AND ($1 IS NULL OR created_at >= $1)
  AND ($2 IS NULL OR created_at < $2)
  AND ($4::TEXT IS NULL
       OR source_id IN (SELECT fs.id FROM feed_sources fs WHERE fs.category_key = $4))
"#;

/// SQLite window variant of [`RECOVER_DISCOVERED_IN_WINDOW_SQL`] (TEXT
/// `created_at`, as [`RESET_FAILED_IN_WINDOW_SQLITE_SQL`]).
pub(super) const RECOVER_DISCOVERED_IN_WINDOW_SQLITE_SQL: &str = r#"
UPDATE feed_entries
SET state = 'pending_fetch',
    attempt_count = 0,
    last_error = NULL,
    last_error_kind = NULL,
    lease_owner = NULL,
    lease_expires_at = NULL,
    next_attempt_at = NULL,
    updated_at = $3
WHERE state = 'discovered'
  AND article_id IS NULL
  AND lease_owner IS NULL
  AND link_dedup_shadow = FALSE
  AND NOT EXISTS (SELECT 1 FROM articles a WHERE a.origin_feed_entry_id = feed_entries.id)
  AND NOT EXISTS (
      SELECT 1 FROM feed_entries other
      WHERE other.link_hash = feed_entries.link_hash
        AND other.id <> feed_entries.id
        AND (other.article_id IS NOT NULL
             OR EXISTS (SELECT 1 FROM articles sa WHERE sa.origin_feed_entry_id = other.id))
  )
  AND ($1 IS NULL OR replace(substr(created_at, 1, 19), 'T', ' ') >= $1)
  AND ($2 IS NULL OR replace(substr(created_at, 1, 19), 'T', ' ') < $2)
  AND ($4 IS NULL
       OR source_id IN (SELECT fs.id FROM feed_sources fs WHERE fs.category_key = $4))
"#;

/// 'discovered' rows left in the window (after the recovery: the guarded-out ones).
pub(super) const COUNT_DISCOVERED_IN_WINDOW_SQL: &str = r#"
SELECT COUNT(*) FROM feed_entries
WHERE state = 'discovered'
  AND ($1 IS NULL OR created_at >= $1)
  AND ($2 IS NULL OR created_at < $2)
  AND ($3::TEXT IS NULL
       OR source_id IN (SELECT fs.id FROM feed_sources fs WHERE fs.category_key = $3))
"#;

pub(super) const COUNT_DISCOVERED_IN_WINDOW_SQLITE_SQL: &str = r#"
SELECT COUNT(*) FROM feed_entries
WHERE state = 'discovered'
  AND ($1 IS NULL OR replace(substr(created_at, 1, 19), 'T', ' ') >= $1)
  AND ($2 IS NULL OR replace(substr(created_at, 1, 19), 'T', ' ') < $2)
  AND ($3 IS NULL
       OR source_id IN (SELECT fs.id FROM feed_sources fs WHERE fs.category_key = $3))
"#;

pub(super) const LIST_FOR_LINK_HASH_REINDEX_SQL: &str = r#"
SELECT id, normalized_link, link_hash
FROM feed_entries
WHERE id > $1
ORDER BY id ASC
LIMIT $2
"#;

pub(super) const LOCK_FEED_ENTRIES_FOR_REINDEX_PG_SQL: &str =
    "LOCK TABLE feed_entries IN SHARE ROW EXCLUSIVE MODE";

pub(super) const ACQUIRE_LINK_HASH_WRITE_LOCK_SQL: &str =
    "UPDATE feed_entries SET id = id WHERE id = $1";

pub(super) const SELECT_LINK_HASH_BY_ID_SQL: &str =
    "SELECT link_hash FROM feed_entries WHERE id = $1";

pub(super) const DEMOTE_LINK_HASH_GROUPS_SQL: &str = r#"
UPDATE feed_entries
SET link_dedup_shadow = TRUE, updated_at = $1
WHERE link_hash IN ($2, $3) AND link_dedup_shadow = FALSE
"#;

pub(super) const UPDATE_LINK_HASH_SQL: &str = r#"
UPDATE feed_entries
SET link_hash = $1, updated_at = $2
WHERE id = $3
"#;

pub(super) const PROMOTE_LINK_HASH_CANONICAL_SQL: &str = r#"
UPDATE feed_entries
SET link_dedup_shadow = FALSE, updated_at = $1
WHERE id = (SELECT MIN(id) FROM feed_entries WHERE link_hash = $2)
"#;

pub(super) const SELECT_LINK_HASH_SHADOW_BY_ID_SQL: &str =
    "SELECT link_dedup_shadow FROM feed_entries WHERE id = $1";
