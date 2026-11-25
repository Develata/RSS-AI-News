//! R6 / migration 0011 on data written the way released code wrote it.
//!
//! The fixture applies migrations 0001–0007 (byte-identical to v0.10.4's, as
//! the immutability pins guarantee) and drives records with v0.10.4's own
//! statements, copied below from `git show v0.10.4:crates/storage/src/repo/
//! publish_record_sql.rs` and `…/publish_item.rs`: init (remote mode stores
//! `owner/repo:branch` in `remote_target`), the stage claims and advances
//! (`store_local` sets `local_stored_at` and `local_path`, the remote advance
//! `remote_published_at`), the retryable / permanent releases and the
//! exhaustion sweep. After 0008–0010, rows only unreleased code could write
//! (a recovery mark without a recorded path; a recorded path and blob) are
//! written with that code's statements (`git show 7da74bb:…`). Then 0011
//! quarantines every remote-mode record without a receipt that may have
//! reached the remote stage (R7 L1):
//! - (a) `stored_local` + mark + no path → failed-unknown, lease cleared;
//! - (b) a failure after store_local, whatever its last kind (a 401 after an
//!   earlier PUT timed out included: the last kind overwrote the earlier
//!   one) → marked, the old kind and error kept in `last_error`;
//! - (c) `stored_local` with no recorded write, whatever its kind or lease
//!   (an expired lease the old sweep never reached included) → failed,
//!   marked, lease cleared;
//! - earlier-stage failures, published rows and a recorded write are left
//!   alone (the recorded blob becomes a one-element set, its authorisation
//!   time its last update).
//!
//! The down migration drops the authorisation time, renames the column
//! back and keeps the last candidate; the data parts stay (lossy,
//! documented in the down file).

mod common;

use std::borrow::Cow;

use rss_ai_news_storage::{
    PublishRecordRepo, PublishRecordRepository, StoragePool, WriteAuthorization, run_migrations,
};
use sqlx::migrate::Migrator;
use time::{Duration, OffsetDateTime};

// ── v0.10.4 statements (verbatim) ─────────────────────────────────────

const V0104_CREATE_IF_NEW_SQL: &str = r#"
INSERT INTO publish_records (
    idempotency_key, category_key, report_date, target_timezone,
    render_version, selection_policy_version, remote_target
)
VALUES ($1, $2, $3, $4, $5, $6, $7)
ON CONFLICT(idempotency_key) DO NOTHING
RETURNING id
"#;

const V0104_CLAIM_PUBLISH_SQLITE_SQL: &str = r#"
UPDATE publish_records
SET lease_owner = $1, lease_expires_at = $2,
    attempt_count = attempt_count + 1, updated_at = $3
WHERE id IN (
    SELECT id FROM publish_records
    WHERE state = $4
      AND (lease_expires_at IS NULL OR lease_expires_at < $5)
      AND attempt_count < $6
    ORDER BY id ASC
    LIMIT $7
)
RETURNING id, idempotency_key, category_key, report_date, target_timezone,
          render_version, selection_policy_version, state, remote_target,
          attempt_count
"#;

const V0104_CLAIM_PUBLISH_PG_SQL: &str = r#"
UPDATE publish_records
SET lease_owner = $1, lease_expires_at = $2,
    attempt_count = attempt_count + 1, updated_at = $3
WHERE id IN (
    SELECT id FROM publish_records
    WHERE state = $4
      AND (lease_expires_at IS NULL OR lease_expires_at < $5)
      AND attempt_count < $6
    ORDER BY id ASC
    LIMIT $7
    FOR UPDATE SKIP LOCKED
)
RETURNING id, idempotency_key, category_key, report_date, target_timezone,
          render_version, selection_policy_version, state, remote_target,
          attempt_count
"#;

/// v0.10.4 `sqlite_claim_by_ids` (the record-scoped claim `publish` used),
/// for one id.
const V0104_CLAIM_BY_ID_SQLITE_SQL: &str = "UPDATE publish_records SET lease_owner = $1, lease_expires_at = $2, attempt_count = attempt_count + 1, updated_at = $3 WHERE state = $4 AND id IN ($5) AND (lease_expires_at IS NULL OR lease_expires_at < $6) AND attempt_count < $7 RETURNING id, idempotency_key, category_key, report_date, target_timezone, render_version, selection_policy_version, state, remote_target, attempt_count";
/// v0.10.4 `pg_claim_by_ids`, for one id.
const V0104_CLAIM_BY_ID_PG_SQL: &str = "UPDATE publish_records SET lease_owner = $1, lease_expires_at = $2, attempt_count = attempt_count + 1, updated_at = $3 WHERE id IN (SELECT id FROM publish_records WHERE state = $4 AND id IN ($5) AND (lease_expires_at IS NULL OR lease_expires_at < $6) AND attempt_count < $7 ORDER BY id FOR UPDATE SKIP LOCKED) RETURNING id, idempotency_key, category_key, report_date, target_timezone, render_version, selection_policy_version, state, remote_target, attempt_count";

