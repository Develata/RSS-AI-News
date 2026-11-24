//! DR-S7b: `backfill --target extract` honours `--category`, on both dialects.
//!
//! With a category only entries whose source belongs to it
//! (`feed_entries.source_id → feed_sources.category_key`) are counted, reset
//! and (with `--include-legacy-discovered`) recovered; without one every
//! category is covered, as before.

mod common;

use rss_ai_news_storage::{FeedEntryRepo, FeedEntryRepository, ResetFailedFilter, StoragePool};

/// Two categories, each with one failed and one recoverable legacy
/// `discovered` entry, plus a persisted one in `cat_a`.
const SEED: &str = "
INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status)
VALUES (9001, 'config', 'dr-s7b-config', 'c', 'dr-s7b-config-sha', 'superseded');
INSERT INTO feed_sources (id, category_key, source_key, display_name, feed_url, feed_kind, config_version)
VALUES (9101, 'cat_a', 'src-a', 'A', 'https://example.test/a.xml', 'rss', 9001),
       (9102, 'cat_b', 'src-b', 'B', 'https://example.test/b.xml', 'rss', 9001);
INSERT INTO feed_entries (id, source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
                          discovered_at, state, dedup_decision, attempt_count)
VALUES (9201, 9101, 'a-failed', 'https://example.test/a1', 'lh-a1', 't', '2026-01-01T00:00:00Z', 'failed', 'fresh', 5),
       (9202, 9101, 'a-legacy', 'https://example.test/a2', 'lh-a2', 't', '2026-01-01T00:00:00Z', 'discovered', 'fresh', 0),
       (9203, 9101, 'a-done', 'https://example.test/a3', 'lh-a3', 't', '2026-01-01T00:00:00Z', 'pending_fetch', 'fresh', 0),
       (9211, 9102, 'b-failed', 'https://example.test/b1', 'lh-b1', 't', '2026-01-01T00:00:00Z', 'failed', 'fresh', 5),
       (9212, 9102, 'b-legacy', 'https://example.test/b2', 'lh-b2', 't', '2026-01-01T00:00:00Z', 'discovered', 'fresh', 0);
";

async fn seed(pool: &StoragePool) {
    match pool {
        StoragePool::Sqlite(p) => sqlx::raw_sql(SEED).execute(p).await.map(drop),
        StoragePool::Postgres(p) => sqlx::raw_sql(SEED).execute(p).await.map(drop),
    }
    .expect("seed");
}

async fn state(pool: &StoragePool, id: i64) -> String {
    let sql = "SELECT state FROM feed_entries WHERE id = $1";
    match pool {
        StoragePool::Sqlite(p) => sqlx::query_scalar(sql).bind(id).fetch_one(p).await,
        StoragePool::Postgres(p) => sqlx::query_scalar(sql).bind(id).fetch_one(p).await,
    }
    .expect("state")
}

fn filter(category: Option<&str>) -> ResetFailedFilter {
    ResetFailedFilter {
        include_legacy_discovered: true,
        category_key: category.map(str::to_string),
        ..ResetFailedFilter::default()
    }
}

async fn extract_backfill_honours_the_category(pool: &StoragePool) {
    let repo = FeedEntryRepo::new_with_storage(pool.clone());

    let only_a = repo
        .reset_failed_in_window(&filter(Some("cat_a")))
        .await
        .expect("cat_a");
    assert_eq!(
        (
            only_a.examined,
            only_a.reset,
            only_a.discovered_reset,
            only_a.discovered_skipped
        ),
        (3, 2, 1, 0),
        "cat_a: three entries, its failed and legacy rows moved"
    );
    assert_eq!(state(pool, 9201).await, "pending_fetch");
    assert_eq!(state(pool, 9202).await, "pending_fetch");
    assert_eq!(state(pool, 9211).await, "failed", "cat_b untouched");
    assert_eq!(state(pool, 9212).await, "discovered", "cat_b untouched");

    let unknown = repo
        .reset_failed_in_window(&filter(Some("no-such-category")))
        .await
        .expect("unknown");
    assert_eq!((unknown.examined, unknown.reset), (0, 0));

    // Without a category every category is covered.
    let all = repo
        .reset_failed_in_window(&filter(None))
        .await
        .expect("all");
    assert_eq!(
        (all.examined, all.reset, all.discovered_reset),
        (5, 2, 1),
        "the remaining cat_b rows"
    );
    assert_eq!(state(pool, 9211).await, "pending_fetch");
    assert_eq!(state(pool, 9212).await, "pending_fetch");
}

#[tokio::test]
async fn sqlite_extract_backfill_honours_the_category() {
    let (_dir, raw) = common::make_test_pool().await;
    let pool = StoragePool::Sqlite(raw);
    seed(&pool).await;
    extract_backfill_honours_the_category(&pool).await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_extract_backfill_honours_the_category() {
    let ctx = common::pg::make_pg_test_pool().await;
    seed(ctx.storage_pool()).await;
    extract_backfill_honours_the_category(ctx.storage_pool()).await;
    ctx.cleanup().await;
}
