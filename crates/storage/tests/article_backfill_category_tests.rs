//! DR-S7: `backfill --target ai` candidates are the selected category's
//! articles only, on both dialects.
//!
//! An article belongs to the category of its origin entry's source (the AI
//! claim's mapping). Article `X` originates in `cat_a`; a `cat_b` entry for
//! the same content was dedup-skipped onto it. `X` is `cat_a`'s alone, so a
//! `cat_b` backfill must not schedule a `cat_b` prompt for it, and a
//! `cat_a` backfill must not schedule one for `cat_b`'s article `B1`.

mod common;

use rss_ai_news_storage::{ArticleRepo, ArticleRepository, StoragePool};

/// Shared by both dialects: explicit ids, literal timestamps, no binds.
const SEED: &str = "
INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status)
VALUES (9001, 'config', 'dr-s7-config', 'c', 'dr-s7-config-sha', 'superseded'),
       (9002, 'extractor', 'dr-s7-extractor', 'e', 'dr-s7-extractor-sha', 'superseded');
INSERT INTO feed_sources (id, category_key, source_key, display_name, feed_url, feed_kind, config_version)
VALUES (9101, 'cat_a', 'src-a', 'A', 'https://example.test/a.xml', 'rss', 9001),
       (9102, 'cat_b', 'src-b', 'B', 'https://example.test/b.xml', 'rss', 9001);
INSERT INTO feed_entries (id, source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
                          discovered_at, state, dedup_decision)
VALUES (9201, 9101, 'a1', 'https://example.test/a1', 'lh-a1', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9202, 9102, 'b1', 'https://example.test/b1', 'lh-b1', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9203, 9101, 'x', 'https://example.test/x', 'lh-x', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9204, 9102, 'x-in-b', 'https://example.test/x-in-b', 'lh-x-in-b', 't', '2026-11-20T00:00:00Z', 'pending_fetch', 'fresh');
INSERT INTO articles (id, content_hash, canonical_link, title, body_text, extractor_strategy,
                      extractor_version, content_quality, origin_feed_entry_id, state)
VALUES (9301, 'dr-s7-a1', 'https://example.test/a1', 't', 'b', 'readability', 9002, 'high', 9201, 'ai_done'),
       (9302, 'dr-s7-b1', 'https://example.test/b1', 't', 'b', 'readability', 9002, 'high', 9202, 'persisted'),
       (9303, 'dr-s7-x', 'https://example.test/x', 't', 'b', 'readability', 9002, 'high', 9203, 'ready_for_publish'),
       (9304, 'dr-s7-a-retired', 'https://example.test/a-retired', 't', 'b', 'readability', 9002, 'high', 9201, 'retired');
UPDATE feed_entries SET article_id = 9301 WHERE id = 9201;
UPDATE feed_entries SET article_id = 9302 WHERE id = 9202;
UPDATE feed_entries SET article_id = 9303 WHERE id = 9203;
UPDATE feed_entries SET state = 'dedup_skipped', dedup_decision = 'hash_dup', article_id = 9303
WHERE id = 9204;
";

async fn listed(pool: &StoragePool, category: &str) -> Vec<i64> {
    let repo = ArticleRepo::new_with_storage(pool.clone());
    let mut ids = Vec::new();
    let mut after = 0;
    loop {
        // Batch size 1 also exercises the keyset cursor under the join.
        let page = repo
            .list_in_window_for_backfill(category, None, None, 1, after, Default::default())
            .await
            .expect("list");
        let Some(last) = page.last() else {
            break;
        };
        after = last.article_id;
        ids.extend(page.iter().map(|row| row.article_id));
    }
    ids
}

async fn assert_category_scoped(pool: &StoragePool) {
    assert_eq!(listed(pool, "cat_a").await, vec![9301, 9303]);
    assert_eq!(
        listed(pool, "cat_b").await,
        vec![9302],
        "the dedup-skipped cat_b entry does not make X a cat_b article"
    );
    assert!(listed(pool, "unknown").await.is_empty());
}

#[tokio::test]
async fn sqlite_backfill_candidates_are_the_selected_categorys_articles() {
    let (_dir, pool) = common::make_test_pool().await;
    sqlx::raw_sql(SEED).execute(&pool).await.expect("seed");
    assert_category_scoped(&StoragePool::Sqlite(pool)).await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_backfill_candidates_are_the_selected_categorys_articles() {
    let ctx = common::pg::make_pg_test_pool().await;
    sqlx::raw_sql(SEED)
        .execute(ctx.pg_pool())
        .await
        .expect("seed");
    assert_category_scoped(ctx.storage_pool()).await;
    ctx.cleanup().await;
}