/// v0.10.4 `publish_item.rs`.
const V0104_FREEZE_PUBLISH_RECORD_SQL: &str = r#"
UPDATE publish_records
SET state = 'snapshot_frozen',
    snapshot_frozen_at = $1,
    lease_owner = NULL,
    lease_expires_at = NULL,
    last_error = NULL,
    last_error_kind = NULL,
    updated_at = $2
WHERE id = $3 AND lease_owner = $4 AND state = 'pending'
"#;

const V0104_ADVANCE_RENDERED_SQL: &str = "UPDATE publish_records SET state = $1, rendered_at = $2, local_path = COALESCE($3, local_path), remote_target = COALESCE($4, remote_target), commit_sha = COALESCE($5, commit_sha), lease_owner = NULL, lease_expires_at = NULL, last_error = NULL, last_error_kind = NULL, updated_at = $6 WHERE id = $7 AND lease_owner = $8 AND state = $9";
const V0104_ADVANCE_LOCAL_SQL: &str = "UPDATE publish_records SET state = $1, local_stored_at = $2, local_path = COALESCE($3, local_path), remote_target = COALESCE($4, remote_target), commit_sha = COALESCE($5, commit_sha), lease_owner = NULL, lease_expires_at = NULL, last_error = NULL, last_error_kind = NULL, updated_at = $6 WHERE id = $7 AND lease_owner = $8 AND state = $9";
const V0104_ADVANCE_REMOTE_SQL: &str = "UPDATE publish_records SET state = $1, remote_published_at = $2, local_path = COALESCE($3, local_path), remote_target = COALESCE($4, remote_target), commit_sha = COALESCE($5, commit_sha), lease_owner = NULL, lease_expires_at = NULL, last_error = NULL, last_error_kind = NULL, updated_at = $6 WHERE id = $7 AND lease_owner = $8 AND state = $9";

const V0104_RELEASE_PUBLISH_RETRYABLE_FAILURE_SQL: &str = r#"
UPDATE publish_records
SET state = CASE WHEN attempt_count >= $1 THEN 'failed' ELSE state END,
    lease_owner = NULL, lease_expires_at = NULL,
    last_error = $2, last_error_kind = $3, updated_at = $4
WHERE id = $5 AND lease_owner = $6
RETURNING state
"#;
const V0104_RELEASE_PERMANENT_FAILURE_SQL: &str = "UPDATE publish_records SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL, last_error = $1, last_error_kind = $2, updated_at = $3 WHERE id = $4 AND lease_owner = $5";

const V0104_TERMINALIZE_EXHAUSTED_PUBLISH_SQL: &str = r#"
UPDATE publish_records
SET state = 'failed',
    last_error = COALESCE(last_error, 'retry budget exhausted'),
    last_error_kind = COALESCE(last_error_kind, 'retry_budget_exhausted'),
    lease_owner = NULL,
    lease_expires_at = NULL,
    updated_at = $1
WHERE state IN ('pending', 'snapshot_frozen', 'rendered', 'stored_local')
  AND attempt_count >= $2
  AND (lease_expires_at IS NULL OR lease_expires_at < $3)
"#;

// ── 7da74bb statements (verbatim; schema 0010, unreleased) ────────────

const R5_CLAIM_PUBLISH_SQLITE_SQL: &str = r#"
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
          unverified_write_path, unverified_write_blob_sha
"#;

const R5_CLAIM_PUBLISH_PG_SQL: &str = r#"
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
          unverified_write_path, unverified_write_blob_sha
"#;

