mod common;

use std::path::Path;
use std::sync::Arc;

use rss_ai_news_config::RetentionPolicy;
use rss_ai_news_publish::LocalFsTarget;
use rss_ai_news_runtime::{PublishFlow, PublishStoreLocalOptions, PublishStoreLocalStatus};
use sqlx::SqlitePool;
use time::OffsetDateTime;

use common::{
    MockFailingTarget, MockOnceRetryableThenInner, app_config, make_test_pool, publish_deps,
    seed_rendered_publish_record,
};

#[tokio::test]
async fn store_local_run_start_maintenance_sweeps_exhausted_rendered_record() {
    // W15 §5（codex P4 复审）：publish CLI 断点续跑时 store_local 可能是
    // 本次 run 的首次 claim——record 停在 rendered 且预算耗尽时必须被入口
    // sweep 转 failed，而非永远 NothingToClaim。
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let record_id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    sqlx::query(
        "UPDATE publish_records SET attempt_count = 5, stage_attempt_count = 5 WHERE id = ?",
    )
    .bind(record_id)
    .execute(&pool)
    .await
    .expect("prime exhausted attempt_count");
    let flow = flow(pool.clone(), Arc::new(MockFailingTarget));

    let outcome = flow.store_local(store_opts(rendered_at)).await;

    assert_eq!(outcome.status, PublishStoreLocalStatus::NothingToClaim);
    assert_record_state(&pool, record_id, "failed").await;
    let swept_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM run_events WHERE event_kind = 'retry_budget_swept'",
    )
    .fetch_one(&pool)
    .await
    .expect("event count should be readable");
    assert_eq!(swept_events, 1);
}

#[tokio::test]
async fn store_local_with_no_remote_target_publishes_locally_and_promotes_articles() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let record_id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let output_dir = tempfile::tempdir().unwrap();
    let flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    let outcome = flow.store_local(store_opts(rendered_at)).await;

    assert_eq!(outcome.publish_record_id, record_id);
    assert_eq!(outcome.status, PublishStoreLocalStatus::PublishedLocal);
    let local_path = outcome.local_path.expect("local path should be set");
    assert!(Path::new(&local_path).exists());
    assert_record_state(&pool, record_id, "published_local").await;
    assert_referenced_articles_state(&pool, record_id, "published").await;
}

#[tokio::test]
async fn store_local_uses_category_path_template_override() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let record_id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let output_dir = tempfile::tempdir().unwrap();
    let flow = flow(
        pool,
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );
    let mut opts = store_opts(rendered_at);
    opts.path_template = Some("custom/math/{YYYYMMDD}.md".to_string());

    let outcome = flow.store_local(opts).await;

    assert_eq!(outcome.publish_record_id, record_id);
    let local_path = outcome.local_path.expect("local path should be set");
    assert!(
        local_path
            .replace('\\', "/")
            .ends_with("custom/math/20260428.md")
    );
}

#[tokio::test]
async fn store_local_record_claims_requested_rendered_record_not_older_one() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let stale_id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let record_id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let output_dir = tempfile::tempdir().unwrap();
    let flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    let outcome = flow
        .store_local_record(record_id, store_opts(rendered_at))
        .await;

    assert_eq!(outcome.publish_record_id, record_id);
    assert_eq!(outcome.status, PublishStoreLocalStatus::PublishedLocal);
    assert_record_state(&pool, stale_id, "rendered").await;
    assert_record_state(&pool, record_id, "published_local").await;
}

#[tokio::test]
async fn store_local_with_remote_target_advances_to_stored_local_without_promoting_articles() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let record_id = seed_rendered_publish_record(
        &pool,
        Some("github://owner/repo/main/archive/ai.md".to_string()),
        rendered_at,
    )
    .await;
    let output_dir = tempfile::tempdir().unwrap();
    let flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    let outcome = flow.store_local(store_opts(rendered_at)).await;

    assert_eq!(outcome.status, PublishStoreLocalStatus::StoredLocal);
    assert_record_state(&pool, record_id, "stored_local").await;
    assert_referenced_articles_state(&pool, record_id, "ready_for_publish").await;
}

