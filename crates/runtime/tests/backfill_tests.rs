//! W9c — backfill flow（extract / ai）端到端单测。
//!
//!   - `--target extract`：把时间窗内 Failed/FallbackPersisted 的 feed_entries
//!     重置回 PendingFetch，不动 Persisted 行。
//!   - `--target ai`：新建 prompt_version 行 + 为候选 articles 批量插入 pending
//!     ai 任务（不改 article.state，ON CONFLICT 去重），分页覆盖全集。

mod common;

use std::sync::Arc;

use rss_ai_news_runtime::{BackfillAiOptions, BackfillExtractOptions, BackfillFlow};
use sqlx::SqlitePool;
use time::{Duration, OffsetDateTime};

#[tokio::test]
async fn backfill_extract_resets_failed_entries_in_window() {
    let (_dir, pool) = common::make_test_pool().await;
    seed_failed_entry(&pool, "failed", OffsetDateTime::now_utc()).await;
    let summary = backfill(&pool)
        .extract(BackfillExtractOptions {
            date_from: None,
            date_to: None,
            ..BackfillExtractOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(summary.reset, 1);
}

/// DR-S4: legacy `discovered` entries are recovered only with
/// `include_legacy_discovered`; a routine extract backfill leaves them.
#[tokio::test]
async fn backfill_extract_recovers_legacy_discovered_entries_only_when_asked() {
    let (_dir, pool) = common::make_test_pool().await;
    seed_failed_entry(&pool, "discovered", OffsetDateTime::now_utc()).await;
    let routine = backfill(&pool)
        .extract(BackfillExtractOptions::default())
        .await
        .unwrap();
    assert_eq!(
        (
            routine.reset,
            routine.discovered_reset,
            routine.discovered_skipped
        ),
        (0, 0, 1)
    );
    assert_eq!(entry_states(&pool).await, vec!["discovered".to_string()]);

    let asked = backfill(&pool)
        .extract(BackfillExtractOptions {
            include_legacy_discovered: true,
            ..BackfillExtractOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(
        (
            asked.reset,
            asked.discovered_reset,
            asked.discovered_skipped
        ),
        (1, 1, 0)
    );
    assert_eq!(entry_states(&pool).await, vec!["pending_fetch".to_string()]);
}

async fn entry_states(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT state FROM feed_entries ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn backfill_extract_does_not_touch_persisted_entries() {
    let (_dir, pool) = common::make_test_pool().await;
    seed_failed_entry(&pool, "persisted", OffsetDateTime::now_utc()).await;
    let summary = backfill(&pool)
        .extract(BackfillExtractOptions {
            date_from: None,
            date_to: None,
            ..BackfillExtractOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(summary.examined, 1);
    assert_eq!(summary.reset, 0);
}

#[tokio::test]
async fn backfill_extract_with_no_window_resets_all_failed() {
    let (_dir, pool) = common::make_test_pool().await;
    seed_failed_entry(&pool, "failed", OffsetDateTime::now_utc()).await;
    seed_failed_entry(&pool, "failed", OffsetDateTime::now_utc()).await;
    let summary = backfill(&pool)
        .extract(BackfillExtractOptions {
            date_from: None,
            date_to: None,
            ..BackfillExtractOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(summary.reset, 2);
}

#[tokio::test]
async fn backfill_extract_examined_counts_window_intersection() {
    let (_dir, pool) = common::make_test_pool().await;
    let now = OffsetDateTime::now_utc();
    seed_failed_entry(&pool, "failed", now - Duration::days(3)).await;
    seed_failed_entry(&pool, "failed", now).await;
    let summary = backfill(&pool)
        .extract(BackfillExtractOptions {
            date_from: Some(now - Duration::days(1)),
            date_to: None,
            ..BackfillExtractOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(summary.examined, 1);
}

#[tokio::test]
async fn backfill_ai_creates_new_prompt_version_row() {
    let (_dir, pool) = common::make_test_pool().await;
    common::seed_persisted_article(&pool, "bf-a", "A", "body text").await;
    let summary = backfill(&pool)
        .ai(ai_opts(&pool, "prompt-a", 10).await)
        .await
        .unwrap();
    assert!(summary.new_prompt_version_id > 0);
}

#[tokio::test]
async fn backfill_ai_inserts_pending_and_advances_persisted_article() {
    // C3: a persisted article enters the AI phase with its backfilled task,
    // so the task's success can advance it (success only moves ai_pending /
    // ai_done articles).
    let (_dir, pool) = common::make_test_pool().await;
    let article = common::seed_persisted_article(&pool, "bf-b", "B", "body text").await;
    let summary = backfill(&pool)
        .ai(ai_opts(&pool, "prompt-b", 10).await)
        .await
        .unwrap();
    assert_eq!(summary.ai_tasks_inserted, 1);
    assert_eq!(article_state(&pool, article).await, "ai_pending");
}

#[tokio::test]
async fn backfill_ai_conflict_with_pending_row_advances_persisted_article() {
    let (_dir, pool) = common::make_test_pool().await;
    let article = common::seed_persisted_article(&pool, "bf-b2", "B2", "body text").await;
    let opts = ai_opts(&pool, "prompt-b2", 10).await;
    let schema = opts.output_schema_version;
    let first = backfill(&pool).ai(opts).await.unwrap();
    // Simulate a row inserted by an older build that left the article persisted.
    sqlx::query("UPDATE articles SET state = 'persisted' WHERE id = ?")
        .bind(article)
        .execute(&pool)
        .await
        .unwrap();
    let mut again = ai_opts(&pool, "prompt-b2", 10).await;
    again.output_schema_version = schema;
    let second = backfill(&pool).ai(again).await.unwrap();
    assert_eq!(first.ai_tasks_inserted, 1);
    assert_eq!(second.ai_tasks_conflict, 1);
    assert_eq!(article_state(&pool, article).await, "ai_pending");
}

#[tokio::test]
async fn backfill_ai_keeps_published_article_state() {
    let (_dir, pool) = common::make_test_pool().await;
    let article = common::seed_persisted_article(&pool, "bf-pub", "P", "body text").await;
    sqlx::query("UPDATE articles SET state = 'published' WHERE id = ?")
        .bind(article)
        .execute(&pool)
        .await
        .unwrap();
    let summary = backfill(&pool)
        .ai(ai_opts(&pool, "prompt-pub", 10).await)
        .await
        .unwrap();
    assert_eq!(summary.ai_tasks_inserted, 1);
    assert_eq!(article_state(&pool, article).await, "published");
}

#[tokio::test]
async fn backfill_ai_inserts_pending_for_ai_done_without_state_change() {
    let (_dir, pool) = common::make_test_pool().await;
    let article = common::seed_persisted_article(&pool, "bf-c", "C", "body text").await;
    sqlx::query("UPDATE articles SET state = 'ai_done' WHERE id = ?")
        .bind(article)
        .execute(&pool)
        .await
        .unwrap();
    let summary = backfill(&pool)
        .ai(ai_opts(&pool, "prompt-c", 10).await)
        .await
        .unwrap();
    assert_eq!(summary.ai_tasks_inserted, 1);
    assert_eq!(article_state(&pool, article).await, "ai_done");
}

#[tokio::test]
async fn backfill_ai_skips_already_existing_tuple() {
    let (_dir, pool) = common::make_test_pool().await;
    let article = common::seed_persisted_article(&pool, "bf-d", "D", "body text").await;
    let opts = ai_opts(&pool, "prompt-d", 10).await;
    let schema = opts.output_schema_version;
    let first = backfill(&pool).ai(opts).await.unwrap();
    sqlx::query(
        "INSERT INTO article_ai_results (article_id, prompt_version, output_schema_version, model_id, state) VALUES (?, ?, ?, 'test-model', 'pending') ON CONFLICT DO NOTHING",
    )
    .bind(article)
    .bind(first.new_prompt_version_id)
    .bind(schema)
    .execute(&pool)
    .await
    .unwrap();
    let mut second_opts = ai_opts(&pool, "prompt-d", 10).await;
    second_opts.output_schema_version = schema;
    let second = backfill(&pool).ai(second_opts).await.unwrap();
    assert_eq!(second.ai_tasks_conflict, 1);
}

#[tokio::test]
async fn backfill_ai_pagination_covers_all_articles() {
    let (_dir, pool) = common::make_test_pool().await;
    common::seed_persisted_article(&pool, "bf-e1", "E1", "body text").await;
    common::seed_persisted_article(&pool, "bf-e2", "E2", "body text").await;
    let summary = backfill(&pool)
        .ai(ai_opts(&pool, "prompt-e", 1).await)
        .await
        .unwrap();
    assert_eq!(summary.articles_scanned, 2);
}

/// DR-S7: `--category A backfill --target ai` schedules A's prompt for A's
/// articles only; B's article gets no task and keeps its state.
#[tokio::test]
async fn backfill_ai_only_schedules_the_selected_categorys_articles() {
    let (_dir, pool) = common::make_test_pool().await;
    let ours = common::seed_persisted_article(&pool, "bf-ours", "Ours", "body text").await;
    let theirs = common::seed_persisted_article_for_passthrough(
        &pool,
        "other",
        "bf-theirs",
        "Theirs",
        "body text",
    )
    .await;
    let summary = backfill(&pool)
        .ai(ai_opts(&pool, "prompt-scoped", 10).await)
        .await
        .unwrap();
    assert_eq!(summary.articles_scanned, 1);
    assert_eq!(summary.ai_tasks_inserted, 1);
    let tasks: Vec<i64> = sqlx::query_scalar(
        "SELECT article_id FROM article_ai_results WHERE prompt_version = ? ORDER BY article_id",
    )
    .bind(summary.new_prompt_version_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(tasks, vec![ours]);
    assert_eq!(article_state(&pool, ours).await, "ai_pending");
    assert_eq!(article_state(&pool, theirs).await, "persisted");
}

#[tokio::test]
async fn backfill_ai_requeues_ai_pending_article_whose_results_all_failed() {
    let (_dir, pool) = common::make_test_pool().await;
    let article = common::seed_persisted_article(&pool, "bf-recover", "R", "body text").await;
    sqlx::query("UPDATE articles SET state = 'ai_pending' WHERE id = ?")
        .bind(article)
        .execute(&pool)
        .await
        .unwrap();

    // 第一轮 backfill ai 建一条 pending 任务，随后标成 permanent_failed——模拟
    // §4.3 的停泊态：article 仍 ai_pending、既有 AiResult 全失败、自身无出口。
    let first = backfill(&pool)
        .ai(ai_opts(&pool, "prompt-old", 10).await)
        .await
        .unwrap();
    assert_eq!(first.ai_tasks_inserted, 1);
    sqlx::query(
        "UPDATE article_ai_results SET state = 'permanent_failed' WHERE article_id = ? AND prompt_version = ?",
    )
    .bind(article)
    .bind(first.new_prompt_version_id)
    .execute(&pool)
    .await
    .unwrap();

    // 唯一恢复路径：换新 prompt_version 再跑 backfill ai → 重投一条 pending 任务。
    let second = backfill(&pool)
        .ai(ai_opts(&pool, "prompt-new", 10).await)
        .await
        .unwrap();
    assert_eq!(second.ai_tasks_inserted, 1);
    // backfill 不改 article.state（派生态留给 ai-run 推进），仍 ai_pending。
    assert_eq!(article_state(&pool, article).await, "ai_pending");
}

fn backfill(pool: &SqlitePool) -> BackfillFlow {
    BackfillFlow::new(Arc::new(common::backfill_deps(pool.clone())))
}

async fn ai_opts(pool: &SqlitePool, tag: &str, batch_size: u32) -> BackfillAiOptions {
    let output_schema_version = common::seed_output_schema_rule_version(pool).await;
    BackfillAiOptions {
        category_key: "ai".to_string(),
        date_from: None,
        date_to: None,
        batch_size,
        new_prompt_version_tag: tag.to_string(),
        input: rss_ai_news_runtime::flows::backfill::BackfillInputOptions {
            template: "{title} {body_text}".into(),
            max_tokens: 128,
            max_input_chars: 1024,
            ..Default::default()
        },
        new_prompt_version_description: "test".to_string(),
        model_id: "test-model".to_string(),
        output_schema_version,
    }
}

async fn seed_failed_entry(pool: &SqlitePool, state: &str, created_at: OffsetDateTime) {
    let cfg = common::insert_config_rule(pool).await;
    let source = common::insert_source(
        pool,
        cfg,
        &format!("src-{state}-{created_at}"),
        "https://example.com/feed.xml",
    )
    .await;
    let link_hash = format!("link-{source}");
    let id = common::seed_pending_fetch_entry(
        pool,
        source,
        &format!("uid-{state}-{created_at}"),
        &link_hash,
        None,
    )
    .await;
    sqlx::query("UPDATE feed_entries SET state = ?, created_at = ? WHERE id = ?")
        .bind(state)
        .bind(created_at)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

async fn article_state(pool: &SqlitePool, id: i64) -> String {
    sqlx::query_scalar("SELECT state FROM articles WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}