/// The R4-1 / R5 deferred release that keeps the recorded write.
const R5_RELEASE_DEFERRED_RETRY_SQL: &str = "UPDATE publish_records SET lease_owner = NULL, lease_expires_at = NULL, attempt_count = CASE WHEN attempt_count > 0 THEN attempt_count - 1 ELSE 0 END, stage_attempt_count = CASE WHEN stage_attempt_count > 0 THEN stage_attempt_count - 1 ELSE 0 END, last_error = $1, last_error_kind = $2, updated_at = $3, next_attempt_at = $7 WHERE id = $4 AND lease_owner = $5 AND state = $6";
/// The R5-3 record before a write (`$3` / `$4` NULL for a target that
/// records no blob).
const R5_MARK_REMOTE_WRITE_PENDING_SQL: &str = "UPDATE publish_records SET last_error = $1, last_error_kind = $2, unverified_write_path = $3, unverified_write_blob_sha = $4, updated_at = $5 WHERE id = $6 AND lease_owner = $7 AND state = $8";

// ── fixture driver ────────────────────────────────────────────────────

const MARK: &str = "remote_write_unverified";
/// Git blob ids (40 lowercase hex digits: the authorisation takes no other).
const BLOB_RECORDED: &str = "5bd1e5c0a5e6b0f6d7f3c1aa7c84b25f7e5ef1c2";
const BLOB_NEWER: &str = "0c8e1f43a2b5a6d1e9c7f0b3d4a5c6e7f8091a2b";
const PENDING_NOTE: &str =
    "github write intent recorded; whether it was sent and how it ended is not known yet";

/// One bind of a fixture statement.
#[derive(Clone)]
enum V {
    S(Option<String>),
    I(i64),
    T(OffsetDateTime),
    /// A typed NULL timestamp (PostgreSQL will not take a text NULL).
    NoTime,
}

fn s(value: &str) -> V {
    V::S(Some(value.to_string()))
}

const NULL: V = V::S(None);

/// Runs `sql` with `binds`; the affected-row count.
async fn exec(pool: &StoragePool, sql: &'static str, binds: &[V]) -> u64 {
    macro_rules! bound {
        ($query:expr) => {{
            let mut query = $query;
            for bind in binds {
                query = match bind {
                    V::S(value) => query.bind(value.clone()),
                    V::I(value) => query.bind(*value),
                    V::T(value) => query.bind(*value),
                    V::NoTime => query.bind(None::<OffsetDateTime>),
                };
            }
            query
        }};
    }
    match pool {
        StoragePool::Sqlite(p) => bound!(sqlx::query(sql))
            .execute(p)
            .await
            .map(|result| result.rows_affected()),
        StoragePool::Postgres(p) => bound!(sqlx::query(sql))
            .execute(p)
            .await
            .map(|result| result.rows_affected()),
    }
    .unwrap()
}

/// Like [`exec`], returning the first column (an id) of every row.
async fn exec_ids(pool: &StoragePool, sql: &'static str, binds: &[V]) -> Vec<i64> {
    macro_rules! bound {
        ($query:expr) => {{
            let mut query = $query;
            for bind in binds {
                query = match bind {
                    V::S(value) => query.bind(value.clone()),
                    V::I(value) => query.bind(*value),
                    V::T(value) => query.bind(*value),
                    V::NoTime => query.bind(None::<OffsetDateTime>),
                };
            }
            query
        }};
    }
    match pool {
        StoragePool::Sqlite(p) => bound!(sqlx::query_scalar::<_, i64>(sql)).fetch_all(p).await,
        StoragePool::Postgres(p) => bound!(sqlx::query_scalar::<_, i64>(sql)).fetch_all(p).await,
    }
    .unwrap()
}

fn at() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap()
}

struct Fixture<'a> {
    pool: &'a StoragePool,
    v0104_claim: &'static str,
    v0104_claim_by_id: &'static str,
}