#[tokio::test]
async fn store_local_returns_nothing_to_claim_when_no_rendered_records() {
    let (_dir, pool) = make_test_pool().await;
    let output_dir = tempfile::tempdir().unwrap();
    let flow = flow(
        pool,
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    let outcome = flow.store_local(store_opts(fixed_time())).await;

    assert_eq!(outcome.publish_record_id, 0);
    assert_eq!(outcome.status, PublishStoreLocalStatus::NothingToClaim);
}

#[tokio::test]
async fn store_local_returns_article_conflict_when_promote_target_already_advanced() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let record_id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    sqlx::query(
        "UPDATE articles SET state = 'published' WHERE id IN (SELECT article_id FROM publish_items WHERE publish_record_id = ?)",
    )
    .bind(record_id)
    .execute(&pool)
    .await
    .unwrap();
    let output_dir = tempfile::tempdir().unwrap();
    let flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    let outcome = flow.store_local(store_opts(rendered_at)).await;

    assert!(matches!(
        outcome.status,
        PublishStoreLocalStatus::ArticleConflict { .. }
    ));
    assert_record_state(&pool, record_id, "rendered").await;
}

#[tokio::test]
async fn store_local_returns_failed_with_local_io_error_when_target_dir_unwritable() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let record_id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let flow = flow(pool.clone(), Arc::new(MockFailingTarget));

    let outcome = flow.store_local(store_opts(rendered_at)).await;

    assert!(matches!(
        outcome.status,
        PublishStoreLocalStatus::Failed { error_kind } if error_kind == "local_io_error"
    ));
    assert_record_state(&pool, record_id, "failed").await;
}

#[tokio::test]
async fn store_local_retryable_failure_keeps_rendered_state_and_reclaim_succeeds() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let record_id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let output_dir = tempfile::tempdir().unwrap();
    let inner = Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf()))
        as Arc<dyn rss_ai_news_publish::PublishTarget>;
    let target = Arc::new(MockOnceRetryableThenInner::new(inner));
    let flow = flow(pool.clone(), target);

    let first = flow.store_local(store_opts(rendered_at)).await;
    assert!(
        matches!(
            first.status,
            PublishStoreLocalStatus::Failed { ref error_kind } if error_kind == "local_io_error"
        ),
        "first attempt must surface retryable LocalIoError as Failed; got: {:?}",
        first.status
    );
    assert_record_state(&pool, record_id, "rendered").await;

    let second = flow.store_local(store_opts(rendered_at)).await;
    assert_eq!(second.publish_record_id, record_id);
    assert_eq!(second.status, PublishStoreLocalStatus::PublishedLocal);
    assert!(
        Path::new(&second.local_path.expect("local path should be set")).exists(),
        "second attempt must materialize the local file"
    );
    assert_record_state(&pool, record_id, "published_local").await;
    assert_referenced_articles_state(&pool, record_id, "published").await;
}

// === P-B1: legacy duplicate ownership is stopped before the local write ===

#[tokio::test]
async fn store_local_stops_the_higher_record_sharing_an_article_before_writing() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let keeper = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let loser = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let shared: i64 =
        sqlx::query_scalar("SELECT article_id FROM publish_items WHERE publish_record_id = ?")
            .bind(keeper)
            .fetch_one(&pool)
            .await
            .unwrap();
    // A pre-0008 database can hold two snapshots sharing one article.
    sqlx::query(
        "INSERT INTO publish_items (publish_record_id, position, article_id, frozen_title, \
         frozen_summary, frozen_tags_json, frozen_canonical_link, frozen_source_display_name) \
         VALUES (?, 2, ?, 'Shared', 's', '[]', 'https://example.com/shared', 'Source')",
    )
    .bind(loser)
    .bind(shared)
    .execute(&pool)
    .await
    .unwrap();
    let output_dir = tempfile::tempdir().unwrap();
    let flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    let outcome = flow
        .store_local_record(loser, store_opts(rendered_at))
        .await;

    assert_eq!(
        outcome.status,
        PublishStoreLocalStatus::ArticleConflict { article_id: shared }
    );
    assert!(outcome.local_path.is_none());
    assert!(
        std::fs::read_dir(output_dir.path())
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true),
        "no file may be written for the losing record"
    );
    assert_record_state(&pool, loser, "rendered").await;
    let (attempts, stage_attempts, kind): (i64, i64, Option<String>) = sqlx::query_as(
        "SELECT attempt_count, stage_attempt_count, last_error_kind FROM publish_records WHERE id = ?",
    )
    .bind(loser)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((attempts, stage_attempts), (0, 0), "claim refunded");
    assert_eq!(kind.as_deref(), Some("article_owned_by_active_snapshot"));

    let kept = flow
        .store_local_record(keeper, store_opts(rendered_at))
        .await;
    assert_eq!(kept.status, PublishStoreLocalStatus::PublishedLocal);
}

