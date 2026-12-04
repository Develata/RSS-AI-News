//! DR-S1: the pieces `migrate check` is built from, on both dialects.
//!
//! - `pending_migration_versions` lists embedded **up** versions only, each
//!   once (reversible migrations embed an up and a down script per version);
//! - `ensure_migration_state_exact` rejects what sqlx would reject when a
//!   writer opens the database although nothing is pending: a checksum
//!   mismatch and a version this build does not know.
//!
//! DR-R8-1: `migration_history` validates the applied rows first (success
//! flag, known version, checksum, no gap) and only then reports the versions
//! after a valid prefix as pending, so drift + pending is drift. A missing
//! `_sqlx_migrations` table is decided structurally (PostgreSQL SQLSTATE
//! 42P01, the SQLite catalog), so a permission error is not an empty database.
//!
//! Versions are derived from the embedded migrator, never hard-coded, so a
//! new migration does not invalidate the tests.

mod common;

use rss_ai_news_storage::{
    MigrationHistory, StorageError, StoragePool, applied_migration_versions,
    embedded_migration_versions, ensure_migration_state_exact, migration_history,
    pending_migration_versions, run_migrations, table_exists,
};
use sqlx::migrate::Migrator;

fn up_versions(migrator: &Migrator) -> Vec<i64> {
    migrator
        .iter()
        .filter(|migration| migration.migration_type.is_up_migration())
        .map(|migration| migration.version)
        .collect()
}

async fn sqlite_memory_pool() -> sqlx::SqlitePool {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite")
}

async fn assert_pending_is_latest_once(pool: &StoragePool, ups: &[i64]) {
    let latest = *ups.last().expect("embedded migrations");
    let applied = applied_migration_versions(pool).await.expect("applied");
    assert_eq!(applied, ups[..ups.len() - 1].to_vec());
    assert_eq!(pending_migration_versions(pool, &applied), vec![latest]);
}

async fn assert_drift(pool: &StoragePool, needle: &str) {
    let applied = applied_migration_versions(pool).await.expect("applied");
    assert!(
        pending_migration_versions(pool, &applied).is_empty(),
        "nothing is pending, so a pending-only check would pass"
    );
    let error = ensure_migration_state_exact(pool)
        .await
        .expect_err("exact check must reject the drift");
    let message = error.to_string();
    assert!(message.contains(needle), "{message}");
    // The writer path rejects the same database.
    assert!(run_migrations(pool).await.is_err(), "sqlx rejects it too");
}

#[tokio::test]
async fn sqlite_embedded_versions_are_up_scripts_each_once() {
    let pool = StoragePool::Sqlite(sqlite_memory_pool().await);
    let ups = up_versions(&sqlx::migrate!("../../migrations/sqlite"));
    let embedded = embedded_migration_versions(&pool);
    assert_eq!(embedded, ups);
    let mut sorted = embedded.clone();
    sorted.dedup();
    assert_eq!(sorted, embedded, "no version is listed twice");
}

#[tokio::test]
async fn sqlite_pending_lists_the_unapplied_version_once() {
    let migrator = sqlx::migrate!("../../migrations/sqlite");
    let ups = up_versions(&migrator);
    let raw = sqlite_memory_pool().await;
    migrator
        .run_to(ups[ups.len() - 2], &raw)
        .await
        .expect("partial migrations");
    assert_pending_is_latest_once(&StoragePool::Sqlite(raw), &ups).await;
}

#[tokio::test]
async fn sqlite_exact_check_rejects_a_checksum_mismatch() {
    let ups = up_versions(&sqlx::migrate!("../../migrations/sqlite"));
    let raw = sqlite_memory_pool().await;
    let pool = StoragePool::Sqlite(raw.clone());
    run_migrations(&pool).await.expect("migrations");
    sqlx::query("UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = ?")
        .bind(ups[0])
        .execute(&raw)
        .await
        .expect("tamper");
    assert_drift(&pool, "checksum mismatch").await;
}