impl Fixture<'_> {
    /// v0.10.4 claim of the lowest claimable record in `state`; it must be
    /// `id`. `lease_seconds` < 0 leaves an already expired lease.
    async fn claim(&self, id: i64, state: &str, lease_seconds: i64) {
        let claimed = exec_ids(
            self.pool,
            self.v0104_claim,
            &[
                s("w"),
                V::T(at() + Duration::seconds(lease_seconds)),
                V::T(at()),
                s(state),
                V::T(at()),
                V::I(5),
                V::I(1),
            ],
        )
        .await;
        assert_eq!(claimed, vec![id], "claim {state}");
    }

    /// v0.10.4 record-scoped claim of `id` in `state`.
    async fn claim_id(&self, id: i64, state: &str, lease_seconds: i64) {
        let claimed = exec_ids(
            self.pool,
            self.v0104_claim_by_id,
            &[
                s("w"),
                V::T(at() + Duration::seconds(lease_seconds)),
                V::T(at()),
                s(state),
                V::I(id),
                V::T(at()),
                V::I(5),
            ],
        )
        .await;
        assert_eq!(claimed, vec![id], "claim {id} in {state}");
    }

    /// v0.10.4 init (`remote_target` = `owner/repo:branch` in remote mode,
    /// NULL in local mode), freeze and render: `rendered`, released.
    async fn rendered(&self, key: &str, remote: bool) -> i64 {
        let created = exec_ids(
            self.pool,
            V0104_CREATE_IF_NEW_SQL,
            &[
                s(key),
                s("ai"),
                s("2026-11-20"),
                s("UTC"),
                V::I(9001),
                V::I(9002),
                if remote { s("o/r:main") } else { NULL },
            ],
        )
        .await;
        let id = created[0];
        self.claim(id, "pending", 60).await;
        assert_eq!(
            exec(
                self.pool,
                V0104_FREEZE_PUBLISH_RECORD_SQL,
                &[V::T(at()), V::T(at()), V::I(id), s("w")]
            )
            .await,
            1
        );
        self.claim(id, "snapshot_frozen", 60).await;
        self.advance(
            V0104_ADVANCE_RENDERED_SQL,
            id,
            "snapshot_frozen",
            "rendered",
            NULL,
            NULL,
        )
        .await;
        id
    }

    /// [`Self::rendered`], then the v0.10.4 store_local advance of a remote
    /// record (the local target's receipt: a `local_path`, no
    /// `remote_target`): `stored_local`, released.
    async fn stored_local(&self, key: &str) -> i64 {
        let id = self.rendered(key, true).await;
        self.claim(id, "rendered", 60).await;
        self.advance(
            V0104_ADVANCE_LOCAL_SQL,
            id,
            "rendered",
            "stored_local",
            s(&format!("/data/reports/{key}.md")),
            NULL,
        )
        .await;
        id
    }

    async fn advance(&self, sql: &'static str, id: i64, from: &str, to: &str, local: V, remote: V) {
        let commit = if to == "published_remote" {
            s("c0ffee")
        } else {
            NULL
        };
        assert_eq!(
            exec(
                self.pool,
                sql,
                &[
                    s(to),
                    V::T(at()),
                    local,
                    remote,
                    commit,
                    V::T(at()),
                    V::I(id),
                    s("w"),
                    s(from)
                ]
            )
            .await,
            1,
            "{from} -> {to}"
        );
    }

    /// v0.10.4 retryable release with budget left (max 5): the record
    /// stays in its state, the kind overwritten.
    async fn retryable(&self, id: i64, kind: &str) {
        assert_eq!(
            exec(
                self.pool,
                V0104_RELEASE_PUBLISH_RETRYABLE_FAILURE_SQL,
                &[
                    V::I(5),
                    s(&format!("{kind} happened")),
                    s(kind),
                    V::T(at()),
                    V::I(id),
                    s("w")
                ]
            )
            .await,
            1
        );
    }

    async fn permanent(&self, id: i64, kind: &str) {
        assert_eq!(
            exec(
                self.pool,
                V0104_RELEASE_PERMANENT_FAILURE_SQL,
                &[
                    s(&format!("{kind} happened")),
                    s(kind),
                    V::T(at()),
                    V::I(id),
                    s("w")
                ]
            )
            .await,
            1
        );
    }
}

/// The v0.10.4 rows, then the 0010-era rows, with the ids by role.
struct Seeded {
    retryable: i64,
    permanent: i64,
    swept: i64,
    auth: i64,
    invalid: i64,
    render_failed: i64,
    published: i64,
    local: i64,
    deferred_mark: i64,
    leased_mark: i64,
    recorded: i64,
    auth_after_timeout: i64,
    unswept: i64,
    stored_timeout: i64,
    stored_fresh: i64,
}