#[tokio::test]
async fn store_local_refuses_a_path_another_category_stored_on_another_date() {
    // B2: `{MM}/{DD}` (ai, 2026-01-02) and `{DD}/{MM}` (math, 2026-02-01)
    // both name `01/02.md`. The second store must not overwrite the first.
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let ai = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let math = seed_rendered_publish_record(&pool, None, rendered_at).await;
    set_category_and_date(&pool, ai, "ai", "2026-01-02").await;
    set_category_and_date(&pool, math, "math", "2026-02-01").await;
    let output_dir = tempfile::tempdir().unwrap();
    let flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    let mut ai_opts = store_opts(rendered_at);
    ai_opts.path_template = Some("{MM}/{DD}.md".to_string());
    let stored = flow.store_local_record(ai, ai_opts).await;
    assert_eq!(stored.status, PublishStoreLocalStatus::PublishedLocal);
    let file = output_dir.path().join("01").join("02.md");
    assert_eq!(
        stored.local_path.as_deref(),
        Some(file.to_string_lossy().as_ref())
    );
    // A sentinel shows whether anything writes the file again.
    std::fs::write(&file, "ai report").unwrap();

    let mut math_opts = store_opts(rendered_at);
    math_opts.path_template = Some("{DD}/{MM}.md".to_string());
    let refused = flow.store_local_record(math, math_opts).await;

    assert_eq!(
        refused.status,
        PublishStoreLocalStatus::Failed {
            error_kind: "local_path_conflict".to_string()
        }
    );
    assert_eq!(refused.local_path, None);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "ai report");
    let (state, kind, message, local_path, lease): (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT state, last_error_kind, last_error, local_path, lease_owner \
         FROM publish_records WHERE id = ?",
    )
    .bind(math)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, "failed", "terminal");
    assert_eq!(kind.as_deref(), Some("local_path_conflict"));
    assert_eq!(local_path, None);
    assert_eq!(lease, None);
    let message = message.expect("message");
    for needle in ["category ai", "category math", "{category_key}"] {
        assert!(message.contains(needle), "{needle} in {message}");
    }
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT context_json FROM run_events \
         WHERE event_kind = 'publish_failed' AND target_id = ?",
    )
    .bind(math)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(events.len(), 1);
    assert!(events[0].contains("\"error_kind\":\"local_path_conflict\""));
    assert!(events[0].contains(&format!("\"holder_publish_record_id\":{ai}")));
    assert_referenced_articles_state(&pool, ai, "published").await;
}

#[tokio::test]
async fn store_local_lets_a_category_replace_its_own_file() {
    // B2 only guards other categories: one category writing one path on
    // two dates replaces its own report, as before.
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let first = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let second = seed_rendered_publish_record(&pool, None, rendered_at).await;
    set_category_and_date(&pool, first, "ai", "2026-01-02").await;
    set_category_and_date(&pool, second, "ai", "2026-01-03").await;
    let output_dir = tempfile::tempdir().unwrap();
    let flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    for id in [first, second] {
        let mut opts = store_opts(rendered_at);
        opts.path_template = Some("{category_key}/latest.md".to_string());
        let outcome = flow.store_local_record(id, opts).await;
        assert_eq!(outcome.status, PublishStoreLocalStatus::PublishedLocal);
        assert_record_state(&pool, id, "published_local").await;
    }
}

