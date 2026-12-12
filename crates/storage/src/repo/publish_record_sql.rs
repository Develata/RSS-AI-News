//! publish_records 共享 SQL 字符串 + claim 辅助。
//!
//! W11-P3-C-4：所有 const SQL 跨方言完全等价（已用 `$N` 占位符 +
//! ON CONFLICT + RETURNING），仅 `claim_publish` 子查询在 PG 必须加
//! `FOR UPDATE SKIP LOCKED`（§6.4 契约），故按 backend 分裂。

use sqlx::{PgPool, SqlitePool};

use crate::{ClaimRequest, StorageError};

// ── SQLite instant-correct lease comparisons ───────────────────────────
//
// SQLite stores OffsetDateTime as RFC3339 TEXT with a variable-length
// fraction, so a lexicographic `<` is not an instant `<` within one second
// (`'…20.5Z' < '…20Z'`). Lease predicates therefore compare `julianday()`
// values, as feed_entries does (feed_entry_sql.rs, plan/02 §5.3).
// `julianday()` rounds to the nearest millisecond, so the stored deadline is
// written in UTC rounded *up* to a whole millisecond and the compared `now` is
// rounded *down*: both sides are then exact and a lease is never treated as
// expired before its instant. `julianday()` returns NULL for text it cannot
// parse (e.g. some valid offsets such as `+15:00`), so each predicate falls
// back to the previous text comparison via `COALESCE`.
//
// PostgreSQL compares `timestamptz` by instant and needs no change.
pub(super) use super::{sqlite_instant_cutoff as sqlite_lease_cutoff, sqlite_stored_deadline};

use super::publish_record::ClaimedPublishRecord;

pub(super) async fn claim_publish_sqlite(
    pool: &SqlitePool,
    request: &ClaimRequest,
    from: &str,
) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
    sqlx::query_as::<_, ClaimedPublishRecord>(CLAIM_PUBLISH_SQLITE_SQL)
        .bind(&request.owner)
        .bind(sqlite_stored_deadline(request.lease_expires_at))
        .bind(request.now)
        .bind(from)
        .bind(sqlite_lease_cutoff(request.now))
        .bind(i64::from(request.max_attempts))
        .bind(i64::from(request.batch_size))
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)
}

pub(super) async fn claim_publish_pg(
    pool: &PgPool,
    request: &ClaimRequest,
    from: &str,
) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
    sqlx::query_as::<_, ClaimedPublishRecord>(CLAIM_PUBLISH_PG_SQL)
        .bind(&request.owner)
        .bind(request.lease_expires_at)
        .bind(request.now)
        .bind(from)
        .bind(request.now)
        .bind(i64::from(request.max_attempts))
        .bind(i64::from(request.batch_size))
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)
}

pub(super) const SELECT_PUBLISH_RECORD_BY_ID: &str = r#"
SELECT id, idempotency_key, category_key, report_date, target_timezone,
       render_version, selection_policy_version, state, snapshot_frozen_at,
       rendered_at, local_stored_at, remote_published_at, local_path, local_pending_rename,
       remote_target, commit_sha, lease_owner, lease_expires_at, attempt_count,
       last_error, last_error_kind, created_at, updated_at
FROM publish_records
WHERE id = $1
"#;

pub(super) const SELECT_PUBLISH_RECORD_BY_IDEMPOTENCY_KEY: &str = r#"
SELECT id, idempotency_key, category_key, report_date, target_timezone,
       render_version, selection_policy_version, state, snapshot_frozen_at,
       rendered_at, local_stored_at, remote_published_at, local_path, local_pending_rename,
       remote_target, commit_sha, lease_owner, lease_expires_at, attempt_count,
       last_error, last_error_kind, created_at, updated_at
FROM publish_records
WHERE idempotency_key = $1
"#;

pub(super) const CREATE_IF_NEW_SQL: &str = r#"
INSERT INTO publish_records (
    idempotency_key, category_key, report_date, target_timezone,
    render_version, selection_policy_version, remote_target
)
VALUES ($1, $2, $3, $4, $5, $6, $7)
ON CONFLICT(idempotency_key) DO NOTHING
RETURNING id
"#;

/// SQLite claim：子查询无 `FOR UPDATE`（语法不支持，整库写锁兜底）。
/// lease 过期按时刻比较（见上方 julianday 说明）：`$2` 向上、`$5` 向下取整到毫秒。
/// `next_attempt_at`（限流后的最早重试时刻，R1-P-S12）同样按时刻比较，未到不领取。
const CLAIM_PUBLISH_SQLITE_SQL: &str = r#"
UPDATE publish_records
SET lease_owner = $1, lease_expires_at = $2,
    attempt_count = attempt_count + 1,
    stage_attempt_count = stage_attempt_count + 1, updated_at = $3
WHERE id IN (
    SELECT id FROM publish_records
    WHERE state = $4
      AND (lease_expires_at IS NULL
           OR COALESCE(julianday(lease_expires_at) < julianday($5), lease_expires_at < $5))
      AND (next_attempt_at IS NULL
           OR COALESCE(julianday(next_attempt_at) <= julianday($5), next_attempt_at <= $5))
      AND stage_attempt_count < $6
    ORDER BY id ASC
    LIMIT $7
)
RETURNING id, idempotency_key, category_key, report_date, target_timezone,
          render_version, selection_policy_version, state, remote_target,
          attempt_count, rendered_at, last_error_kind,
          unverified_write_path, unverified_write_blob_shas
"#;

/// PG claim：§6.4 契约——子查询 `FOR UPDATE SKIP LOCKED`，让 publish flow
/// 多 worker 并发 claim 同状态的多个 publish_records 时各自拿到不同候选；
/// 否则会序列化等待 row lock，等价单 worker。
const CLAIM_PUBLISH_PG_SQL: &str = r#"
UPDATE publish_records
SET lease_owner = $1, lease_expires_at = $2,
    attempt_count = attempt_count + 1,
    stage_attempt_count = stage_attempt_count + 1, updated_at = $3
WHERE id IN (
    SELECT id FROM publish_records
    WHERE state = $4
      AND (lease_expires_at IS NULL OR lease_expires_at < $5)
      AND (next_attempt_at IS NULL OR next_attempt_at <= $5)
      AND stage_attempt_count < $6
    ORDER BY id ASC
    LIMIT $7
    FOR UPDATE SKIP LOCKED
)
RETURNING id, idempotency_key, category_key, report_date, target_timezone,
          render_version, selection_policy_version, state, remote_target,
          attempt_count, rendered_at, last_error_kind,
          unverified_write_path, unverified_write_blob_shas
"#;

/// Pending claim limited to one category (R1-P-S15): the freeze selects
/// candidates for the caller's category, so it must not claim another
/// category's record. Same filters as [`CLAIM_PUBLISH_SQLITE_SQL`] (`$4` is
/// always `'pending'`), plus `category_key = $8`.
const CLAIM_PENDING_IN_CATEGORY_SQLITE_SQL: &str = r#"
UPDATE publish_records
SET lease_owner = $1, lease_expires_at = $2,
    attempt_count = attempt_count + 1,
    stage_attempt_count = stage_attempt_count + 1, updated_at = $3
