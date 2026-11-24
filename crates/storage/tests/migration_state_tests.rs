//! DR-S1: the pieces `migrate check` is built from, on both dialects.
//!
//! - `pending_migration_versions` lists embedded **up** versions only, each
//!   once (reversible migrations embed an up and a down script per version);
//! - `ensure_migration_state_exact` rejects what sqlx would reject when a
//!   writer opens the database although nothing is pending: a checksum
//!   mismatch and a version this build does not know.
//!
//! Versions are derived from the embedded migrator, never hard-coded, so a
//! new migration does not invalidate the tests.

mod common;

use rss_ai_news_storage::{
    StoragePool, applied_migration_versions, embedded_migration_versions,
    ensure_migration_state_exact, pending_migration_versions, run_migrations,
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
    assert_drift(&pool, "length mismatch").await;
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
    assert_drift(ctx.storage_pool(), "length mismatch").await;
    ctx.cleanup().await;
}
