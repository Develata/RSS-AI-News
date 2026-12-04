//! DR-R8-3: a kept result with a NULL importance score is never promoted to
//! `ready_for_publish`; the article stays `ai_done`. Selection never picks a
//! NULL score (unchanged), so the live transition, the R2-S3 reconcile and
//! the `--repair-publish-skipped` repair now agree with it: after them,
//! every `ready_for_publish` article is one selection can pick. Both
//! dialects, threshold 0 (a valid config, where "NULL counts as 0" used to
//! promote).

mod common;

use std::num::NonZeroU32;

use rss_ai_news_storage::{
    AiCompleteArticleAdvance, AiSuccessOutcome, ArticleAiResultRepo, ArticleAiResultRepository,
    NewAiResult, PublishItemRepo, PublishItemRepository, RepairPublishSkippedRequest, StoragePool,
};
use time::{Duration, OffsetDateTime};

const THRESHOLD: i32 = 0;

/// | article | before            | results                                   | step               | expected          |
/// |---------|-------------------|-------------------------------------------|--------------------|-------------------|
/// | 9301    | ai_pending        | m1 running                                | release kept NULL  | ai_done           |
/// | 9302    | ai_done           | old kept NULL; m1 running                 | release kept 0     | ready_for_publish |
/// | 9303    | publish_skipped   | old filtered; m1 running                  | release kept NULL  | ai_done           |
/// | 9304    | persisted         | m1 filtered; other kept NULL              | reconcile (m1)     | ai_done           |
/// | 9305    | persisted         | m1 filtered; other kept NULL, kept 0      | reconcile (m1)     | ready_for_publish |
/// | 9306    | publish_skipped   | kept NULL                                 | repair             | ai_done           |
/// | 9307    | publish_skipped   | kept NULL, kept 0                         | repair             | ready_for_publish |
/// | 9308    | publish_skipped   | kept 40                                   | repair             | ready_for_publish |
const SEED: &str = "
INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status)
VALUES (9001, 'config', 'r8-3-config', 'c', 'r8-3-config-sha', 'superseded'),
       (9002, 'extractor', 'r8-3-extractor', 'e', 'r8-3-extractor-sha', 'superseded'),
       (9003, 'prompt', 'r8-3-prompt', 'p', 'r8-3-prompt-sha', 'superseded'),
       (9004, 'ai_output_schema', 'r8-3-schema', 's', 'r8-3-schema-sha', 'superseded');
INSERT INTO feed_sources (id, category_key, source_key, display_name, feed_url, feed_kind, config_version)
VALUES (9101, 'cat_a', 'src-a', 'A', 'https://example.test/a.xml', 'rss', 9001);
INSERT INTO feed_entries (id, source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
                          discovered_at, state, dedup_decision)