WHERE id IN (
    SELECT id FROM publish_records
    WHERE state = $4
      AND category_key = $8
      AND (lease_expires_at IS NULL
           OR COALESCE(julianday(lease_expires_at) < julianday($5), lease_expires_at < $5))
      AND (next_attempt_at IS NULL
           OR COALESCE(julianday(next_attempt_at) <= julianday($5), next_attempt_at <= $5))
      AND stage_attempt_count < $6
    ORDER BY id ASC
    LIMIT $7
)
RETURNING id, idempotency_key, category_key, report_date, target_timezone,
          render_version, selection_policy_version, state, remote_target,
          attempt_count, rendered_at, last_error_kind,
          unverified_write_path, unverified_write_blob_shas
"#;

/// PG variant of [`CLAIM_PENDING_IN_CATEGORY_SQLITE_SQL`].
const CLAIM_PENDING_IN_CATEGORY_PG_SQL: &str = r#"
UPDATE publish_records
SET lease_owner = $1, lease_expires_at = $2,
    attempt_count = attempt_count + 1,
    stage_attempt_count = stage_attempt_count + 1, updated_at = $3
WHERE id IN (
    SELECT id FROM publish_records
    WHERE state = $4
      AND category_key = $8
      AND (lease_expires_at IS NULL OR lease_expires_at < $5)
      AND (next_attempt_at IS NULL OR next_attempt_at <= $5)
      AND stage_attempt_count < $6
    ORDER BY id ASC
    LIMIT $7
    FOR UPDATE SKIP LOCKED
)
RETURNING id, idempotency_key, category_key, report_date, target_timezone,
          render_version, selection_policy_version, state, remote_target,
          attempt_count, rendered_at, last_error_kind,
          unverified_write_path, unverified_write_blob_shas
"#;

pub(super) async fn claim_pending_in_category_sqlite(
    pool: &SqlitePool,
    request: &ClaimRequest,
    category_key: &str,
) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
    sqlx::query_as::<_, ClaimedPublishRecord>(CLAIM_PENDING_IN_CATEGORY_SQLITE_SQL)
        .bind(&request.owner)
        .bind(sqlite_stored_deadline(request.lease_expires_at))
        .bind(request.now)
        .bind("pending")
        .bind(sqlite_lease_cutoff(request.now))
        .bind(i64::from(request.max_attempts))
        .bind(i64::from(request.batch_size))
        .bind(category_key)
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)
}

pub(super) async fn claim_pending_in_category_pg(
    pool: &PgPool,
    request: &ClaimRequest,
    category_key: &str,
) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
    sqlx::query_as::<_, ClaimedPublishRecord>(CLAIM_PENDING_IN_CATEGORY_PG_SQL)
        .bind(&request.owner)
        .bind(request.lease_expires_at)
        .bind(request.now)
        .bind("pending")
        .bind(request.now)
        .bind(i64::from(request.max_attempts))
        .bind(i64::from(request.batch_size))
        .bind(category_key)
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)
}

pub(super) const ADVANCE_SNAPSHOT_SQL: &str = "UPDATE publish_records SET state = $1, snapshot_frozen_at = $2, local_path = COALESCE($3, local_path), remote_target = COALESCE($4, remote_target), commit_sha = COALESCE($5, commit_sha), lease_owner = NULL, lease_expires_at = NULL, stage_attempt_count = 0, next_attempt_at = NULL, unverified_write_path = NULL, unverified_write_blob_shas = NULL, unverified_write_authorized_at = NULL, last_error = NULL, last_error_kind = NULL, updated_at = $6 WHERE id = $7 AND lease_owner = $8 AND state = $9";
macro_rules! advance_rendered_sql {
    () => {
        "UPDATE publish_records SET state = $1, rendered_at = $2, local_path = COALESCE($3, local_path), remote_target = COALESCE($4, remote_target), commit_sha = COALESCE($5, commit_sha), lease_owner = NULL, lease_expires_at = NULL, stage_attempt_count = 0, next_attempt_at = NULL, unverified_write_path = NULL, unverified_write_blob_shas = NULL, unverified_write_authorized_at = NULL, last_error = NULL, last_error_kind = NULL, updated_at = $6 WHERE id = $7 AND lease_owner = $8 AND state = $9"
    };
}
pub(super) const ADVANCE_RENDERED_SQL: &str = advance_rendered_sql!();
/// Legacy callers can advance a record without sealed bytes only when it
/// predates the frozen-input contract.
pub(super) const LEGACY_ADVANCE_RENDERED_SQL: &str = concat!(
    advance_rendered_sql!(),
    " AND NOT EXISTS (SELECT 1 FROM publish_render_artifacts WHERE publish_record_id = $7)"
);

pub(super) const ADVANCE_LOCAL_SQL: &str = "UPDATE publish_records SET state = $1, local_stored_at = $2, local_path = COALESCE($3, local_path), remote_target = COALESCE($4, remote_target), commit_sha = COALESCE($5, commit_sha), lease_owner = NULL, lease_expires_at = NULL, stage_attempt_count = 0, next_attempt_at = NULL, unverified_write_path = NULL, unverified_write_blob_shas = NULL, unverified_write_authorized_at = NULL, last_error = NULL, last_error_kind = NULL, updated_at = $6 WHERE id = $7 AND lease_owner = $8 AND state = $9";
pub(super) const ADVANCE_REMOTE_SQL: &str = "UPDATE publish_records SET state = $1, remote_published_at = $2, local_path = COALESCE($3, local_path), remote_target = COALESCE($4, remote_target), commit_sha = COALESCE($5, commit_sha), lease_owner = NULL, lease_expires_at = NULL, stage_attempt_count = 0, next_attempt_at = NULL, unverified_write_path = NULL, unverified_write_blob_shas = NULL, unverified_write_authorized_at = NULL, last_error = NULL, last_error_kind = NULL, updated_at = $6 WHERE id = $7 AND lease_owner = $8 AND state = $9";
// ── R6: the candidate set and the final-kind rule ──────────────────────
//
// `unverified_write_blob_shas` holds distinct git blob ids separated by
// commas (no id contains one; `authorize_remote_write` refuses such an id).
// A release applies an `UnverifiedWriteUpdate` to it, bound as two
// parameters: `clear` (bool) empties the set; otherwise `remove` (text, NULL
// = keep) removes that one id. In an UPDATE every right-hand side reads the
// old row, so the kind and the path repeat the new-set expression instead of
// reading the column. An empty set is stored as NULL. Final-kind rule: while
// the new set is not empty the mark kind is persisted instead of the
// caller's, and once it is empty the path is cleared.