async fn seed_v0104(fixture: &Fixture<'_>) -> Vec<i64> {
    let pool = fixture.pool;
    exec(
        pool,
        "INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status) \
         VALUES (9001, 'render', 'r6-render', 'r', 'sha-r', 'superseded')",
        &[],
    )
    .await;
    exec(
        pool,
        "INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status) \
         VALUES (9002, 'selection_policy', 'r6-policy', 'p', 'sha-p', 'superseded')",
        &[],
    )
    .await;

    // A remote-stage retryable failure on the last of the shared budget.
    let retryable = fixture.stored_local("retryable").await;
    fixture.claim(retryable, "stored_local", 60).await;
    assert_eq!(
        exec(
            pool,
            V0104_RELEASE_PUBLISH_RETRYABLE_FAILURE_SQL,
            &[
                V::I(4),
                s("github api error: 502 bad gateway"),
                s("github_api_error"),
                V::T(at()),
                V::I(retryable),
                s("w")
            ]
        )
        .await,
        1
    );
    // A permanent remote-stage failure whose write may have gone out.
    let permanent = fixture.stored_local("permanent").await;
    fixture.claim(permanent, "stored_local", 60).await;
    fixture.permanent(permanent, "response_too_large").await;
    // A remote attempt that died with its lease; the sweep ends it.
    let swept = fixture.stored_local("swept").await;
    fixture.claim(swept, "stored_local", -1).await;
    assert_eq!(
        exec(
            pool,
            V0104_TERMINALIZE_EXHAUSTED_PUBLISH_SQL,
            &[V::T(at()), V::I(4), V::T(at())]
        )
        .await,
        1
    );
    // Definite remote-stage kinds: nothing was written.
    let auth = fixture.stored_local("auth").await;
    fixture.claim(auth, "stored_local", 60).await;
    fixture.permanent(auth, "github_auth_failed").await;
    let invalid = fixture.stored_local("invalid").await;
    fixture.claim(invalid, "stored_local", 60).await;
    fixture.permanent(invalid, "invalid_path").await;
    // A remote-mode record that failed before store_local.
    let render_failed = fixture.rendered("render-failed", true).await;
    fixture.claim(render_failed, "rendered", 60).await;
    fixture.permanent(render_failed, "render_failed").await;
    // Published remotely, and published locally (local mode).
    let published = fixture.stored_local("published").await;
    fixture.claim(published, "stored_local", 60).await;
    fixture
        .advance(
            V0104_ADVANCE_REMOTE_SQL,
            published,
            "stored_local",
            "published_remote",
            NULL,
            s("github://o/r/main/reports/published.md"),
        )
        .await;
    let local = fixture.rendered("local", false).await;
    fixture.claim(local, "rendered", 60).await;
    fixture
        .advance(
            V0104_ADVANCE_LOCAL_SQL,
            local,
            "rendered",
            "published_local",
            s("/data/reports/local.md"),
            NULL,
        )
        .await;
    // Left in stored_local for the 0010-era statements.
    let deferred_mark = fixture.stored_local("deferred-mark").await;
    let leased_mark = fixture.stored_local("leased-mark").await;
    let recorded = fixture.stored_local("recorded").await;
    // R7 L1, the reviewers' rows (created after the sweep above, with ids
    // above the three the 0010-era claim takes):
    // - the 4th claim's PUT times out (it may have landed), the 5th gets a
    //   401 that overwrites that kind;
    let auth_after_timeout = fixture.stored_local("auth-after-timeout").await;
    fixture
        .claim_id(auth_after_timeout, "stored_local", 60)
        .await;
    fixture
        .retryable(auth_after_timeout, "remote_timeout")
        .await;
    fixture
        .claim_id(auth_after_timeout, "stored_local", 60)
        .await;
    fixture
        .permanent(auth_after_timeout, "github_auth_failed")
        .await;
    // - a remote attempt that died with its lease, never swept;
    let unswept = fixture.stored_local("unswept").await;
    fixture.claim_id(unswept, "stored_local", -1).await;
    // - a remote timeout with budget left, released to stored_local;
    let stored_timeout = fixture.stored_local("stored-timeout").await;
    fixture.claim_id(stored_timeout, "stored_local", 60).await;
    fixture.retryable(stored_timeout, "remote_timeout").await;
    // - stored, no remote attempt seen.
    let stored_fresh = fixture.stored_local("stored-fresh").await;
    vec![
        retryable,
        permanent,
        swept,
        auth,
        invalid,
        render_failed,
        published,
        local,
        deferred_mark,
        leased_mark,
        recorded,
        auth_after_timeout,
        unswept,
        stored_timeout,
        stored_fresh,
    ]
}