VALUES (9201, 9101, 'e1', 'https://example.test/1', 'lh-1', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9202, 9101, 'e2', 'https://example.test/2', 'lh-2', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9203, 9101, 'e3', 'https://example.test/3', 'lh-3', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9204, 9101, 'e4', 'https://example.test/4', 'lh-4', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9205, 9101, 'e5', 'https://example.test/5', 'lh-5', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9206, 9101, 'e6', 'https://example.test/6', 'lh-6', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9207, 9101, 'e7', 'https://example.test/7', 'lh-7', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9208, 9101, 'e8', 'https://example.test/8', 'lh-8', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh');
INSERT INTO articles (id, content_hash, canonical_link, title, body_text, extractor_strategy,
                      extractor_version, content_quality, origin_feed_entry_id, state)
VALUES (9301, 'n-1', 'https://example.test/1', 't', 'b', 'readability', 9002, 'high', 9201, 'ai_pending'),
       (9302, 'n-2', 'https://example.test/2', 't', 'b', 'readability', 9002, 'high', 9202, 'ai_done'),
       (9303, 'n-3', 'https://example.test/3', 't', 'b', 'readability', 9002, 'high', 9203, 'publish_skipped'),
       (9304, 'n-4', 'https://example.test/4', 't', 'b', 'readability', 9002, 'high', 9204, 'persisted'),
       (9305, 'n-5', 'https://example.test/5', 't', 'b', 'readability', 9002, 'high', 9205, 'persisted'),
       (9306, 'n-6', 'https://example.test/6', 't', 'b', 'readability', 9002, 'high', 9206, 'publish_skipped'),
       (9307, 'n-7', 'https://example.test/7', 't', 'b', 'readability', 9002, 'high', 9207, 'publish_skipped'),
       (9308, 'n-8', 'https://example.test/8', 't', 'b', 'readability', 9002, 'high', 9208, 'publish_skipped');
INSERT INTO article_ai_results (article_id, prompt_version, output_schema_version, model_id,
                                state, keep_decision, importance_score, lease_owner, lease_expires_at)
VALUES (9301, 9003, 9004, 'm1', 'running', NULL, NULL, 'o', '2099-01-01T00:00:00Z'),
       (9302, 9003, 9004, 'old', 'succeeded', 1, NULL, NULL, NULL),
       (9302, 9003, 9004, 'm1', 'running', NULL, NULL, 'o', '2099-01-01T00:00:00Z'),
       (9303, 9003, 9004, 'old', 'filtered', 0, NULL, NULL, NULL),
       (9303, 9003, 9004, 'm1', 'running', NULL, NULL, 'o', '2099-01-01T00:00:00Z'),
       (9304, 9003, 9004, 'm1', 'filtered', 0, NULL, NULL, NULL),
       (9304, 9003, 9004, 'other', 'succeeded', 1, NULL, NULL, NULL),
       (9305, 9003, 9004, 'm1', 'filtered', 0, NULL, NULL, NULL),
       (9305, 9003, 9004, 'other', 'succeeded', 1, NULL, NULL, NULL),
       (9305, 9003, 9004, 'other2', 'succeeded', 1, 0, NULL, NULL),
       (9306, 9003, 9004, 'old', 'succeeded', 1, NULL, NULL, NULL),
       (9307, 9003, 9004, 'old', 'succeeded', 1, NULL, NULL, NULL),
       (9307, 9003, 9004, 'old2', 'succeeded', 1, 0, NULL, NULL),
       (9308, 9003, 9004, 'old', 'succeeded', 1, 40, NULL, NULL);
";

async fn exec(pool: &StoragePool, sql: &str) {
    match pool {
        StoragePool::Sqlite(p) => sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(p)
            .await
            .map(drop),
        StoragePool::Postgres(p) => sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(p)
            .await
            .map(drop),
    }
    .expect(sql);
}

async fn state(pool: &StoragePool, article_id: i64) -> String {
    let sql = format!("SELECT state FROM articles WHERE id = {article_id}");
    match pool {
        StoragePool::Sqlite(p) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .fetch_one(p)
                .await
        }
        StoragePool::Postgres(p) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .fetch_one(p)
                .await
        }
    }
    .expect("article state")
}

async fn ids(pool: &StoragePool, sql: &str) -> Vec<i64> {
    match pool {
        StoragePool::Sqlite(p) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
                .fetch_all(p)
                .await
        }
        StoragePool::Postgres(p) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
                .fetch_all(p)
                .await
        }
    }
    .expect(sql)
}

async fn running_id(pool: &StoragePool, article_id: i64) -> i64 {
    ids(
        pool,
        &format!(
            "SELECT id FROM article_ai_results WHERE article_id = {article_id} AND model_id = 'm1'"
        ),
    )
    .await[0]
}

fn kept(score: Option<i32>) -> AiSuccessOutcome {
    AiSuccessOutcome {
        summary: "summary".to_string(),
        tags_json: "[]".to_string(),
        importance_score: score,
        keep_decision: Some(true),
        raw_response_artifact_id: None,
        tokens_in: None,
        tokens_out: None,
        cost_micro_usd: None,
        latency_ms: None,
    }
}

async fn release_kept(
    pool: &StoragePool,
    article_id: i64,
    score: Option<i32>,
) -> AiCompleteArticleAdvance {
    let id = running_id(pool, article_id).await;
    let outcome = ArticleAiResultRepo::new_with_storage(pool.clone())
        .release_success_and_advance_article(
            id,
            "o",
            kept(score),
            "effective",
            article_id,
            THRESHOLD,
            OffsetDateTime::now_utc(),
        )
        .await
        .expect("release");
    assert!(outcome.released);
    outcome.article_advance
}

async fn reconcile(pool: &StoragePool, article_id: i64) {
    let outcome = ArticleAiResultRepo::new_with_storage(pool.clone())
        .insert_pending_and_advance_article(
            &NewAiResult {
                article_id,
                prompt_version: 9003,
                output_schema_version: 9004,
                model_id: "m1".to_string(),
            },
            THRESHOLD,
            OffsetDateTime::now_utc(),
        )
        .await
        .expect("reconcile");
    assert!(
        outcome.ai_result_id.is_none(),
        "the m1 identity already exists"
    );
    assert!(outcome.reconciled);
}

