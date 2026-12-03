//! R22 (X1): the PostgreSQL identity `database-identity` prints, on a real
//! server (testcontainers PG 16).

mod common;

use common::pg::make_pg_test_pool;
use rss_ai_news_storage::{OpenedDatabase, POSTGRES_IDENTITY_SQL, StoragePool, opened_database};

async fn token_of(pool: &StoragePool) -> String {
    match opened_database(pool).await.expect("identity") {
        OpenedDatabase::Postgres { token } => token,
        other => panic!("{other:?}"),
    }
}

/// Lower-case hex of the UTF-8 bytes, as `encode(convert_to(…, 'UTF8'), 'hex')`.
fn hex(name: &str) -> String {
    name.bytes().map(|byte| format!("{byte:02x}")).collect()
}

async fn counts(pool: &sqlx::PgPool) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM rule_versions), (SELECT COUNT(*) FROM _sqlx_migrations)",
    )
    .fetch_one(pool)
    .await
    .expect("counts")
}

/// R22 (X1): through the read-only pool the token equals the same SQL run
/// directly, and it is `postgres|<hex of the name>|<the database's oid>|…`;
/// nothing is written (`rule_versions`, `_sqlx_migrations` unchanged). A
/// different database on the same server gives a different token.
#[tokio::test]
#[ignore = "需要 docker daemon；CI / 本地手跑加 --include-ignored"]
async fn the_postgres_token_is_the_identity_sql_and_names_the_database() {
    let ctx = make_pg_test_pool().await;
    let before = counts(ctx.pg_pool()).await;
    let read_only = ctx.read_only_storage_pool().await;

    let token = token_of(&read_only).await;

    let direct: String = sqlx::query_scalar(POSTGRES_IDENTITY_SQL)
        .fetch_one(ctx.pg_pool())
        .await
        .expect("direct");
    assert_eq!(token, direct);
    let (name, oid): (String, i64) = sqlx::query_as(
        "SELECT current_database()::text, oid::bigint FROM pg_database \
         WHERE datname = current_database()",
    )
    .fetch_one(ctx.pg_pool())
    .await
    .expect("name and oid");
    let prefix = format!("postgres|{}|{oid}|", hex(&name));
    assert!(token.starts_with(&prefix), "{token} / {prefix}");
    assert!(token.is_ascii() && !token.contains('\n'), "{token:?}");
    assert_eq!(counts(ctx.pg_pool()).await, before, "nothing written");

    let other = format!("identity_other_{}", std::process::id());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{other}\"")))
        .execute(ctx.pg_pool())
        .await
        .expect("create the other database");
    let url = ctx
        .database_url()
        .replacen("/postgres?", &format!("/{other}?"), 1);
    assert_ne!(url, ctx.database_url());
    let other_pool = StoragePool::build_read_only(&url, 5_000)
        .await
        .expect("open the other database");
    let other_token = token_of(&other_pool).await;
    assert_ne!(other_token, token);
    assert!(
        other_token.starts_with(&format!("postgres|{}|", hex(&other))),
        "{other_token}"
    );
    if let StoragePool::Postgres(pool) = other_pool {
        pool.close().await;
    }
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{other}\"")))
        .execute(ctx.pg_pool())
        .await
        .expect("drop the other database");
}
