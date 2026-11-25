//! DR-S6b: one-time repair of historical `publish_skipped` articles, on both
//! dialects.
//!
//! Before DR-S6 a filtering result that completed first made the article
//! `publish_skipped` and a later kept result could not lift it. The repair
//! re-derives those articles from their existing results: scoped to one
//! category and the creation window, threshold = the category's effective
//! `min_importance_score`. Nothing without a kept result, and nothing
//! `published` or `retired`, changes.

mod common;

use rss_ai_news_storage::{
    ArticleAiResultRepo, ArticleAiResultRepository, RepairPublishSkippedOutcome,
    RepairPublishSkippedRequest, StoragePool,
};
use time::{Duration, OffsetDateTime};

const THRESHOLD: i32 = 50;

/// | article | category | state            | results                        | expected          |
/// |---------|----------|------------------|--------------------------------|-------------------|
/// | 9301    | cat_a    | publish_skipped  | filtered + kept 95             | ready_for_publish |
/// | 9302    | cat_a    | publish_skipped  | filtered + kept 10             | ai_done           |
/// | 9303    | cat_a    | publish_skipped  | kept, no score                 | ai_done           |
/// | 9304    | cat_a    | publish_skipped  | filtered only                  | publish_skipped   |
/// | 9305    | cat_a    | publish_skipped  | succeeded, keep_decision NULL  | publish_skipped   |
/// | 9306    | cat_a    | published        | kept 95                        | published         |
/// | 9307    | cat_a    | retired          | kept 95                        | retired           |
/// | 9308    | cat_b    | publish_skipped  | kept 95                        | publish_skipped   |
/// | 9309    | cat_a    | publish_skipped  | kept 95, created 2020          | (outside window)  |
/// | 9310    | cat_a    | publish_skipped  | kept exactly 50                | ready_for_publish |
/// | 9311    | cat_a    | publish_skipped  | running task only              | publish_skipped   |
const SEED: &str = "
INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status)
VALUES (9001, 'config', 'dr-s6b-config', 'c', 'dr-s6b-config-sha', 'superseded'),
       (9002, 'extractor', 'dr-s6b-extractor', 'e', 'dr-s6b-extractor-sha', 'superseded'),
       (9003, 'prompt', 'dr-s6b-prompt', 'p', 'dr-s6b-prompt-sha', 'superseded'),
       (9004, 'ai_output_schema', 'dr-s6b-schema', 's', 'dr-s6b-schema-sha', 'superseded');
INSERT INTO feed_sources (id, category_key, source_key, display_name, feed_url, feed_kind, config_version)
VALUES (9101, 'cat_a', 'src-a', 'A', 'https://example.test/a.xml', 'rss', 9001),
       (9102, 'cat_b', 'src-b', 'B', 'https://example.test/b.xml', 'rss', 9001);
INSERT INTO feed_entries (id, source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
                          discovered_at, state, dedup_decision)