/// The candidate set after the update bound as `$clear` / `$remove`.
macro_rules! new_candidates {
    ($clear:literal, $remove:literal) => {
        concat!(
            "NULLIF(CASE WHEN ",
            $clear,
            " THEN NULL WHEN ",
            $remove,
            " IS NULL THEN unverified_write_blob_shas ELSE ltrim(rtrim(replace(',' || unverified_write_blob_shas || ',', ',' || ",
            $remove,
            " || ',', ','), ','), ',') END, '')"
        )
    };
}

/// The `SET` items of a release that applies the update bound as
/// `$clear` / `$remove`, with `$kind` the caller's kind.
macro_rules! release_candidates {
    ($kind:literal, $clear:literal, $remove:literal) => {
        concat!(
            "last_error_kind = CASE WHEN ",
            new_candidates!($clear, $remove),
            " IS NULL THEN ",
            $kind,
            " ELSE 'remote_write_unverified' END, unverified_write_path = CASE WHEN ",
            new_candidates!($clear, $remove),
            " IS NULL THEN NULL ELSE unverified_write_path END, unverified_write_authorized_at = CASE WHEN ",
            new_candidates!($clear, $remove),
            " IS NULL THEN NULL ELSE unverified_write_authorized_at END, unverified_write_blob_shas = ",
            new_candidates!($clear, $remove)
        )
    };
}

/// W15 §3 折叠：retryable 失败按预算决定维持原阶段态（清 lease 后等下轮
/// claim）/ 转终态 `failed`，规则收口在 SQL。`RETURNING state` 供调用方判定
/// 走向。预算按阶段计（`stage_attempt_count`，ADR 0012）：claim 自增、阶段推进清零。
/// `$7` = 最早重试时刻（限流时为 Retry-After / reset，否则 NULL；R1-P-S12），claim 在此之前不领取。
/// R6: `$8` / `$9` = the candidate-set update (`clear` / `remove`); `$3` is
/// persisted only if the set ends empty (final-kind rule).
pub(super) const RELEASE_PUBLISH_RETRYABLE_FAILURE_SQL: &str = concat!(
    "UPDATE publish_records SET state = CASE WHEN stage_attempt_count >= $1 THEN 'failed' ELSE state END, ",
    "lease_owner = NULL, lease_expires_at = NULL, last_error = $2, updated_at = $4, next_attempt_at = $7, ",
    release_candidates!("$3", "$8", "$9"),
    " WHERE id = $5 AND lease_owner = $6 RETURNING state"
);
/// `failed` with the candidate-set update `$6` / `$7` (`clear` / `remove`);
/// a set left non-empty persists the mark instead of `$2` (failed-unknown).
pub(super) const RELEASE_PERMANENT_FAILURE_SQL: &str = concat!(
    "UPDATE publish_records SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL, ",
    "last_error = $1, updated_at = $3, ",
    release_candidates!("$2", "$6", "$7"),
    " WHERE id = $4 AND lease_owner = $5"
);
/// Freeze found no candidates: return the record to claimable `pending`
/// instead of `failed`, and refund the attempt counted by the claim — an empty
/// snapshot is not a publish attempt, so repeated empty runs must not exhaust
/// the retry budget. Guarded by owner + state like every release.
pub(super) const RELEASE_EMPTY_SNAPSHOT_SQL: &str = "UPDATE publish_records SET lease_owner = NULL, lease_expires_at = NULL, attempt_count = CASE WHEN attempt_count > 0 THEN attempt_count - 1 ELSE 0 END, stage_attempt_count = CASE WHEN stage_attempt_count > 0 THEN stage_attempt_count - 1 ELSE 0 END, last_error = 'no publish candidates', last_error_kind = 'snapshot_empty', updated_at = $1 WHERE id = $2 AND lease_owner = $3 AND state = 'pending'";
/// Freeze lost an article to another snapshot (or the article changed
/// state) after selection. The record goes back to claimable `pending` with
/// its lease released, and the claim is refunded on both counters: losing a
/// race is not a publish attempt, so it must not exhaust the stage budget.
/// The next run re-selects without the contested article.
pub(super) const RELEASE_FREEZE_CONFLICT_SQL: &str = "UPDATE publish_records SET lease_owner = NULL, lease_expires_at = NULL, attempt_count = CASE WHEN attempt_count > 0 THEN attempt_count - 1 ELSE 0 END, stage_attempt_count = CASE WHEN stage_attempt_count > 0 THEN stage_attempt_count - 1 ELSE 0 END, last_error = $1, last_error_kind = $2, updated_at = $3 WHERE id = $4 AND lease_owner = $5 AND state = 'pending'";
/// A claimed record whose snapshot shares an article with a winning snapshot
/// (P-B1): release the lease in the current stage, refund the claim on both
/// counters (no write happened, so it is not an attempt) and record why. The
/// state is kept so the record can continue if the winner later fails. The
/// candidate set is kept, so a non-empty one keeps the mark (final-kind rule).
pub(super) const RELEASE_OWNERSHIP_CONFLICT_SQL: &str = "UPDATE publish_records SET lease_owner = NULL, lease_expires_at = NULL, attempt_count = CASE WHEN attempt_count > 0 THEN attempt_count - 1 ELSE 0 END, stage_attempt_count = CASE WHEN stage_attempt_count > 0 THEN stage_attempt_count - 1 ELSE 0 END, last_error = $1, last_error_kind = CASE WHEN unverified_write_blob_shas IS NULL THEN $2 ELSE 'remote_write_unverified' END, updated_at = $3 WHERE id = $4 AND lease_owner = $5 AND state = $6";
/// A remote attempt whose cost is not charged to the stage (R3F-B2, R3F-S12):
/// a write whose outcome is unknown and whose read-only HEAD verification did
/// not complete, or a rate-limited attempt that persists GitHub's deadline.
/// Like [`RELEASE_OWNERSHIP_CONFLICT_SQL`] it keeps the state (the record keeps
/// owning its snapshot's articles), clears the lease and refunds the claim on
/// both counters; in addition `$7` = the earliest next claim
/// (`next_attempt_at`, NULL = no wait) and `$8` / `$9` = the candidate-set
/// update (`clear` / `remove`, final-kind rule on `$2`).
pub(super) const RELEASE_DEFERRED_RETRY_SQL: &str = concat!(
    "UPDATE publish_records SET lease_owner = NULL, lease_expires_at = NULL, ",
    "attempt_count = CASE WHEN attempt_count > 0 THEN attempt_count - 1 ELSE 0 END, ",
    "stage_attempt_count = CASE WHEN stage_attempt_count > 0 THEN stage_attempt_count - 1 ELSE 0 END, ",
    "last_error = $1, updated_at = $3, next_attempt_at = $7, ",
    release_candidates!("$2", "$8", "$9"),
    " WHERE id = $4 AND lease_owner = $5 AND state = $6"
);
/// R6, first statement of a send authorisation: touch every member still
/// held by `owner` in `stored_local` (the caller appends `id IN (...)` and
/// compares the affected rows with the member count). On SQLite this write
/// takes the database write lock before any read of the transaction; on
/// PostgreSQL it locks the member rows.
pub(super) const AUTHORIZE_OWNED_RECORDS_PREFIX_SQL: &str =
    "UPDATE publish_records SET updated_at = ";