/// 0010-era statements on the three `stored_local` rows, in id order: an
/// R4-1 deferred recovery (mark, no path), an R5-3 record for a target that
/// records no blob (mark, no path, leased), an R5-3 record with path and
/// blob (leased).
async fn seed_0010(pool: &StoragePool, claim: &'static str, ids: Vec<i64>) -> Seeded {
    let [
        retryable,
        permanent,
        swept,
        auth,
        invalid,
        render_failed,
        published,
        local,
        deferred_mark,
        leased_mark,
        recorded,
        auth_after_timeout,
        unswept,
        stored_timeout,
        stored_fresh,
    ] = ids[..]
    else {
        panic!("{ids:?}");
    };
    let claimed = exec_ids(
        pool,
        claim,
        &[
            s("w10"),
            V::T(at() + Duration::hours(1)),
            V::T(at()),
            s("stored_local"),
            V::T(at()),
            V::I(5),
            V::I(3),
        ],
    )
    .await;
    // RETURNING order is unspecified (PostgreSQL returns them in any order).
    let mut claimed = claimed;
    claimed.sort_unstable();
    assert_eq!(claimed, vec![deferred_mark, leased_mark, recorded]);
    assert_eq!(
        exec(
            pool,
            R5_RELEASE_DEFERRED_RETRY_SQL,
            &[
                s("github write of an earlier attempt still unverified: timeout"),
                s(MARK),
                V::T(at()),
                V::I(deferred_mark),
                s("w10"),
                s("stored_local"),
                V::NoTime,
            ]
        )
        .await,
        1
    );
    for (id, path, blob) in [
        (leased_mark, NULL, NULL),
        (recorded, s("reports/recorded.md"), s(BLOB_RECORDED)),
    ] {
        assert_eq!(
            exec(
                pool,
                R5_MARK_REMOTE_WRITE_PENDING_SQL,
                &[
                    s(PENDING_NOTE),
                    s(MARK),
                    path,
                    blob,
                    V::T(at()),
                    V::I(id),
                    s("w10"),
                    s("stored_local")
                ]
            )
            .await,
            1
        );
    }
    // R8 D1: the recorded row was touched after its local store; 0011
    // backfills its first authorisation from the local store, the lower bound.
    assert_eq!(
        exec(
            pool,
            "UPDATE publish_records SET updated_at = $1 WHERE id = $2",
            &[V::T(at() + time::Duration::hours(1)), V::I(recorded)]
        )
        .await,
        1
    );
    Seeded {
        retryable,
        permanent,
        swept,
        auth,
        invalid,
        render_failed,
        published,
        local,
        deferred_mark,
        leased_mark,
        recorded,
        auth_after_timeout,
        unswept,
        stored_timeout,
        stored_fresh,
    }
}

/// `(state, lease_owner, last_error_kind, last_error, path, candidates)`.
type Row = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

const ROW_SQL: &str = "SELECT state, lease_owner, last_error_kind, last_error, \
    unverified_write_path, unverified_write_blob_shas FROM publish_records WHERE id = $1";

async fn row(pool: &StoragePool, id: i64) -> Row {
    match pool {
        StoragePool::Sqlite(p) => sqlx::query_as(ROW_SQL).bind(id).fetch_one(p).await,
        StoragePool::Postgres(p) => sqlx::query_as(ROW_SQL).bind(id).fetch_one(p).await,
    }
    .unwrap()
}

fn o(value: &str) -> Option<String> {
    Some(value.to_string())
}

fn failed(kind: &str, error: &str) -> Row {
    ("failed".to_string(), None, o(kind), o(error), None, None)
}

