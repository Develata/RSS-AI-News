//! DR-S6: an article's state reflects its effective AI results whatever the
//! order in which its tasks complete (plan/08 §5.2), on both dialects.
//!
//! An article has two tasks (the original and a backfill under another
//! identity). When the filtering result completes first the article becomes
//! `publish_skipped`; a kept result completing later must still lift it to
//! `ready_for_publish` (score at or above the threshold) or `ai_done`
//! (below). Articles already `ready_for_publish`, `published` or `retired`
//! are never re-derived, and a further filtering result changes nothing.

mod common;

use rss_ai_news_storage::{
    AiCompleteArticleAdvance, AiSuccessOutcome, ArticleAiResultRepo, ArticleAiResultRepository,
    ClaimRequest, NewAiResult, StoragePool, lease_expires_at,
};
use time::{Duration, OffsetDateTime};

const CATEGORY: &str = "cat_s6";
const MIN_SCORE: i32 = 50;

/// One source of `CATEGORY` and articles 9301..=9306 (`persisted`), each with
/// its own origin entry. Explicit ids, literal values: shared by both dialects.
const SEED: &str = "
INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status)
VALUES (9001, 'config', 'dr-s6-config', 'c', 'dr-s6-config-sha', 'superseded'),
       (9002, 'extractor', 'dr-s6-extractor', 'e', 'dr-s6-extractor-sha', 'superseded'),
       (9003, 'prompt', 'dr-s6-prompt', 'p', 'dr-s6-prompt-sha', 'superseded'),
       (9004, 'ai_output_schema', 'dr-s6-schema', 's', 'dr-s6-schema-sha', 'superseded');
INSERT INTO feed_sources (id, category_key, source_key, display_name, feed_url, feed_kind, config_version)
VALUES (9101, 'cat_s6', 'src', 'S', 'https://example.test/s6.xml', 'rss', 9001);
INSERT INTO feed_entries (id, source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
                          discovered_at, state, dedup_decision)