/// R6: the candidate set of one member, read inside the authorisation (the
/// member row is write-locked by then).
pub(super) const SELECT_CANDIDATES_SQL: &str =
    "SELECT unverified_write_path, unverified_write_blob_shas FROM publish_records WHERE id = $1";
/// R6 / R5-3: records an authorised send — the mark, the pending note
/// (`$1`), the path (`$2`), the new candidate set (`$3`) — keeping the lease
/// and both counters, so a crash between the send and its outcome leaves a
/// record the next claim recovers at that path. `$4` = now; R8 D1: the
/// authorisation time is set only when the set was empty (the right-hand
/// side reads the old row), so it stays the first authorisation of the
/// current set, the lower bound of the settle's history read. Owner- and
/// state-guarded.
pub(super) const RECORD_AUTHORIZED_WRITE_SQL: &str = "UPDATE publish_records SET last_error = $1, last_error_kind = 'remote_write_unverified', unverified_write_path = $2, unverified_write_blob_shas = $3, unverified_write_authorized_at = CASE WHEN unverified_write_blob_shas IS NULL THEN $4 ELSE COALESCE(unverified_write_authorized_at, $4) END, updated_at = $4 WHERE id = $5 AND lease_owner = $6 AND state = 'stored_local'";
/// R5-5 / R5-8 / R6: another record that holds remote destination `$3`:
/// one whose write there is unsettled (`stored_local` or failed-unknown,
/// marked, recorded at `$3`, initialised for target `$4`), of any category
/// (R8 P1: a same-category `--force` record must not overwrite a write
/// whose landing is unknown), or one of another category (`$2`) published
/// there (`published_remote`, receipt `$5`; a same-category republish
/// replaces its own report). An exact recovery ($6) also yields to a later
/// same-category publication at this destination. Compared with
/// ASCII letters folded to lower case (the caller passes `$3`, `$4`, `$5`
/// folded the same way): GitHub owner and repository names are
/// case-insensitive; folding the branch and path as well errs toward
/// holding, like the caseless collision rule of validate-config. SQLite's
/// built-in `lower()` folds ASCII only; the PostgreSQL variant uses
/// `translate` for the same result on non-ASCII text. A marked row without
/// a recorded path holds nothing: migration 0011 made every such row
/// failed-unknown (legacy), and the operator resolves it with
/// `publish-audit --found` / `--absent`; the settle never decides one.
pub(super) const FIND_REMOTE_DESTINATION_HOLDER_SQLITE_SQL: &str = r#"
SELECT id FROM publish_records
WHERE id <> $1
  AND ((state IN ('stored_local', 'failed') AND last_error_kind = 'remote_write_unverified'
        AND lower(remote_target) = $4 AND lower(unverified_write_path) = $3)
    OR (state = 'published_remote' AND (category_key <> $2 OR ($6 AND id > $1)) AND lower(remote_target) = $5))