VALUES (9201, 9101, 'e1', 'https://example.test/1', 'lh-1', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9202, 9101, 'e2', 'https://example.test/2', 'lh-2', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9203, 9101, 'e3', 'https://example.test/3', 'lh-3', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9204, 9101, 'e4', 'https://example.test/4', 'lh-4', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9205, 9101, 'e5', 'https://example.test/5', 'lh-5', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9206, 9101, 'e6', 'https://example.test/6', 'lh-6', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9207, 9101, 'e7', 'https://example.test/7', 'lh-7', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9208, 9102, 'e8', 'https://example.test/8', 'lh-8', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9209, 9101, 'e9', 'https://example.test/9', 'lh-9', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9210, 9101, 'e10', 'https://example.test/10', 'lh-10', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9211, 9101, 'e11', 'https://example.test/11', 'lh-11', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh');
INSERT INTO articles (id, content_hash, canonical_link, title, body_text, extractor_strategy,
                      extractor_version, content_quality, origin_feed_entry_id, state)
VALUES (9301, 'r-1', 'https://example.test/1', 't', 'b', 'readability', 9002, 'high', 9201, 'publish_skipped'),
       (9302, 'r-2', 'https://example.test/2', 't', 'b', 'readability', 9002, 'high', 9202, 'publish_skipped'),
       (9303, 'r-3', 'https://example.test/3', 't', 'b', 'readability', 9002, 'high', 9203, 'publish_skipped'),
       (9304, 'r-4', 'https://example.test/4', 't', 'b', 'readability', 9002, 'high', 9204, 'publish_skipped'),
       (9305, 'r-5', 'https://example.test/5', 't', 'b', 'readability', 9002, 'high', 9205, 'publish_skipped'),
       (9306, 'r-6', 'https://example.test/6', 't', 'b', 'readability', 9002, 'high', 9206, 'published'),
       (9307, 'r-7', 'https://example.test/7', 't', 'b', 'readability', 9002, 'high', 9207, 'retired'),
       (9308, 'r-8', 'https://example.test/8', 't', 'b', 'readability', 9002, 'high', 9208, 'publish_skipped'),
       (9309, 'r-9', 'https://example.test/9', 't', 'b', 'readability', 9002, 'high', 9209, 'publish_skipped'),
       (9310, 'r-10', 'https://example.test/10', 't', 'b', 'readability', 9002, 'high', 9210, 'publish_skipped'),
       (9311, 'r-11', 'https://example.test/11', 't', 'b', 'readability', 9002, 'high', 9211, 'publish_skipped');
UPDATE articles SET created_at = '2020-01-01 00:00:00' WHERE id = 9309;
INSERT INTO article_ai_results (article_id, prompt_version, output_schema_version, model_id,
                                state, keep_decision, importance_score)
VALUES (9301, 9003, 9004, 'original', 'filtered', 0, NULL),
       (9301, 9003, 9004, 'backfill', 'succeeded', 1, 95),
       (9302, 9003, 9004, 'original', 'filtered', 0, NULL),
       (9302, 9003, 9004, 'backfill', 'succeeded', 1, 10),
       (9303, 9003, 9004, 'original', 'succeeded', 1, NULL),
       (9304, 9003, 9004, 'original', 'filtered', 0, NULL),
       (9305, 9003, 9004, 'original', 'succeeded', NULL, 80),
       (9306, 9003, 9004, 'original', 'succeeded', 1, 95),
       (9307, 9003, 9004, 'original', 'succeeded', 1, 95),
       (9308, 9003, 9004, 'original', 'succeeded', 1, 95),
       (9309, 9003, 9004, 'original', 'succeeded', 1, 95),
       (9310, 9003, 9004, 'original', 'succeeded', 1, 50),
       (9311, 9003, 9004, 'original', 'running', NULL, NULL);
";

async fn seed(pool: &StoragePool) {
    match pool {
        StoragePool::Sqlite(p) => sqlx::raw_sql(SEED).execute(p).await.map(drop),
        StoragePool::Postgres(p) => sqlx::raw_sql(SEED).execute(p).await.map(drop),
    }
    .expect("seed");
}

async fn states(pool: &StoragePool) -> Vec<(i64, String)> {
    let sql = "SELECT id, state FROM articles ORDER BY id";
    match pool {
        StoragePool::Sqlite(p) => sqlx::query_as(sql).fetch_all(p).await,
        StoragePool::Postgres(p) => sqlx::query_as(sql).fetch_all(p).await,
    }
    .expect("states")
}

fn request(category: &str, date_from: Option<OffsetDateTime>) -> RepairPublishSkippedRequest {
    RepairPublishSkippedRequest {
        category_key: category.to_string(),
        date_from,
        date_to: None,
        min_importance_score: THRESHOLD,
        now: OffsetDateTime::now_utc(),
    }
}

async fn repair_rederives_only_provable_rows(pool: &StoragePool) {
    let repo = ArticleAiResultRepo::new_with_storage(pool.clone());
    let yesterday = OffsetDateTime::now_utc() - Duration::days(1);

    let outcome = repo
        .repair_publish_skipped(&request("cat_a", Some(yesterday)))
        .await
        .expect("repair");
    assert_eq!(
        outcome,
        RepairPublishSkippedOutcome {
            examined: 7, // 9301-9305, 9310, 9311 (9309 is outside the window)
            to_ready_for_publish: 2,
            to_ai_done: 2,
        }
    );
    let expected = [
        (9301, "ready_for_publish"),
        (9302, "ai_done"),
        (9303, "ai_done"),
        (9304, "publish_skipped"),
        (9305, "publish_skipped"),
        (9306, "published"),
        (9307, "retired"),
        (9308, "publish_skipped"),
        (9309, "publish_skipped"),
        (9310, "ready_for_publish"),
        (9311, "publish_skipped"),
    ];
    let expected: Vec<(i64, String)> = expected
        .iter()
        .map(|(id, state)| (*id, (*state).to_string()))
        .collect();
    assert_eq!(states(pool).await, expected);

    // Idempotent: a second run changes nothing.
    let again = repo
        .repair_publish_skipped(&request("cat_a", Some(yesterday)))
        .await
        .expect("repair again");
    assert_eq!(
        again,
        RepairPublishSkippedOutcome {
            examined: 3,
            to_ready_for_publish: 0,
            to_ai_done: 0,
        }
    );

    // Without a window the old 9309 is in scope; cat_b stays out of it.
    let unbounded = repo
        .repair_publish_skipped(&request("cat_a", None))
        .await
        .expect("repair unbounded");
    assert_eq!(unbounded.to_ready_for_publish, 1);
    let after = states(pool).await;
    assert!(after.contains(&(9309, "ready_for_publish".to_string())));
    assert!(after.contains(&(9308, "publish_skipped".to_string())));
}

/// DR-R8-3: a kept result without a score is not a score. Even with a
/// threshold of 0 (a valid config) it leaves the article `ai_done`, as a
/// success release does: selection never picks a NULL score, so `ready`
/// would strand the article (before, the repair counted it as 0).
async fn a_missing_score_never_makes_an_article_ready(pool: &StoragePool) {
    let outcome = ArticleAiResultRepo::new_with_storage(pool.clone())
        .repair_publish_skipped(&RepairPublishSkippedRequest {
            min_importance_score: 0,
            ..request("cat_a", None)
        })
        .await
        .expect("repair");
    // 9301, 9302, 9309, 9310 reach 0; 9303 has no score.
    assert_eq!(
        (outcome.to_ready_for_publish, outcome.to_ai_done),
        (4, 1),
        "{outcome:?}"
    );
    assert!(states(pool).await.contains(&(9303, "ai_done".to_string())));
}

#[tokio::test]
async fn sqlite_a_missing_score_never_makes_an_article_ready() {
    let (_dir, raw) = common::make_test_pool().await;
    let pool = StoragePool::Sqlite(raw);
    seed(&pool).await;
    a_missing_score_never_makes_an_article_ready(&pool).await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_a_missing_score_never_makes_an_article_ready() {
    let ctx = common::pg::make_pg_test_pool().await;
    seed(ctx.storage_pool()).await;
    a_missing_score_never_makes_an_article_ready(ctx.storage_pool()).await;
    ctx.cleanup().await;
}

#[tokio::test]
async fn sqlite_repair_rederives_only_provable_rows() {
    let (_dir, raw) = common::make_test_pool().await;
    let pool = StoragePool::Sqlite(raw);
    seed(&pool).await;
    repair_rederives_only_provable_rows(&pool).await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_repair_rederives_only_provable_rows() {
    let ctx = common::pg::make_pg_test_pool().await;
    seed(ctx.storage_pool()).await;
    repair_rederives_only_provable_rows(ctx.storage_pool()).await;
    ctx.cleanup().await;
}