#[tokio::test]
async fn sqlite_exact_check_rejects_an_unknown_extra_version() {
    let ups = up_versions(&sqlx::migrate!("../../migrations/sqlite"));
    let raw = sqlite_memory_pool().await;
    let pool = StoragePool::Sqlite(raw.clone());
    run_migrations(&pool).await.expect("migrations");
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (?, 'newer build', TRUE, X'00', 0)",
    )
    .bind(ups.last().copied().expect("embedded") + 1)
    .execute(&raw)
    .await
    .expect("extra row");
    assert_drift(&pool, "unknown to this build").await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_embedded_versions_are_up_scripts_each_once() {
    let ctx = common::pg::make_pg_test_pool().await;
    let ups = up_versions(&sqlx::migrate!("../../migrations/postgres"));
    assert_eq!(embedded_migration_versions(ctx.storage_pool()), ups);
    ctx.cleanup().await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_pending_lists_the_unapplied_version_once() {
    let ctx = common::pg::make_pg_test_pool().await;
    let migrator = sqlx::migrate!("../../migrations/postgres");
    let ups = up_versions(&migrator);
    migrator
        .undo(ctx.pg_pool(), ups[ups.len() - 2])
        .await
        .expect("undo the latest migration");
    assert_pending_is_latest_once(ctx.storage_pool(), &ups).await;
    ctx.cleanup().await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_exact_check_rejects_a_checksum_mismatch() {
    let ctx = common::pg::make_pg_test_pool().await;
    let ups = up_versions(&sqlx::migrate!("../../migrations/postgres"));
    sqlx::query("UPDATE _sqlx_migrations SET checksum = '\\x00'::bytea WHERE version = $1")
        .bind(ups[0])
        .execute(ctx.pg_pool())
        .await
        .expect("tamper");
    assert_drift(ctx.storage_pool(), "checksum mismatch").await;
    ctx.cleanup().await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_exact_check_rejects_an_unknown_extra_version() {
    let ctx = common::pg::make_pg_test_pool().await;
    let ups = up_versions(&sqlx::migrate!("../../migrations/postgres"));
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES ($1, 'newer build', TRUE, '\\x00'::bytea, 0)",
    )
    .bind(ups.last().copied().expect("embedded") + 1)
    .execute(ctx.pg_pool())
    .await
    .expect("extra row");
    assert_drift(ctx.storage_pool(), "unknown to this build").await;
    ctx.cleanup().await;
}

// ── DR-R8-1: history first, then pending ──────────────────────────────

/// What is done to a database one migration behind (so `[latest]` would be
/// pending if the history were valid) before `migration_history` reads it.
#[derive(Debug, Clone, Copy)]
enum Tamper {
    Nothing,
    /// The checksum of the first applied version.
    Checksum,
    /// The first applied version recorded as failed.
    Failed,
    /// The second version's row removed: a gap below applied versions.
    Gap,
    /// A version this build does not know, next to the missing latest one.
    Unknown,
}

const TAMPERS: [Tamper; 5] = [
    Tamper::Nothing,
    Tamper::Checksum,
    Tamper::Failed,
    Tamper::Gap,
    Tamper::Unknown,
];

async fn exec(pool: &StoragePool, sql: String) {
    let result = match pool {
        StoragePool::Sqlite(p) => sqlx::raw_sql(sqlx::AssertSqlSafe(sql.clone()))
            .execute(p)
            .await
            .map(drop),
        StoragePool::Postgres(p) => sqlx::raw_sql(sqlx::AssertSqlSafe(sql.clone()))
            .execute(p)
            .await
            .map(drop),
    };
    result.unwrap_or_else(|error| panic!("{sql}: {error}"));
}

fn zero_blob(pool: &StoragePool) -> &'static str {
    match pool {
        StoragePool::Sqlite(_) => "X'00'",
        StoragePool::Postgres(_) => "'\\x00'::bytea",
    }
}

async fn check_tamper(pool: &StoragePool, tamper: Tamper, ups: &[i64]) {
    let latest = *ups.last().expect("embedded migrations");
    let (first, second) = (ups[0], ups[1]);
    let blob = zero_blob(pool);
    let needle = match tamper {
        Tamper::Nothing => None,
        Tamper::Checksum => {
            exec(
                pool,
                format!("UPDATE _sqlx_migrations SET checksum = {blob} WHERE version = {first}"),
            )
            .await;
            Some("checksum mismatch")
        }
        Tamper::Failed => {
            exec(
                pool,
                format!("UPDATE _sqlx_migrations SET success = FALSE WHERE version = {first}"),
            )
            .await;
            Some("recorded as failed")
        }
        Tamper::Gap => {
            exec(
                pool,
                format!("DELETE FROM _sqlx_migrations WHERE version = {second}"),
            )
            .await;
            Some("not a prefix")
        }
        Tamper::Unknown => {
            exec(
                pool,
                format!(
                    "INSERT INTO _sqlx_migrations \
                     (version, description, success, checksum, execution_time) \
                     VALUES ({}, 'newer build', TRUE, {blob}, 0)",
                    latest + 1
                ),
            )
            .await;
            Some("unknown to this build")
        }
    };
    let history = migration_history(pool).await;
    match (needle, history) {
        (None, Ok(history)) => assert_eq!(
            history,
            MigrationHistory::Pending {
                applied: ups[..ups.len() - 1].to_vec(),
                pending: vec![latest],
            }
        ),
        (Some(needle), Err(StorageError::Migration(detail))) => {
            assert!(detail.contains(needle), "{tamper:?}: {detail}");
            // The exact check used by recent-entries reports the same drift,
            // not "1 migration(s) pending".
            let exact = ensure_migration_state_exact(pool)
                .await
                .expect_err("exact check")
                .to_string();
            assert!(exact.contains(needle), "{tamper:?}: {exact}");
        }
        (needle, other) => panic!("{tamper:?}: expected {needle:?}, got {other:?}"),
    }
}

#[tokio::test]
async fn sqlite_history_is_validated_before_pending_is_reported() {
    let migrator = sqlx::migrate!("../../migrations/sqlite");
    let ups = up_versions(&migrator);
    for tamper in TAMPERS {
        let raw = sqlite_memory_pool().await;
        migrator
            .run_to(ups[ups.len() - 2], &raw)
            .await
            .expect("partial migrations");
        check_tamper(&StoragePool::Sqlite(raw), tamper, &ups).await;
    }
}

#[tokio::test]
async fn sqlite_missing_history_table_is_an_empty_database() {
    let ups = up_versions(&sqlx::migrate!("../../migrations/sqlite"));
    let pool = StoragePool::Sqlite(sqlite_memory_pool().await);
    assert_eq!(
        migration_history(&pool).await.expect("history"),
        MigrationHistory::Pending {
            applied: Vec::new(),
            pending: ups,
        }
    );
    assert!(
        applied_migration_versions(&pool)
            .await
            .expect("applied")
            .is_empty()
    );
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_history_is_validated_before_pending_is_reported() {
    let migrator = sqlx::migrate!("../../migrations/postgres");
    let ups = up_versions(&migrator);
    for tamper in TAMPERS {
        let ctx = common::pg::make_pg_test_pool().await;
        migrator
            .undo(ctx.pg_pool(), ups[ups.len() - 2])
            .await
            .expect("undo the latest migration");
        check_tamper(ctx.storage_pool(), tamper, &ups).await;
        ctx.cleanup().await;
    }
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_missing_history_table_is_an_empty_database_but_a_permission_error_is_not() {
    let ctx = common::pg::make_pg_test_pool().await;
    let ups = up_versions(&sqlx::migrate!("../../migrations/postgres"));

    // A role that may use the schema but not read the history table. The
    // error ("permission denied for table _sqlx_migrations", SQLSTATE 42501)
    // names the table, so a message match would fold it into "empty".
    let role = format!("nopriv_{}", ctx.schema());
    exec(ctx.storage_pool(), format!("CREATE ROLE {role} NOLOGIN")).await;
    exec(
        ctx.storage_pool(),
        format!("GRANT USAGE ON SCHEMA \"{}\" TO {role}", ctx.schema()),
    )
    .await;
    let options = ctx
        .pg_pool()
        .connect_options()
        .as_ref()
        .clone()
        .options([("role", role.as_str())]);
    let restricted = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("connect as the restricted role");
    let restricted_pool = StoragePool::Postgres(restricted.clone());
    let history = migration_history(&restricted_pool).await;
    assert!(
        !matches!(history, Ok(_) | Err(StorageError::Migration(_))),
        "a permission error is neither an empty database nor drift: {history:?}"
    );
    let applied = applied_migration_versions(&restricted_pool).await;
    assert!(applied.is_err(), "{applied:?}");
    restricted.close().await;

    // No table at all: the empty prefix, everything pending.
    exec(
        ctx.storage_pool(),
        "DROP TABLE _sqlx_migrations".to_string(),
    )
    .await;
    assert_eq!(
        migration_history(ctx.storage_pool())
            .await
            .expect("history"),
        MigrationHistory::Pending {
            applied: Vec::new(),
            pending: ups,
        }
    );
    exec(
        ctx.storage_pool(),
        format!("REVOKE ALL ON SCHEMA \"{}\" FROM {role}", ctx.schema()),
    )
    .await;
    exec(ctx.storage_pool(), format!("DROP ROLE {role}")).await;
    ctx.cleanup().await;
}

async fn assert_table_exists_by_catalog(pool: &StoragePool) {
    assert!(
        table_exists(pool, "_sqlx_migrations")
            .await
            .expect("catalog")
    );
    assert!(table_exists(pool, "reindex_jobs").await.expect("catalog"));
    assert!(!table_exists(pool, "no_such_table").await.expect("catalog"));
}

#[tokio::test]
async fn sqlite_table_exists_asks_the_catalog() {
    let pool = StoragePool::Sqlite(sqlite_memory_pool().await);
    assert!(!table_exists(&pool, "reindex_jobs").await.expect("catalog"));
    run_migrations(&pool).await.expect("migrations");
    assert_table_exists_by_catalog(&pool).await;
}

/// The per-test schema is reached through `search_path`, as in production
/// with an unqualified name; `to_regclass` resolves it the same way.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_table_exists_asks_the_catalog_through_search_path() {
    let ctx = common::pg::make_pg_test_pool().await;
    assert_table_exists_by_catalog(ctx.storage_pool()).await;
    exec(
        ctx.storage_pool(),
        "DROP TABLE reindex_jobs CASCADE".to_string(),
    )
    .await;
    assert!(
        !table_exists(ctx.storage_pool(), "reindex_jobs")
            .await
            .expect("catalog")
    );
    ctx.cleanup().await;
}