VALUES (9201, 9101, 'e1', 'https://example.test/e1', 'lh-e1', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9202, 9101, 'e2', 'https://example.test/e2', 'lh-e2', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9203, 9101, 'e3', 'https://example.test/e3', 'lh-e3', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9204, 9101, 'e4', 'https://example.test/e4', 'lh-e4', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9205, 9101, 'e5', 'https://example.test/e5', 'lh-e5', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh'),
       (9206, 9101, 'e6', 'https://example.test/e6', 'lh-e6', 't', '2026-11-20T00:00:00Z', 'persisted', 'fresh');
INSERT INTO articles (id, content_hash, canonical_link, title, body_text, extractor_strategy,
                      extractor_version, content_quality, origin_feed_entry_id, state)
VALUES (9301, 'dr-s6-1', 'https://example.test/e1', 't', 'b', 'readability', 9002, 'high', 9201, 'persisted'),
       (9302, 'dr-s6-2', 'https://example.test/e2', 't', 'b', 'readability', 9002, 'high', 9202, 'persisted'),
       (9303, 'dr-s6-3', 'https://example.test/e3', 't', 'b', 'readability', 9002, 'high', 9203, 'persisted'),
       (9304, 'dr-s6-4', 'https://example.test/e4', 't', 'b', 'readability', 9002, 'high', 9204, 'persisted'),
       (9305, 'dr-s6-5', 'https://example.test/e5', 't', 'b', 'readability', 9002, 'high', 9205, 'persisted'),
       (9306, 'dr-s6-6', 'https://example.test/e6', 't', 'b', 'readability', 9002, 'high', 9206, 'persisted');
";

#[derive(Clone)]
struct Tasks {
    repo: ArticleAiResultRepo,
    owner: String,
    article_id: i64,
    /// Task ids by model id, all `running` under `owner`.
    ids: Vec<(String, i64)>,
}

impl Tasks {
    fn id(&self, model: &str) -> i64 {
        self.ids
            .iter()
            .find(|(m, _)| m == model)
            .map(|(_, id)| *id)
            .expect("task of that model")
    }

    async fn complete(
        &self,
        model: &str,
        keep: bool,
        score: Option<i32>,
    ) -> AiCompleteArticleAdvance {
        let outcome = AiSuccessOutcome {
            summary: format!("summary by {model}"),
            tags_json: "[]".to_string(),
            importance_score: score,
            keep_decision: Some(keep),
            raw_response_artifact_id: None,
            tokens_in: None,
            tokens_out: None,
            cost_micro_usd: None,
            latency_ms: None,
        };
        let release = self
            .repo
            .release_success_and_advance_article(
                self.id(model),
                &self.owner,
                outcome,
                model,
                self.article_id,
                MIN_SCORE,
                OffsetDateTime::now_utc(),
            )
            .await
            .expect("release");
        assert!(release.released, "{model} released");
        release.article_advance
    }
}

/// Inserts one pending task per model for `article_id` — the first as
/// task_gen does (moves the article to `ai_pending`), the others as
/// `backfill --target ai` does (kept although the article moved on) — and
/// claims them all.
async fn running_tasks(pool: &StoragePool, article_id: i64, models: &[&str]) -> Tasks {
    let repo = ArticleAiResultRepo::new_with_storage(pool.clone());
    let now = OffsetDateTime::now_utc();
    for (index, model) in models.iter().enumerate() {
        let item = NewAiResult {
            article_id,
            prompt_version: 9003,
            output_schema_version: 9004,
            model_id: (*model).to_string(),
        };
        let inserted = if index == 0 {
            repo.insert_pending_and_advance_article(&item, 30, now)
                .await
                .expect("task_gen insert")
        } else {
            repo.insert_backfill_pending(
                &rss_ai_news_storage::repo::ai_input::HashedInput {
                    json: "{}".into(),
                    sha256: "test".into(),
                },
                &item,
                now,
            )
            .await
            .expect("backfill insert")
        };
        assert!(inserted.ai_result_id.is_some(), "{model} inserted");
    }
    let owner = format!("worker-{article_id}");
    let claimed = repo
        .claim_pending(
            &ClaimRequest {
                owner: owner.clone(),
                now,
                lease_expires_at: lease_expires_at(now, Duration::minutes(5)),
                batch_size: 10,
                max_attempts: 3,
            },
            CATEGORY,
        )
        .await
        .expect("claim");
    assert_eq!(claimed.len(), models.len());
    Tasks {
        repo,
        owner,
        article_id,
        ids: claimed
            .into_iter()
            .map(|task| (task.model_id, task.id))
            .collect(),
    }
}

async fn article_state(pool: &StoragePool, id: i64) -> String {
    match pool {
        StoragePool::Sqlite(p) => sqlx::query_scalar("SELECT state FROM articles WHERE id = $1")
            .bind(id)
            .fetch_one(p)
            .await
            .unwrap(),
        StoragePool::Postgres(p) => sqlx::query_scalar("SELECT state FROM articles WHERE id = $1")
            .bind(id)
            .fetch_one(p)
            .await
            .unwrap(),
    }
}

async fn set_article_state(pool: &StoragePool, id: i64, state: &str) {
    let sql = "UPDATE articles SET state = $1 WHERE id = $2";
    match pool {
        StoragePool::Sqlite(p) => sqlx::query(sql)
            .bind(state)
            .bind(id)
            .execute(p)
            .await
            .map(drop),
        StoragePool::Postgres(p) => sqlx::query(sql)
            .bind(state)
            .bind(id)
            .execute(p)
            .await
            .map(drop),
    }
    .unwrap();
}

async fn seed(pool: &StoragePool) {
    match pool {
        StoragePool::Sqlite(p) => sqlx::raw_sql(SEED).execute(p).await.map(drop),
        StoragePool::Postgres(p) => sqlx::raw_sql(SEED).execute(p).await.map(drop),
    }
    .expect("seed");
}

async fn late_kept_result_corrects_publish_skipped(pool: &StoragePool) {
    // Score at or above the threshold → ready_for_publish.
    let tasks = running_tasks(pool, 9301, &["original", "backfill"]).await;
    assert_eq!(
        tasks.complete("original", false, None).await,
        AiCompleteArticleAdvance::PublishSkipped
    );
    assert_eq!(article_state(pool, 9301).await, "publish_skipped");
    assert_eq!(
        tasks.complete("backfill", true, Some(95)).await,
        AiCompleteArticleAdvance::ReadyForPublish
    );
    assert_eq!(article_state(pool, 9301).await, "ready_for_publish");

    // Below the threshold → ai_done, as when the kept result completes first.
    let tasks = running_tasks(pool, 9302, &["original", "backfill"]).await;
    tasks.complete("original", false, None).await;
    assert_eq!(
        tasks.complete("backfill", true, Some(10)).await,
        AiCompleteArticleAdvance::AiDone
    );
    assert_eq!(article_state(pool, 9302).await, "ai_done");

    // A further filtering result leaves publish_skipped as it is.
    let tasks = running_tasks(pool, 9303, &["original", "backfill"]).await;
    tasks.complete("original", false, None).await;
    assert_eq!(
        tasks.complete("backfill", false, None).await,
        AiCompleteArticleAdvance::NoChange
    );
    assert_eq!(article_state(pool, 9303).await, "publish_skipped");
}

async fn settled_articles_are_not_rederived(pool: &StoragePool) {
    // Already ready: a later low kept result does not downgrade it.
    let tasks = running_tasks(pool, 9304, &["original", "backfill"]).await;
    tasks.complete("original", true, Some(90)).await;
    assert_eq!(article_state(pool, 9304).await, "ready_for_publish");
    assert_eq!(
        tasks.complete("backfill", true, Some(10)).await,
        AiCompleteArticleAdvance::NoChange
    );
    assert_eq!(article_state(pool, 9304).await, "ready_for_publish");

    // Published and retired articles stay as they are.
    for (article, settled) in [(9305, "published"), (9306, "retired")] {
        let tasks = running_tasks(pool, article, &["late"]).await;
        set_article_state(pool, article, settled).await;
        assert_eq!(
            tasks.complete("late", true, Some(99)).await,
            AiCompleteArticleAdvance::NoChange,
            "{settled}"
        );
        assert_eq!(article_state(pool, article).await, settled);
    }
}

#[tokio::test]
async fn sqlite_late_kept_result_corrects_publish_skipped() {
    let (_dir, raw) = common::make_test_pool().await;
    let pool = StoragePool::Sqlite(raw);
    seed(&pool).await;
    late_kept_result_corrects_publish_skipped(&pool).await;
}

#[tokio::test]
async fn sqlite_settled_articles_are_not_rederived() {
    let (_dir, raw) = common::make_test_pool().await;
    let pool = StoragePool::Sqlite(raw);
    seed(&pool).await;
    settled_articles_are_not_rederived(&pool).await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_late_kept_result_corrects_publish_skipped() {
    let ctx = common::pg::make_pg_test_pool().await;
    seed(ctx.storage_pool()).await;
    late_kept_result_corrects_publish_skipped(ctx.storage_pool()).await;
    ctx.cleanup().await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_settled_articles_are_not_rederived() {
    let ctx = common::pg::make_pg_test_pool().await;
    seed(ctx.storage_pool()).await;
    settled_articles_are_not_rederived(ctx.storage_pool()).await;
    ctx.cleanup().await;
}

// ── Concurrent completion: a stale filtering result ───────────────────
// Two workers finish the two tasks of article 9301 at the same time: the
// filtering one (`original`) reads the article as `ai_pending` with no other
// succeeded result, then the kept one (`backfill`, score below the
// threshold) commits `ai_done` before the filtering one writes. The stale
// `publish_skipped` must not land: the article keeps `ai_done`.
//
// The kept completion is played by a second connection (the holder) that
// writes what its release writes — its result row `succeeded`/kept and the
// article `ai_done` — and commits at the chosen moment.

const KEPT_LOW_RESULT_SQL: &str = "UPDATE article_ai_results \
     SET state = 'succeeded', keep_decision = 1, importance_score = 10, \
         lease_owner = NULL, lease_expires_at = NULL \
     WHERE id = $1";
const KEPT_LOW_ARTICLE_SQL: &str = "UPDATE articles SET state = 'ai_done' WHERE id = $1";

/// PostgreSQL READ COMMITTED: the holder locks the article row first, so the
/// filtering release does its reads (state `ai_pending`, no other succeeded
/// result) and then waits in its article UPDATE; the holder commits the kept
/// completion; the waiting UPDATE re-evaluates its guard on the committed
/// `ai_done` row. Without the DR-S6 guard (`publish_skipped` only from
/// `ai_pending`) it matched and wrote `publish_skipped`.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_stale_filtering_result_does_not_overwrite_a_concurrent_kept_result() {
    let ctx = common::pg::make_pg_test_pool().await;
    seed(ctx.storage_pool()).await;
    let tasks = running_tasks(ctx.storage_pool(), 9301, &["original", "backfill"]).await;
    assert_eq!(article_state(ctx.storage_pool(), 9301).await, "ai_pending");

    let mut holder = ctx.pg_pool().begin().await.expect("holder tx");
    sqlx::query("SELECT id FROM articles WHERE id = $1 FOR UPDATE")
        .bind(9301_i64)
        .execute(&mut *holder)
        .await
        .expect("lock the article row");

    let filtering = tokio::spawn({
        let tasks = tasks.clone();
        async move { tasks.complete("original", false, None).await }
    });
    wait_for_article_update_to_block(ctx.pg_pool()).await;

    sqlx::query(KEPT_LOW_RESULT_SQL)
        .bind(tasks.id("backfill"))
        .execute(&mut *holder)
        .await
        .expect("kept result");
    sqlx::query(KEPT_LOW_ARTICLE_SQL)
        .bind(9301_i64)
        .execute(&mut *holder)
        .await
        .expect("kept article state");
    holder.commit().await.expect("kept completion commits");

    let advance = filtering.await.expect("filtering release task");
    assert_eq!(advance, AiCompleteArticleAdvance::NoChange);
    assert_eq!(article_state(ctx.storage_pool(), 9301).await, "ai_done");
    ctx.cleanup().await;
}

/// Polls until some backend waits on a lock inside an `UPDATE articles`.
async fn wait_for_article_update_to_block(pool: &sqlx::PgPool) {
    for _ in 0..500 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock' \
               AND query LIKE '%UPDATE articles%'",
        )
        .fetch_one(pool)
        .await
        .expect("pg_stat_activity");
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the filtering release never blocked on the article row");
}

/// SQLite gives the same answer: the holder's first write takes the
/// database write lock, so the filtering release (whose first statement is
/// its own result row UPDATE) waits until the kept completion has committed,
/// then reads `ai_done` and another succeeded result and leaves the article.
#[tokio::test]
async fn sqlite_stale_filtering_result_does_not_overwrite_a_concurrent_kept_result() {
    let (_dir, raw) = common::make_test_pool_with_connections(2).await;
    let pool = StoragePool::Sqlite(raw.clone());
    seed(&pool).await;
    let tasks = running_tasks(&pool, 9301, &["original", "backfill"]).await;

    let mut holder = raw.begin().await.expect("holder tx");
    sqlx::query(KEPT_LOW_RESULT_SQL)
        .bind(tasks.id("backfill"))
        .execute(&mut *holder)
        .await
        .expect("kept result takes the write lock");

    let filtering = tokio::spawn({
        let tasks = tasks.clone();
        async move { tasks.complete("original", false, None).await }
    });
    // Let the filtering release start and wait on the write lock.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!filtering.is_finished(), "it waits for the holder's commit");

    sqlx::query(KEPT_LOW_ARTICLE_SQL)
        .bind(9301_i64)
        .execute(&mut *holder)
        .await
        .expect("kept article state");
    holder.commit().await.expect("kept completion commits");

    let advance = filtering.await.expect("filtering release task");
    assert_eq!(advance, AiCompleteArticleAdvance::NoChange);
    assert_eq!(article_state(&pool, 9301).await, "ai_done");
}