async fn assert_0011_conversions(pool: &StoragePool, seeded: &Seeded) {
    // (b): marked, old kind and error kept.
    assert_eq!(
        row(pool, seeded.retryable).await,
        failed(
            MARK,
            "outcome unknown after upgrade (was github_api_error): github api error: 502 bad gateway"
        )
    );
    assert_eq!(
        row(pool, seeded.permanent).await,
        failed(
            MARK,
            "outcome unknown after upgrade (was response_too_large): response_too_large happened"
        )
    );
    assert_eq!(
        row(pool, seeded.swept).await,
        failed(
            MARK,
            "outcome unknown after upgrade (was retry_budget_exhausted): retry budget exhausted"
        )
    );
    // (b), R7: a definite last kind no longer exempts the record — it may
    // have overwritten an earlier ambiguous attempt.
    assert_eq!(
        row(pool, seeded.auth).await,
        failed(
            MARK,
            "outcome unknown after upgrade (was github_auth_failed): github_auth_failed happened"
        )
    );
    assert_eq!(
        row(pool, seeded.invalid).await,
        failed(
            MARK,
            "outcome unknown after upgrade (was invalid_path): invalid_path happened"
        )
    );
    assert_eq!(
        row(pool, seeded.auth_after_timeout).await,
        failed(
            MARK,
            "outcome unknown after upgrade (was github_auth_failed): github_auth_failed happened"
        ),
        "the last 401 after an earlier ambiguous PUT"
    );
    // (c): stored_local without a recorded write, whatever kind or lease.
    assert_eq!(
        row(pool, seeded.unswept).await,
        failed(MARK, "quarantined at upgrade (was stored_local/none): "),
        "an expired lease the old sweep never reached"
    );
    assert_eq!(
        row(pool, seeded.stored_timeout).await,
        failed(
            MARK,
            "quarantined at upgrade (was stored_local/remote_timeout): remote_timeout happened"
        )
    );
    assert_eq!(
        row(pool, seeded.stored_fresh).await,
        failed(MARK, "quarantined at upgrade (was stored_local/none): ")
    );
    // Untouched: a failure before store_local, published.
    assert_eq!(
        row(pool, seeded.render_failed).await,
        failed("render_failed", "render_failed happened")
    );
    assert_eq!(
        row(pool, seeded.published).await,
        ("published_remote".to_string(), None, None, None, None, None)
    );
    assert_eq!(
        row(pool, seeded.local).await,
        ("published_local".to_string(), None, None, None, None, None)
    );
    // (a): failed-unknown, lease cleared, error kept.
    assert_eq!(
        row(pool, seeded.deferred_mark).await,
        failed(
            MARK,
            "github write of an earlier attempt still unverified: timeout"
        )
    );
    assert_eq!(
        row(pool, seeded.leased_mark).await,
        failed(MARK, PENDING_NOTE)
    );
    // A recorded write: still recovering, its blob a one-element set, its
    // authorisation time its last update (R7 N2).
    assert_eq!(
        row(pool, seeded.recorded).await,
        (
            "stored_local".to_string(),
            o("w10"),
            o(MARK),
            o(PENDING_NOTE),
            o("reports/recorded.md"),
            o(BLOB_RECORDED)
        )
    );
    assert_eq!(
        authorized_and_updated(pool, seeded.recorded).await,
        (Some(at()), at() + time::Duration::hours(1)),
        "R8 D1: the local store, not the later update"
    );
    assert_eq!(
        authorized_and_updated(pool, seeded.unswept).await.0,
        None,
        "a legacy row has no recorded write"
    );
}

const AUTHORIZED_SQL: &str =
    "SELECT unverified_write_authorized_at, updated_at FROM publish_records WHERE id = $1";

async fn authorized_and_updated(
    pool: &StoragePool,
    id: i64,
) -> (Option<OffsetDateTime>, OffsetDateTime) {
    match pool {
        StoragePool::Sqlite(p) => sqlx::query_as(AUTHORIZED_SQL).bind(id).fetch_one(p).await,
        StoragePool::Postgres(p) => sqlx::query_as(AUTHORIZED_SQL).bind(id).fetch_one(p).await,
    }
    .unwrap()
}

/// After 0011: one more candidate for the recorded write, so the down
/// migration has a set to reduce.
async fn add_candidate(pool: &StoragePool, recorded: i64) {
    let repo = PublishRecordRepo::new_with_storage(pool.clone());
    let outcome = repo
        .authorize_remote_write(
            "w10",
            &[WriteAuthorization {
                id: recorded,
                category_key: "ai",
                target_identity: "o/r:main",
                receipt_target: "github://o/r/main/reports/recorded.md",
                path: "reports/recorded.md",
                blob_sha: BLOB_NEWER,
            }],
            at(),
        )
        .await
        .unwrap();
    assert_eq!(outcome, rss_ai_news_storage::AuthorizeOutcome::Authorized);
    // A, B, then A again: the set stays `A,B` (the down keeps its last
    // element, B).
    let again = repo
        .authorize_remote_write(
            "w10",
            &[WriteAuthorization {
                id: recorded,
                category_key: "ai",
                target_identity: "o/r:main",
                receipt_target: "github://o/r/main/reports/recorded.md",
                path: "reports/recorded.md",
                blob_sha: BLOB_RECORDED,
            }],
            at(),
        )
        .await
        .unwrap();
    assert_eq!(again, rss_ai_news_storage::AuthorizeOutcome::Authorized);
    assert_eq!(
        row(pool, recorded).await.5,
        o(&format!("{BLOB_RECORDED},{BLOB_NEWER}"))
    );
}