async fn null_scores_never_become_ready_and_selection_agrees(pool: &StoragePool) {
    exec(pool, SEED).await;

    // Live transition (success release).
    assert_eq!(
        release_kept(pool, 9301, None).await,
        AiCompleteArticleAdvance::AiDone
    );
    assert_eq!(state(pool, 9301).await, "ai_done");
    assert_eq!(
        release_kept(pool, 9302, Some(0)).await,
        AiCompleteArticleAdvance::ReadyForPublish
    );
    assert_eq!(state(pool, 9302).await, "ready_for_publish");
    assert_eq!(
        release_kept(pool, 9303, None).await,
        AiCompleteArticleAdvance::AiDone
    );
    assert_eq!(state(pool, 9303).await, "ai_done");

    // R2-S3 reconcile of a still-persisted article from its other kept results.
    reconcile(pool, 9304).await;
    assert_eq!(state(pool, 9304).await, "ai_done");
    reconcile(pool, 9305).await;
    assert_eq!(state(pool, 9305).await, "ready_for_publish");

    // The repair.
    let outcome = ArticleAiResultRepo::new_with_storage(pool.clone())
        .repair_publish_skipped(&RepairPublishSkippedRequest {
            category_key: "cat_a".to_string(),
            date_from: None,
            date_to: None,
            min_importance_score: THRESHOLD,
            now: OffsetDateTime::now_utc(),
        })
        .await
        .expect("repair");
    assert_eq!(
        (
            outcome.examined,
            outcome.to_ready_for_publish,
            outcome.to_ai_done
        ),
        (3, 2, 1)
    );
    assert_eq!(state(pool, 9306).await, "ai_done");
    assert_eq!(state(pool, 9307).await, "ready_for_publish");
    assert_eq!(state(pool, 9308).await, "ready_for_publish");

    // Selection (its NULL rule unchanged) picks exactly the ready articles.
    let now = OffsetDateTime::now_utc();
    let mut selected: Vec<i64> = PublishItemRepo::new_with_storage(pool.clone())
        .select_ai_path_candidates(
            "cat_a",
            THRESHOLD,
            now - Duration::days(3650),
            now,
            NonZeroU32::new(100).expect("non-zero"),
        )
        .await
        .expect("selection")
        .into_iter()
        .map(|row| row.article_id)
        .collect();
    selected.sort_unstable();
    let ready = ids(
        pool,
        "SELECT id FROM articles WHERE state = 'ready_for_publish' ORDER BY id",
    )
    .await;
    assert_eq!(ready, vec![9302, 9305, 9307, 9308]);
    assert_eq!(
        selected, ready,
        "every ready article is selectable, and only those"
    );
}

#[tokio::test]
async fn sqlite_null_scores_never_become_ready_and_selection_agrees() {
    let (_dir, raw) = common::make_test_pool().await;
    null_scores_never_become_ready_and_selection_agrees(&StoragePool::Sqlite(raw)).await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_null_scores_never_become_ready_and_selection_agrees() {
    let ctx = common::pg::make_pg_test_pool().await;
    null_scores_never_become_ready_and_selection_agrees(ctx.storage_pool()).await;
    ctx.cleanup().await;
}

// ── DR-R9-8: reconcile reads every kept result, like the repair ────────

/// | article | results (all `succeeded`, keep = 1)  | reconciled identity | expected          |
/// |---------|--------------------------------------|---------------------|-------------------|
/// | 9401    | m1 NULL, other 90                    | m1 (the NULL one)   | ready_for_publish |
/// | 9402    | m1 90, other NULL                    | m1 (the 90 one)     | ready_for_publish |
/// | 9403    | m1 NULL                              | m1                  | ai_done           |
/// | 9404    | m1 30, other 90 (threshold 50)       | m1                  | ready_for_publish |
const SEED_R8: &str = "
INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status)
VALUES (9001, 'config', 'r9-8-config', 'c', 'r9-8-config-sha', 'superseded'),
       (9002, 'extractor', 'r9-8-extractor', 'e', 'r9-8-extractor-sha', 'superseded'),
       (9003, 'prompt', 'r9-8-prompt', 'p', 'r9-8-prompt-sha', 'superseded'),
       (9004, 'ai_output_schema', 'r9-8-schema', 's', 'r9-8-schema-sha', 'superseded');