ORDER BY id ASC
LIMIT 1
"#;
/// PostgreSQL variant of [`FIND_REMOTE_DESTINATION_HOLDER_SQLITE_SQL`].
pub(super) const FIND_REMOTE_DESTINATION_HOLDER_PG_SQL: &str = r#"
SELECT id FROM publish_records
WHERE id <> $1
  AND ((state IN ('stored_local', 'failed') AND last_error_kind = 'remote_write_unverified'
        AND translate(remote_target, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') = $4
        AND translate(unverified_write_path, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') = $3)
    OR (state = 'published_remote' AND (category_key <> $2 OR ($6 AND id > $1))
        AND translate(remote_target, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') = $5))
ORDER BY id ASC
LIMIT 1
"#;
/// R5-7 (PostgreSQL): serialises the authorisation of one destination
/// (`$1` = its folded key) for the rest of the transaction.
pub(super) const LOCK_REMOTE_DESTINATION_PG_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";
/// PostgreSQL: a new snapshot per statement, so the holder check after the
/// destination lock sees what the previous holder committed.
pub(super) const SET_READ_COMMITTED_PG_SQL: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";
/// R8 P7 (PostgreSQL): a transaction that clears an external write (the
/// send authorisation) or commits a local file's record before the file is
/// renamed into place waits for its WAL flush, whatever the server, role or
/// session default of `synchronous_commit` (`off` would let a server crash
/// lose a commit already acknowledged). Transaction-scoped.
pub(super) const SET_SYNCHRONOUS_COMMIT_PG_SQL: &str = "SET LOCAL synchronous_commit = on";

/// B2: another category's record that stored its report at local path
/// `$1` (`$2` = this record's category), in any state.
pub(super) const FIND_LOCAL_PATH_HOLDER_SQL: &str = "SELECT id, category_key FROM publish_records WHERE local_path = $1 AND (category_key <> $2 OR ($4 AND id > $3)) ORDER BY id ASC LIMIT 1";
/// R7 N3 / R8 D2 (PostgreSQL): serialises the local stores of one path
/// (`$1` = the path) for the rest of the transaction.
pub(super) const LOCK_LOCAL_PATH_PG_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('local:' || $1, 0))";
/// R8 D2: the local store's advance, `rendered` → `$1` (`published_local`
/// or `stored_local`), with the local path `$3`, the receipt `$4` / `$5`
/// and the temp file `$9` still to be renamed to `$3` (NULL = the file is
/// already in place); `$2` = `$6` = now, guarded by owner `$8` and
/// `rendered` (`$7` = id).
pub(super) const COMMIT_LOCAL_STORE_SQL: &str = "UPDATE publish_records SET state = $1, local_stored_at = $2, local_path = $3, remote_target = COALESCE($4, remote_target), commit_sha = COALESCE($5, commit_sha), local_pending_rename = $9, lease_owner = NULL, lease_expires_at = NULL, stage_attempt_count = 0, next_attempt_at = NULL, unverified_write_path = NULL, unverified_write_blob_shas = NULL, unverified_write_authorized_at = NULL, last_error = NULL, last_error_kind = NULL, updated_at = $6 WHERE id = $7 AND lease_owner = $8 AND state = 'rendered'";
/// R9 Q7 / R10-1: the latest local store of path `$1` other than record
/// `$2`, as SQLite itself compares it: `julianday` keeps whole milliseconds
/// (the sub-millisecond digits are rounded and the fraction is capped at
/// .999), here as integer julian-day milliseconds (NULL = none). A new
/// commit of the path is stored after it in that quantisation.
pub(super) const LATEST_LOCAL_STORE_SQLITE_SQL: &str = "SELECT MAX(CAST(round(julianday(local_stored_at) * 86400000.0) AS INTEGER)) FROM publish_records WHERE local_path = $1 AND id <> $2 AND local_stored_at IS NOT NULL";
/// PostgreSQL variant of [`LATEST_LOCAL_STORE_SQLITE_SQL`]: the stored
/// time itself (`timestamptz` keeps microseconds).
pub(super) const LATEST_LOCAL_STORE_PG_SQL: &str = "SELECT local_stored_at FROM publish_records WHERE local_path = $1 AND id <> $2 AND local_stored_at IS NOT NULL ORDER BY local_stored_at DESC, id DESC LIMIT 1";
/// R9 Q7 / R10-1: record `$2`'s commit time becomes `$1` (assigned in its
/// commit transaction, after the path's other stores).
pub(super) const SET_LOCAL_STORED_AT_SQL: &str =
    "UPDATE publish_records SET local_stored_at = $1 WHERE id = $2";
/// R9 Q8: how many local stores committed at or before `$1` still wait for
/// their rename. R12-2: a NULL commit time is never due (only a manual edit
/// leaves one; the inventory lists such a record as `failed`).
pub(super) const COUNT_PENDING_RENAMES_SQLITE_SQL: &str = "SELECT COUNT(*) FROM publish_records WHERE local_pending_rename IS NOT NULL AND local_path IS NOT NULL AND local_stored_at IS NOT NULL AND julianday(local_stored_at) <= julianday($1)";
/// PostgreSQL variant of [`COUNT_PENDING_RENAMES_SQLITE_SQL`].
pub(super) const COUNT_PENDING_RENAMES_PG_SQL: &str = "SELECT COUNT(*) FROM publish_records WHERE local_pending_rename IS NOT NULL AND local_path IS NOT NULL AND local_stored_at IS NOT NULL AND local_stored_at <= $1";
/// R11-4: every record with a pending rename, no other filter (a NULL
/// `local_path`, a NULL or unparseable `local_stored_at` and any commit
/// time included), lowest ids first. SQLite: `julianday` decides whether
/// the stored time is readable.
pub(super) const LIST_ALL_PENDING_RENAMES_SQLITE_SQL: &str = "SELECT id, local_path, local_pending_rename, (local_stored_at IS NOT NULL AND julianday(local_stored_at) IS NOT NULL) AS stored_at_valid FROM publish_records WHERE local_pending_rename IS NOT NULL ORDER BY id ASC";
/// PostgreSQL variant of [`LIST_ALL_PENDING_RENAMES_SQLITE_SQL`] (a
/// `timestamptz` is readable whenever it is set).
pub(super) const LIST_ALL_PENDING_RENAMES_PG_SQL: &str = "SELECT id, local_path, local_pending_rename, (local_stored_at IS NOT NULL) AS stored_at_valid FROM publish_records WHERE local_pending_rename IS NOT NULL ORDER BY id ASC";
/// R8 D2: the temp file `$2` of record `$1` was renamed into place (or is
/// gone): the pending rename is done.
pub(super) const CLEAR_PENDING_RENAME_SQL: &str = "UPDATE publish_records SET local_pending_rename = NULL WHERE id = $1 AND local_pending_rename = $2";
/// R8 D2: records whose local store committed at or before `$1` and whose
/// temp file was not renamed yet, oldest first, at most `$2`; `superseded`
/// = a later local store recorded the same path (its file must not be
/// overwritten with this older report). SQLite compares times by instant.
/// R12-2: a NULL commit time is never due (its order against the path's
/// other stores is unknown; the inventory lists it as `failed`).
macro_rules! later_local_store {
    ($new_time:literal, $record_time:literal) => {
        concat!("EXISTS (SELECT 1 FROM publish_records newer WHERE newer.id <> p.id AND newer.local_path = p.local_path AND newer.local_stored_at IS NOT NULL AND (", $new_time, " > ", $record_time, " OR (", $new_time, " = ", $record_time, " AND newer.id > p.id)))")
    };
}
macro_rules! pending_local_order {
    (sqlite) => {
        later_local_store!(
            "julianday(newer.local_stored_at)",
            "julianday(p.local_stored_at)"
        )
    };
    (pg) => {
        later_local_store!("newer.local_stored_at", "p.local_stored_at")
    };
}

pub(super) const LIST_PENDING_RENAMES_SQLITE_SQL: &str = concat!(
    "SELECT p.id, p.category_key, p.local_path, p.local_pending_rename, ",
    pending_local_order!(sqlite),
    " AS superseded FROM publish_records p WHERE p.local_pending_rename IS NOT NULL AND p.local_path IS NOT NULL AND p.local_stored_at IS NOT NULL AND julianday(p.local_stored_at) <= julianday($1) ORDER BY julianday(p.local_stored_at) ASC, p.id ASC LIMIT $2"
);
pub(super) const LIST_PENDING_RENAMES_PG_SQL: &str = concat!(
    "SELECT p.id, p.category_key, p.local_path, p.local_pending_rename, ",
    pending_local_order!(pg),
    " AS superseded FROM publish_records p WHERE p.local_pending_rename IS NOT NULL AND p.local_path IS NOT NULL AND p.local_stored_at IS NOT NULL AND p.local_stored_at <= $1 ORDER BY p.local_stored_at ASC, p.id ASC LIMIT $2"
);

pub(super) const LOCAL_INSTALL_SQLITE_SQL: &str = concat!(
    "SELECT julianday(p.local_stored_at) IS NOT NULL, ",
    pending_local_order!(sqlite),
    " FROM publish_records p WHERE p.id = $1 AND p.local_pending_rename = $2 AND p.local_path = $3"
);
pub(super) const LOCAL_INSTALL_PG_SQL: &str = concat!(
    "SELECT p.local_stored_at IS NOT NULL, ",
    pending_local_order!(pg),
    " FROM publish_records p WHERE p.id = $1 AND p.local_pending_rename = $2 AND p.local_path = $3 FOR UPDATE OF p"
);

// ── B1 settle ──────────────────────────────────────────────────────────

/// Columns of a settle candidate (the claim projection plus the time of the
/// latest authorisation).
macro_rules! settle_candidate_columns {
    () => {
        "id, idempotency_key, category_key, report_date, target_timezone, render_version, selection_policy_version, state, remote_target, attempt_count, rendered_at, last_error_kind, unverified_write_path, unverified_write_blob_shas, unverified_write_authorized_at"
    };
}

/// No live lease at `$now` (SQLite: by instant, as the lease predicates do).
macro_rules! no_live_lease_sqlite {
    ($now:literal) => {
        concat!(
            "(lease_expires_at IS NULL OR COALESCE(julianday(lease_expires_at) < julianday(",
            $now,
            "), lease_expires_at < ",
            $now,
            "))"
        )
    };
}
/// PostgreSQL variant of `no_live_lease_sqlite!`.
macro_rules! no_live_lease_pg {
    ($now:literal) => {
        concat!(
            "(lease_expires_at IS NULL OR lease_expires_at < ",
            $now,
            ")"
        )
    };
}
/// A record whose report may have reached the destination and that no
/// worker is about to decide (R8 P4): marked, and `failed` (failed-unknown)
/// or still `stored_local` with no live lease (an attempt that died, or a
/// `--force` record no claim will pick again). `$lease` = the dialect's
/// no-live-lease predicate.
macro_rules! unsettled_write {
    ($lease:expr) => {
        concat!(
            "last_error_kind = 'remote_write_unverified' AND (state = 'failed' OR (state = 'stored_local' AND ",
            $lease,
            "))"
        )
    };
}

/// R7 N4: unsettled writes (`unsettled_write!`, `$5` = now) of category
/// `$1` whose snapshot holds an article this run's selection window could
/// pick: entry time `COALESCE(published_at, discovered_at)` between `$2`
/// and `$3`, the comparison the selection makes. Not the report date:
/// `publish --date` may freeze today's articles into an old date.
macro_rules! settle_scope {
    ($lease:expr) => {
        concat!(
            unsettled_write!($lease),
            " AND category_key = $1 \
         AND EXISTS (SELECT 1 FROM publish_items scoped \
         JOIN articles scoped_article ON scoped_article.id = scoped.article_id \
         JOIN publish_entries scoped_entry ON scoped_entry.id = scoped_article.origin_feed_entry_id \
         WHERE scoped.publish_record_id = publish_records.id \
         AND scoped_entry.source_time BETWEEN $2 AND $3)"
        )
    };
}

/// In-scope records of `$1` initialised for `$4` that hold a recorded write
/// (path and candidates) and are not waiting out a rate limit (`$5` = now),
/// least recently touched first, at most `$6`. SQLite compares times by
/// instant (`julianday`), as the lease predicates do.
pub(super) const LIST_SETTLE_CANDIDATES_SQLITE_SQL: &str = concat!(
    publish_entries!(sqlite),
    "SELECT ",
    settle_candidate_columns!(),
    " FROM publish_records WHERE ",
    settle_scope!(no_live_lease_sqlite!("$5")),
    " AND remote_target = $4 AND unverified_write_path IS NOT NULL ",
    "AND (next_attempt_at IS NULL OR COALESCE(julianday(next_attempt_at) <= julianday($5), next_attempt_at <= $5)) ",
    "ORDER BY julianday(updated_at) ASC, updated_at ASC, id ASC LIMIT $6"
);
/// PostgreSQL variant of [`LIST_SETTLE_CANDIDATES_SQLITE_SQL`].
pub(super) const LIST_SETTLE_CANDIDATES_PG_SQL: &str = concat!(
    publish_entries!(pg),
    "SELECT ",
    settle_candidate_columns!(),
    " FROM publish_records WHERE ",
    settle_scope!(no_live_lease_pg!("$5")),
    " AND remote_target = $4 AND unverified_write_path IS NOT NULL ",
    "AND (next_attempt_at IS NULL OR next_attempt_at <= $5) ",
    "ORDER BY updated_at ASC, id ASC LIMIT $6"
);
/// R7 L2 / R8 P10: in-scope legacy records of `$1` initialised for `$4`
/// (marked, no recorded path): never settled automatically, only reported.
/// Ids above `$7` (a page), lowest first, at most `$6`.
pub(super) const LIST_SETTLE_LEGACY_SQLITE_SQL: &str = concat!(
    publish_entries!(sqlite),
    "SELECT ",
    settle_candidate_columns!(),
    " FROM publish_records WHERE ",
    settle_scope!(no_live_lease_sqlite!("$5")),
    " AND remote_target = $4 AND unverified_write_path IS NULL AND id > $7 ",
    "ORDER BY id ASC LIMIT $6"
);
/// PostgreSQL variant of [`LIST_SETTLE_LEGACY_SQLITE_SQL`].
pub(super) const LIST_SETTLE_LEGACY_PG_SQL: &str = concat!(
    publish_entries!(pg),
    "SELECT ",
    settle_candidate_columns!(),
    " FROM publish_records WHERE ",
    settle_scope!(no_live_lease_pg!("$5")),
    " AND remote_target = $4 AND unverified_write_path IS NULL AND id > $7 ",
    "ORDER BY id ASC LIMIT $6"
);
/// R8 P10: how many in-scope legacy records of `$1` for `$4` have an id
/// above `$6` (the ones a capped report left out).
pub(super) const COUNT_SETTLE_LEGACY_SQLITE_SQL: &str = concat!(
    publish_entries!(sqlite),
    "SELECT COUNT(*) FROM publish_records WHERE ",
    settle_scope!(no_live_lease_sqlite!("$5")),
    " AND remote_target = $4 AND unverified_write_path IS NULL AND id > $6"
);
/// PostgreSQL variant of [`COUNT_SETTLE_LEGACY_SQLITE_SQL`].
pub(super) const COUNT_SETTLE_LEGACY_PG_SQL: &str = concat!(
    publish_entries!(pg),
    "SELECT COUNT(*) FROM publish_records WHERE ",
    settle_scope!(no_live_lease_pg!("$5")),
    " AND remote_target = $4 AND unverified_write_path IS NULL AND id > $6"
);
/// In-scope records of `$1` initialised for a destination other than `$4`
/// (or none): the settle reports them skipped. Lowest ids first, at most
/// `$6`. SQLite's `IS NOT` is the null-safe comparison.
pub(super) const LIST_SETTLE_SKIPPED_SQLITE_SQL: &str = concat!(
    publish_entries!(sqlite),
    "SELECT ",
    settle_candidate_columns!(),
    " FROM publish_records WHERE ",
    settle_scope!(no_live_lease_sqlite!("$5")),
    " AND remote_target IS NOT $4 ORDER BY id ASC LIMIT $6"
);
/// PostgreSQL variant of [`LIST_SETTLE_SKIPPED_SQLITE_SQL`].
pub(super) const LIST_SETTLE_SKIPPED_PG_SQL: &str = concat!(
    publish_entries!(pg),
    "SELECT ",
    settle_candidate_columns!(),
    " FROM publish_records WHERE ",
    settle_scope!(no_live_lease_pg!("$5")),
    " AND remote_target IS DISTINCT FROM $4 ORDER BY id ASC LIMIT $6"
);
/// R9 Q1: a record's row version — its `updated_at` as stored and both
/// attempt counters. Every claim, send authorisation, release and stage
/// advance moves `updated_at`; a claim also moves the counters (a release
/// may refund them). SQLite compares the stored text; PostgreSQL a fixed
/// UTC rendering, whatever the session's `TimeZone`.
macro_rules! row_version_sqlite {
    () => {
        "(CAST(updated_at AS TEXT) || '|' || attempt_count || '|' || stage_attempt_count)"
    };
}
/// PostgreSQL variant of `row_version_sqlite!`.
macro_rules! row_version_pg {
    () => {
        "(to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US') || '|' || attempt_count || '|' || stage_attempt_count)"
    };
}
/// Columns of an unsettled write as `publish-audit` lists it (`$version`
/// = the dialect's row version).
macro_rules! unsettled_write_columns {
    ($version:expr) => {
        concat!(
            "SELECT id, category_key, report_date, state, remote_target, local_stored_at, last_error, unverified_write_path, unverified_write_blob_shas, unverified_write_authorized_at, ",
            $version,
            " AS row_version FROM publish_records WHERE "
        )
    };
}
/// R7 L3 / R8 P4: every unsettled write (`unsettled_write!`, `$2` = now),
/// or those of category `$1` when it is not NULL, lowest ids first (the
/// `publish-audit` listing), with its row version (R9 Q1).
pub(super) const LIST_FAILED_UNKNOWN_SQL: &str = concat!(
    unsettled_write_columns!(row_version_sqlite!()),
    unsettled_write!(no_live_lease_sqlite!("$2")),
    " AND ($1 IS NULL OR category_key = $1) ORDER BY id ASC"
);
/// PostgreSQL variant of [`LIST_FAILED_UNKNOWN_SQL`] (the NULL test needs a
/// typed parameter).
pub(super) const LIST_FAILED_UNKNOWN_PG_SQL: &str = concat!(
    unsettled_write_columns!(row_version_pg!()),
    unsettled_write!(no_live_lease_pg!("$2")),
    " AND ($1::TEXT IS NULL OR category_key = $1) ORDER BY id ASC"
);
pub(super) const FIND_FAILED_UNKNOWN_SQLITE_SQL: &str = concat!(
    unsettled_write_columns!(row_version_sqlite!()),
    unsettled_write!(no_live_lease_sqlite!("$2")),
    " AND id = $1"
);
pub(super) const FIND_FAILED_UNKNOWN_PG_SQL: &str = concat!(
    unsettled_write_columns!(row_version_pg!()),
    unsettled_write!(no_live_lease_pg!("$2")),
    " AND id = $1"
);
/// The `SET` part of a found settle: the remote advance (`$1` = now,
/// `$2`..`$4` = receipt as in [`ADVANCE_REMOTE_SQL`], `$7` = the note kept
/// as `last_error`, NULL = none) of record `$5`.
macro_rules! settle_found_set {
    () => {
        "UPDATE publish_records SET state = 'published_remote', remote_published_at = $1, local_path = COALESCE($2, local_path), remote_target = COALESCE($3, remote_target), commit_sha = COALESCE($4, commit_sha), lease_owner = NULL, lease_expires_at = NULL, stage_attempt_count = 0, next_attempt_at = NULL, unverified_write_path = NULL, unverified_write_blob_shas = NULL, unverified_write_authorized_at = NULL, last_error = $7, last_error_kind = NULL, updated_at = $1 WHERE id = $5 AND "
    };
}
/// Settle found the report of record `$5`, an unsettled write
/// (`unsettled_write!`, `$8` = the lease cutoff), of category `$6` when it
/// is not NULL (R8 P6), still at row version `$9` when it is not NULL (R9
/// Q1: an operator's confirmation was prepared against that version).
pub(super) const SETTLE_FOUND_SQLITE_SQL: &str = concat!(
    settle_found_set!(),
    unsettled_write!(no_live_lease_sqlite!("$8")),
    " AND ($6 IS NULL OR category_key = $6) AND ($9 IS NULL OR ",
    row_version_sqlite!(),
    " = $9)"
);
/// PostgreSQL variant of [`SETTLE_FOUND_SQLITE_SQL`].
pub(super) const SETTLE_FOUND_PG_SQL: &str = concat!(
    settle_found_set!(),
    unsettled_write!(no_live_lease_pg!("$8")),
    " AND ($6::TEXT IS NULL OR category_key = $6) AND ($9::TEXT IS NULL OR ",
    row_version_pg!(),
    " = $9)"
);
/// The articles of record `$2`'s snapshot that are still
/// `ready_for_publish` become `published`; the others are left as they are.
pub(super) const SETTLE_PROMOTE_ARTICLES_SQL: &str = "UPDATE articles SET state = 'published', updated_at = $1 WHERE state = 'ready_for_publish' AND id IN (SELECT article_id FROM publish_items WHERE publish_record_id = $2)";
/// PostgreSQL: lock the snapshot's articles in id order before promoting
/// them, the order freeze uses, so the two never deadlock.
pub(super) const SETTLE_LOCK_ARTICLES_PG_SQL: &str = "SELECT id FROM articles WHERE id IN (SELECT article_id FROM publish_items WHERE publish_record_id = $1) ORDER BY id FOR UPDATE";
/// The `SET` part of an operator's absent: `failed` (a `stored_local`
/// record too, R8 P4: terminal, never sent again) with kind
/// `remote_write_absent`, path, candidates, authorisation time and lease
/// cleared (`$1` = now) for record `$2`; `last_error` becomes `$5` when it
/// is not NULL (R9 Q10: the decision's evidence, in the same statement).
macro_rules! settle_absent_set {
    () => {
        "UPDATE publish_records SET state = 'failed', last_error_kind = 'remote_write_absent', last_error = COALESCE($5, last_error), unverified_write_path = NULL, unverified_write_blob_shas = NULL, unverified_write_authorized_at = NULL, lease_owner = NULL, lease_expires_at = NULL, updated_at = $1 WHERE id = $2 AND "
    };
}
/// An operator ruled record `$2`'s earlier write absent: an unsettled
/// write (`unsettled_write!`, `$4` = the lease cutoff) of category `$3`
/// when it is not NULL (R8 P6), still at row version `$6` when it is not
/// NULL (R9 Q1).
pub(super) const SETTLE_ABSENT_SQLITE_SQL: &str = concat!(
    settle_absent_set!(),
    unsettled_write!(no_live_lease_sqlite!("$4")),
    " AND ($3 IS NULL OR category_key = $3) AND ($6 IS NULL OR ",
    row_version_sqlite!(),
    " = $6)"
);
/// PostgreSQL variant of [`SETTLE_ABSENT_SQLITE_SQL`].
pub(super) const SETTLE_ABSENT_PG_SQL: &str = concat!(
    settle_absent_set!(),
    unsettled_write!(no_live_lease_pg!("$4")),
    " AND ($3::TEXT IS NULL OR category_key = $3) AND ($6::TEXT IS NULL OR ",
    row_version_pg!(),
    " = $6)"
);
/// Settle decided nothing about unsettled write `$2` (`$1` = now, `$4` =
/// the lease cutoff): `updated_at` moves; `next_attempt_at` becomes the
/// later of its value and `$3` (a rate limit's reset, NULL = none; R8 P9:
/// monotonic, so a plain touch never shortens another run's wait).
pub(super) const TOUCH_SETTLE_ATTEMPT_SQLITE_SQL: &str = concat!(
    "UPDATE publish_records SET updated_at = $1, next_attempt_at = CASE WHEN $3 IS NULL THEN next_attempt_at ",
    "WHEN next_attempt_at IS NULL THEN $3 ",
    "WHEN COALESCE(julianday(next_attempt_at) >= julianday($3), next_attempt_at >= $3) THEN next_attempt_at ",
    "ELSE $3 END WHERE id = $2 AND ",
    unsettled_write!(no_live_lease_sqlite!("$4"))
);
/// PostgreSQL variant of [`TOUCH_SETTLE_ATTEMPT_SQLITE_SQL`] (`GREATEST`
/// ignores NULL).
pub(super) const TOUCH_SETTLE_ATTEMPT_PG_SQL: &str = concat!(
    "UPDATE publish_records SET updated_at = $1, next_attempt_at = GREATEST(next_attempt_at, $3) WHERE id = $2 AND ",
    unsettled_write!(no_live_lease_pg!("$4"))
);
pub(super) const RECLAIM_PUBLISH_LEASES_SQL: &str = r#"
UPDATE publish_records
SET lease_owner = NULL, lease_expires_at = NULL, updated_at = $1
WHERE lease_expires_at IS NOT NULL
  AND lease_expires_at < $2
  AND state IN ('pending', 'snapshot_frozen', 'rendered', 'stored_local')
"#;

/// SQLite 变体：按时刻比较 lease（julianday，`$2` 为向下取整到毫秒的 now）。
pub(super) const RECLAIM_PUBLISH_LEASES_SQLITE_SQL: &str = r#"
UPDATE publish_records
SET lease_owner = NULL, lease_expires_at = NULL, updated_at = $1
WHERE lease_expires_at IS NOT NULL
  AND COALESCE(julianday(lease_expires_at) < julianday($2), lease_expires_at < $2)
  AND state IN ('pending', 'snapshot_frozen', 'rendered', 'stored_local')
"#;

/// W15 §4 sweep：预算耗尽且 claim 永远不会再领取的阶段态行 → 终态。
/// 预算按阶段计（`stage_attempt_count`，ADR 0012），与 claim 过滤严格互补。
/// COALESCE 保留行上既有真实错误，仅对从未留过错误的行落兜底文案。
/// R6: a non-empty candidate set keeps the mark (final-kind rule): the row
/// becomes failed-unknown.
pub(super) const TERMINALIZE_EXHAUSTED_PUBLISH_SQL: &str = r#"
UPDATE publish_records
SET state = 'failed',
    last_error = COALESCE(last_error, 'retry budget exhausted'),
    last_error_kind = CASE WHEN unverified_write_blob_shas IS NULL
        THEN COALESCE(last_error_kind, 'retry_budget_exhausted')
        ELSE 'remote_write_unverified' END,
    lease_owner = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE state IN ('pending', 'snapshot_frozen', 'rendered', 'stored_local')
  AND stage_attempt_count >= $2
  AND (lease_expires_at IS NULL OR lease_expires_at < $3)
"#;

/// SQLite 变体：lease 过期按时刻比较（julianday，`$3` 为向下取整到毫秒的 now）。
pub(super) const TERMINALIZE_EXHAUSTED_PUBLISH_SQLITE_SQL: &str = r#"
UPDATE publish_records
SET state = 'failed',
    last_error = COALESCE(last_error, 'retry budget exhausted'),
    last_error_kind = CASE WHEN unverified_write_blob_shas IS NULL
        THEN COALESCE(last_error_kind, 'retry_budget_exhausted')
        ELSE 'remote_write_unverified' END,
    lease_owner = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE state IN ('pending', 'snapshot_frozen', 'rendered', 'stored_local')
  AND stage_attempt_count >= $2
  AND (lease_expires_at IS NULL
       OR COALESCE(julianday(lease_expires_at) < julianday($3), lease_expires_at < $3))
"#;
pub(super) const PROMOTE_ARTICLE_PUBLISHED_SQL: &str = "UPDATE articles SET state = 'published', updated_at = $1 WHERE id = $2 AND state = 'ready_for_publish'";

/// codex P3-C 评审 LOW-1 修复：PG `id = ANY($2)` 批量 UPDATE + `RETURNING id`，
/// 避免逐行 N+1 拉长事务时间与行锁持有窗口。SQLite 无数组 bind 仍走逐行。
///
/// 调用方通过比对 `RETURNING` 返回的 id 集合与 input promote_article_ids 列表
/// 找出第一个未 promote 的 id（保留 `ArticleStateConflict { article_id }` 的
/// 单 id 语义）。
pub(super) const PROMOTE_ARTICLES_PUBLISHED_BATCH_PG_SQL: &str = "UPDATE articles SET state = 'published', updated_at = $1 WHERE id = ANY($2) AND state = 'ready_for_publish' RETURNING id";

// Only pre-delivery states can be abandoned on age alone. A frozen report may
// already have a configured target. Any evidence of an actual write vetoes
// retirement. PG locks the selected rows, SQLite serializes this single write.
macro_rules! retire_stale {
    ($age:literal, $lock:literal) => {
        concat!(
            r#"
UPDATE publish_records
SET state = 'failed', last_error_kind = 'stale_snapshot',
    last_error = 'expired before local or remote delivery', updated_at = $5,
    next_attempt_at = NULL
WHERE id IN (
  SELECT id FROM publish_records
  WHERE category_key = $1 AND target_timezone = $2 AND report_date < $3
    AND state IN ('snapshot_frozen','rendered')
    AND lease_owner IS NULL AND lease_expires_at IS NULL
    AND local_stored_at IS NULL AND local_pending_rename IS NULL AND local_path IS NULL
    AND remote_published_at IS NULL AND commit_sha IS NULL
    AND unverified_write_path IS NULL AND unverified_write_blob_shas IS NULL
    AND unverified_write_authorized_at IS NULL
    AND (last_error_kind IS NULL OR last_error_kind NOT LIKE 'remote%')
    AND "#,
            $age,
            " ORDER BY report_date, id LIMIT 100 ",
            $lock,
            ") RETURNING id"
        )
    };
}
pub(super) const RETIRE_SQLITE: &str =
    retire_stale!(
    "date(report_date, '+0 days') = report_date AND julianday(snapshot_frozen_at) < julianday($4)
     AND julianday(updated_at) < julianday($4)
     AND (rendered_at IS NULL OR julianday(rendered_at) < julianday($4))
     AND (next_attempt_at IS NULL OR julianday(next_attempt_at) <= julianday($5))", "");
pub(super) const RETIRE_PG: &str = retire_stale!(
    "report_date ~ '^[0-9]{4}-[0-9]{2}-[0-9]{2}$' AND pg_input_is_valid(report_date, 'date')
     AND snapshot_frozen_at < $4 AND updated_at < $4
     AND (rendered_at IS NULL OR rendered_at < $4)
     AND (next_attempt_at IS NULL OR next_attempt_at <= $5)",
    "FOR UPDATE SKIP LOCKED"
);