const DOWN_SQL: &str =
    "SELECT unverified_write_blob_sha, last_error_kind FROM publish_records WHERE id = $1";

async fn after_down(pool: &StoragePool, id: i64) -> (Option<String>, Option<String>) {
    match pool {
        StoragePool::Sqlite(p) => sqlx::query_as(DOWN_SQL).bind(id).fetch_one(p).await,
        StoragePool::Postgres(p) => sqlx::query_as(DOWN_SQL).bind(id).fetch_one(p).await,
    }
    .unwrap()
}

fn up_to(mut migrator: Migrator, version: i64) -> Migrator {
    migrator.migrations = Cow::Owned(
        migrator
            .iter()
            .filter(|migration| migration.version <= version)
            .cloned()
            .collect(),
    );
    migrator
}

#[tokio::test]
async fn sqlite_0011_converts_released_rows_and_rolls_back_to_one_blob() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let storage = StoragePool::Sqlite(pool.clone());
    up_to(sqlx::migrate!("../../migrations/sqlite"), 7)
        .run(&pool)
        .await
        .unwrap();
    let fixture = Fixture {
        pool: &storage,
        v0104_claim: V0104_CLAIM_PUBLISH_SQLITE_SQL,
        v0104_claim_by_id: V0104_CLAIM_BY_ID_SQLITE_SQL,
    };
    let ids = seed_v0104(&fixture).await;
    up_to(sqlx::migrate!("../../migrations/sqlite"), 10)
        .run(&pool)
        .await
        .unwrap();
    let seeded = seed_0010(&storage, R5_CLAIM_PUBLISH_SQLITE_SQL, ids).await;

    run_migrations(&storage).await.unwrap();
    assert_0011_conversions(&storage, &seeded).await;

    add_candidate(&storage, seeded.recorded).await;
    sqlx::migrate!("../../migrations/sqlite")
        .undo(&pool, 10)
        .await
        .unwrap();
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('publish_records')")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(
        columns
            .iter()
            .any(|name| name == "unverified_write_blob_sha")
    );
    assert!(
        !columns
            .iter()
            .any(|name| name == "unverified_write_blob_shas")
    );
    assert!(
        !columns
            .iter()
            .any(|name| name == "unverified_write_authorized_at")
    );
    assert_eq!(
        after_down(&storage, seeded.recorded).await,
        (o(BLOB_NEWER), o(MARK)),
        "the last candidate is kept"
    );
    assert_eq!(
        after_down(&storage, seeded.retryable).await,
        (None, o(MARK)),
        "the data parts are not reversed"
    );
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_0011_converts_released_rows_and_rolls_back_to_one_blob() {
    let ctx = common::pg::make_pg_test_pool().await;
    let storage = ctx.storage_pool().clone();
    let migrator = sqlx::migrate!("../../migrations/postgres");
    migrator.undo(ctx.pg_pool(), 7).await.unwrap();
    let fixture = Fixture {
        pool: &storage,
        v0104_claim: V0104_CLAIM_PUBLISH_PG_SQL,
        v0104_claim_by_id: V0104_CLAIM_BY_ID_PG_SQL,
    };
    let ids = seed_v0104(&fixture).await;
    up_to(sqlx::migrate!("../../migrations/postgres"), 10)
        .run(ctx.pg_pool())
        .await
        .unwrap();
    let seeded = seed_0010(&storage, R5_CLAIM_PUBLISH_PG_SQL, ids).await;

    run_migrations(&storage).await.unwrap();
    assert_0011_conversions(&storage, &seeded).await;

    add_candidate(&storage, seeded.recorded).await;
    migrator.undo(ctx.pg_pool(), 10).await.unwrap();
    for (column, present) in [
        ("unverified_write_blob_sha", true),
        ("unverified_write_blob_shas", false),
        ("unverified_write_authorized_at", false),
    ] {
        let has_column: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = 'publish_records' \
             AND column_name = $1)",
        )
        .bind(column)
        .fetch_one(ctx.pg_pool())
        .await
        .unwrap();
        assert_eq!(has_column, present, "{column}");
    }
    assert_eq!(
        after_down(&storage, seeded.recorded).await,
        (o(BLOB_NEWER), o(MARK)),
        "the last candidate is kept"
    );
    assert_eq!(
        after_down(&storage, seeded.retryable).await,
        (None, o(MARK)),
        "the data parts are not reversed"
    );
    ctx.cleanup().await;
}