async fn set_category_and_date(pool: &SqlitePool, id: i64, category: &str, date: &str) {
    sqlx::query("UPDATE publish_records SET category_key = ?, report_date = ? WHERE id = ?")
        .bind(category)
        .bind(date)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

/// R7 N3: a local target that writes the report, then fails as a process
/// that died between the file replace and the advance would leave it.
struct WritesThenFails(LocalFsTarget);

#[async_trait::async_trait]
impl rss_ai_news_publish::PublishTarget for WritesThenFails {
    fn local_path(
        &self,
        report: &rss_ai_news_domain::dto::publish::RenderedReport,
    ) -> Option<String> {
        self.0.local_path(report)
    }

    async fn publish(
        &self,
        report: &rss_ai_news_domain::dto::publish::RenderedReport,
    ) -> Result<rss_ai_news_publish::PublishedArtifact, rss_ai_news_publish::PublishError> {
        rss_ai_news_publish::PublishTarget::publish(&self.0, report).await?;
        Err(rss_ai_news_publish::PublishError::LocalIoError(
            std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "injected: died after the replace, before the advance",
            ),
        ))
    }
}

/// R7 N3, the reviewer's sequence: category ai writes `01/02.md` but its
/// advance never records it (here an injected failure after the replace).
/// Because the path was reserved before the write, category math on a later
/// date — `{DD}/{MM}` naming the same file — is still refused and the file
/// keeps ai's report.
#[tokio::test]
async fn a_written_but_unrecorded_local_file_is_still_held_against_another_category() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let ai = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let math = seed_rendered_publish_record(&pool, None, rendered_at).await;
    set_category_and_date(&pool, ai, "ai", "2026-01-02").await;
    set_category_and_date(&pool, math, "math", "2026-02-01").await;
    let output_dir = tempfile::tempdir().unwrap();
    let crashing = flow(
        pool.clone(),
        Arc::new(WritesThenFails(LocalFsTarget::new(
            output_dir.path().to_path_buf(),
        ))),
    );
    let mut ai_opts = store_opts(rendered_at);
    ai_opts.path_template = Some("{MM}/{DD}.md".to_string());
    let crashed = crashing.store_local_record(ai, ai_opts).await;
    assert!(
        matches!(crashed.status, PublishStoreLocalStatus::Failed { .. }),
        "{:?}",
        crashed.status
    );
    let file = output_dir.path().join("01").join("02.md");
    assert!(file.exists(), "the replace happened");
    std::fs::write(&file, "ai report").unwrap();

    let flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );
    let mut math_opts = store_opts(rendered_at);
    math_opts.path_template = Some("{DD}/{MM}.md".to_string());
    let refused = flow.store_local_record(math, math_opts).await;

    assert_eq!(
        refused.status,
        PublishStoreLocalStatus::Failed {
            error_kind: "local_path_conflict".to_string()
        }
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "ai report");
    // The same record retrying its own path is allowed.
    let mut retry_opts = store_opts(rendered_at);
    retry_opts.path_template = Some("{MM}/{DD}.md".to_string());
    let retried = flow.store_local_record(ai, retry_opts).await;
    assert_eq!(retried.status, PublishStoreLocalStatus::PublishedLocal);
}

fn flow(pool: SqlitePool, target: Arc<dyn rss_ai_news_publish::PublishTarget>) -> PublishFlow {
    let app = Arc::new(app_config(RetentionPolicy::Always, 1));
    let ctx = Arc::new(publish_deps(pool, app, target, None));
    PublishFlow::new(ctx)
}

async fn assert_record_state(pool: &SqlitePool, id: i64, expected: &str) {
    let state: String = sqlx::query_scalar("SELECT state FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(state, expected);
}

async fn assert_referenced_articles_state(pool: &SqlitePool, record_id: i64, expected: &str) {
    let states: Vec<String> = sqlx::query_scalar(
        "SELECT a.state FROM articles a JOIN publish_items pi ON pi.article_id = a.id WHERE pi.publish_record_id = ? ORDER BY a.id",
    )
    .bind(record_id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(!states.is_empty());
    assert!(states.iter().all(|state| state == expected));
}

fn store_opts(generated_at: OffsetDateTime) -> PublishStoreLocalOptions {
    PublishStoreLocalOptions {
        category_display_name: "AI".to_string(),
        report_title: "Daily AI".to_string(),
        generated_at,
        path_template: None,
    }
}

fn fixed_time() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(0).unwrap()
}