INSERT INTO feed_sources (id, category_key, source_key, display_name, feed_url, feed_kind, config_version)
VALUES (9101, 'cat_a', 'src-a', 'A', 'https://example.test/a.xml', 'rss', 9001);
INSERT INTO feed_entries (id, source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
                          discovered_at, state, dedup_decision)
VALUES (9201, 9101, 'e1', 'https://example.test/1', 'lh-1', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9202, 9101, 'e2', 'https://example.test/2', 'lh-2', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9203, 9101, 'e3', 'https://example.test/3', 'lh-3', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9204, 9101, 'e4', 'https://example.test/4', 'lh-4', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh');
INSERT INTO articles (id, content_hash, canonical_link, title, body_text, extractor_strategy,
                      extractor_version, content_quality, origin_feed_entry_id, state)
VALUES (9401, 'r8-1', 'https://example.test/1', 't', 'b', 'readability', 9002, 'high', 9201, 'persisted'),
       (9402, 'r8-2', 'https://example.test/2', 't', 'b', 'readability', 9002, 'high', 9202, 'persisted'),
       (9403, 'r8-3', 'https://example.test/3', 't', 'b', 'readability', 9002, 'high', 9203, 'persisted'),
       (9404, 'r8-4', 'https://example.test/4', 't', 'b', 'readability', 9002, 'high', 9204, 'persisted');
INSERT INTO article_ai_results (article_id, prompt_version, output_schema_version, model_id,
                                state, keep_decision, importance_score)
VALUES (9401, 9003, 9004, 'm1', 'succeeded', 1, NULL),
       (9401, 9003, 9004, 'other', 'succeeded', 1, 90),
       (9402, 9003, 9004, 'm1', 'succeeded', 1, 90),
       (9402, 9003, 9004, 'other', 'succeeded', 1, NULL),
       (9403, 9003, 9004, 'm1', 'succeeded', 1, NULL),
       (9404, 9003, 9004, 'm1', 'succeeded', 1, 30),
       (9404, 9003, 9004, 'other', 'succeeded', 1, 90);
";

async fn reconcile_at(pool: &StoragePool, article_id: i64, threshold: i32) {
    let outcome = ArticleAiResultRepo::new_with_storage(pool.clone())
        .insert_pending_and_advance_article(
            &NewAiResult {
                article_id,
                prompt_version: 9003,
                output_schema_version: 9004,
                model_id: "m1".to_string(),
            },
            threshold,
            OffsetDateTime::now_utc(),
        )
        .await
        .expect("reconcile");
    assert!(
        outcome.ai_result_id.is_none(),
        "the m1 identity already exists"
    );
    assert!(outcome.reconciled);
}

/// R8 review SHOULD_FIX: a still-`persisted` article reconciled from a
/// finished kept identity takes the best non-NULL score over **all** its
/// succeeded kept results, as the repair does; the identity's own score
/// alone is not enough (a kept NULL next to a kept 90 is ready). A lone
/// NULL still stays `ai_done`.
async fn reconcile_takes_the_best_kept_score(pool: &StoragePool) {
    exec(pool, SEED_R8).await;
    reconcile_at(pool, 9401, THRESHOLD).await;
    assert_eq!(
        state(pool, 9401).await,
        "ready_for_publish",
        "NULL identity, other 90"
    );
    reconcile_at(pool, 9402, THRESHOLD).await;
    assert_eq!(
        state(pool, 9402).await,
        "ready_for_publish",
        "90 identity, other NULL"
    );
    reconcile_at(pool, 9403, THRESHOLD).await;
    assert_eq!(state(pool, 9403).await, "ai_done", "a lone NULL");
    reconcile_at(pool, 9404, 50).await;
    assert_eq!(
        state(pool, 9404).await,
        "ready_for_publish",
        "30 identity, other 90, threshold 50"
    );
}

#[tokio::test]
async fn sqlite_reconcile_takes_the_best_kept_score() {
    let (_dir, raw) = common::make_test_pool().await;
    reconcile_takes_the_best_kept_score(&StoragePool::Sqlite(raw)).await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_reconcile_takes_the_best_kept_score() {
    let ctx = common::pg::make_pg_test_pool().await;
    reconcile_takes_the_best_kept_score(ctx.storage_pool()).await;
    ctx.cleanup().await;
}
