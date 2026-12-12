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
    let left = std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        left,
        vec!["02.md".to_string()],
        "R8 D2: the staged file is discarded"
    );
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

/// R8 D2: a local target that stages the report (a temp file next to its
/// path) and then dies, as a process killed before its commit would; with
/// `fail_renames`, it stages and commits as [`LocalFsTarget`] but that many
/// renames into place fail first.
struct Interrupted {
    inner: LocalFsTarget,
    die_after_staging: bool,
    fail_renames: std::sync::atomic::AtomicUsize,
    rename_gate: Option<Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
}

impl Interrupted {
    fn dies_after_staging(dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            inner: LocalFsTarget::new(dir.to_path_buf()),
            die_after_staging: true,
            fail_renames: std::sync::atomic::AtomicUsize::new(0),
            rename_gate: None,
        })
    }

    fn fails_renames(dir: &Path, times: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: LocalFsTarget::new(dir.to_path_buf()),
            die_after_staging: false,
            fail_renames: std::sync::atomic::AtomicUsize::new(times),
            rename_gate: None,
        })
    }
}

#[async_trait::async_trait]
impl rss_ai_news_publish::PublishTarget for Interrupted {
    fn local_path(
        &self,
        report: &rss_ai_news_domain::dto::publish::RenderedReport,
    ) -> Option<String> {
        self.inner.local_path(report)
    }

    async fn publish(
        &self,
        report: &rss_ai_news_domain::dto::publish::RenderedReport,
    ) -> Result<rss_ai_news_publish::PublishedArtifact, rss_ai_news_publish::PublishError> {
        rss_ai_news_publish::PublishTarget::publish(&self.inner, report).await
    }

    async fn stage_local(
        &self,
        report: &rss_ai_news_domain::dto::publish::RenderedReport,
    ) -> Result<Option<rss_ai_news_publish::StagedLocalWrite>, rss_ai_news_publish::PublishError>
    {
        let staged = self.inner.stage_local(report).await?;
        if self.die_after_staging {
            return Err(rss_ai_news_publish::PublishError::LocalIoError(
                std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "injected: died after staging, before the commit",
                ),
            ));
        }
        Ok(staged)
    }

    async fn commit_staged_local(
        &self,
        temp_path: &str,
        local_path: &str,
    ) -> Result<rss_ai_news_publish::StagedRename, rss_ai_news_publish::PublishError> {
        use std::sync::atomic::Ordering;
        if let Some(gate) = &self.rename_gate {
            gate.0.notify_one();
            gate.1.notified().await;
        }
        if self
            .fail_renames
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err(rss_ai_news_publish::PublishError::LocalIoError(
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected: rename refused",
                ),
            ));
        }
        self.inner.commit_staged_local(temp_path, local_path).await
    }

    async fn discard_staged_local(&self, temp_path: &str) {
        self.inner.discard_staged_local(temp_path).await
    }
}

/// A flow whose publish lease is one second (so a pending rename is the
/// maintenance's business a second after its commit).
fn short_lease_flow(
    pool: SqlitePool,
    target: Arc<dyn rss_ai_news_publish::PublishTarget>,
) -> PublishFlow {
    let mut app = app_config(RetentionPolicy::Always, 1);
    app.lease.publish_duration_seconds = 1;
    PublishFlow::new(Arc::new(publish_deps(pool, Arc::new(app), target, None)))
}

async fn pending_rename(pool: &SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar("SELECT local_pending_rename FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// R8 D2, the reviewer's sequence made impossible: the report is renamed
/// into place only after its commit, so a store that dies before the commit
/// leaves no report at the path and the articles unpublished. The path is
/// then free (nothing of ai's is there): math on a later date — `{DD}/{MM}`
/// naming the same file — stores it, and ai's retry is refused.
#[tokio::test]
async fn a_store_that_dies_before_its_commit_leaves_no_report_at_the_path() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let ai = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let math = seed_rendered_publish_record(&pool, None, rendered_at).await;
    set_category_and_date(&pool, ai, "ai", "2026-01-02").await;
    set_category_and_date(&pool, math, "math", "2026-02-01").await;
    let output_dir = tempfile::tempdir().unwrap();
    let mut ai_opts = store_opts(rendered_at);
    ai_opts.path_template = Some("{MM}/{DD}.md".to_string());

    let crashed = flow(
        pool.clone(),
        Interrupted::dies_after_staging(output_dir.path()),
    )
    .store_local_record(ai, ai_opts.clone())
    .await;

    assert!(
        matches!(crashed.status, PublishStoreLocalStatus::Failed { .. }),
        "{:?}",
        crashed.status
    );
    let file = output_dir.path().join("01").join("02.md");
    assert!(!file.exists(), "no report at the path before a commit");
    assert_record_state(&pool, ai, "rendered").await;
    assert_referenced_articles_state(&pool, ai, "ready_for_publish").await;

    let flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );
    let mut math_opts = store_opts(rendered_at);
    math_opts.path_template = Some("{DD}/{MM}.md".to_string());
    let stored = flow.store_local_record(math, math_opts).await;
    assert_eq!(stored.status, PublishStoreLocalStatus::PublishedLocal);
    let retried = flow.store_local_record(ai, ai_opts).await;
    assert_eq!(
        retried.status,
        PublishStoreLocalStatus::Failed {
            error_kind: "local_path_conflict".to_string()
        }
    );
    assert_referenced_articles_state(&pool, ai, "ready_for_publish").await;
}

/// R8 D2, Develata's case: the commit landed (record published, articles
/// promoted, the pending rename recorded) and the rename failed while an
/// old report is at the path. The old file stays until the next run's
/// maintenance renames the committed report into place; the articles are
/// never selected again in between, so nothing is published twice.
#[tokio::test]
async fn a_rename_that_fails_after_the_commit_is_completed_by_the_next_run() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let output_dir = tempfile::tempdir().unwrap();
    let mut opts = store_opts(rendered_at);
    opts.path_template = Some("{category_key}/latest.md".to_string());
    let file = output_dir.path().join("ai").join("latest.md");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "old report").unwrap();
    let target = Interrupted::fails_renames(output_dir.path(), 2);
    let flow = short_lease_flow(pool.clone(), target.clone());

    let stored = flow.store_local_record(id, opts.clone()).await;

    assert_eq!(stored.status, PublishStoreLocalStatus::PublishedLocal);
    assert_record_state(&pool, id, "published_local").await;
    assert_referenced_articles_state(&pool, id, "published").await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "old report");
    let temp = pending_rename(&pool, id)
        .await
        .expect("the rename is pending");
    assert!(Path::new(&temp).exists(), "the committed report is kept");
    let warned: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM run_events WHERE event_kind = 'publish_local_rename_pending'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(warned, 1);

    // The next run, within the lease: the maintenance leaves it to its owner.
    flow.store_local(opts.clone()).await;
    assert_eq!(
        pending_rename(&pool, id).await.as_deref(),
        Some(temp.as_str())
    );
    // After the lease, the next run's maintenance renames it (its first
    // attempt still fails, the one after succeeds).
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    flow.store_local(opts.clone()).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "old report");
    flow.store_local(opts).await;
    let report = std::fs::read_to_string(&file).unwrap();
    assert_ne!(report, "old report");
    assert!(report.contains("Daily AI"), "{report}");
    assert_eq!(pending_rename(&pool, id).await, None);
    assert!(!Path::new(&temp).exists());
}

/// R8 D2: a pending rename whose path a later store recorded is discarded,
/// never renamed over the newer report.
#[tokio::test]
async fn a_superseded_pending_rename_is_discarded() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let older = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let newer = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let output_dir = tempfile::tempdir().unwrap();
    let mut opts = store_opts(rendered_at);
    opts.path_template = Some("{category_key}/latest.md".to_string());
    let file = output_dir.path().join("ai").join("latest.md");
    let failing = short_lease_flow(
        pool.clone(),
        Interrupted::fails_renames(output_dir.path(), 1),
    );
    assert_eq!(
        failing.store_local_record(older, opts.clone()).await.status,
        PublishStoreLocalStatus::PublishedLocal
    );
    let temp = pending_rename(&pool, older).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let flow = short_lease_flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );
    assert_eq!(
        flow.store_local_record(newer, opts.clone()).await.status,
        PublishStoreLocalStatus::PublishedLocal
    );
    std::fs::write(&file, "newer report").unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    flow.store_local(opts).await;

    assert_eq!(std::fs::read_to_string(&file).unwrap(), "newer report");
    assert_eq!(pending_rename(&pool, older).await, None);
    assert!(!Path::new(&temp).exists(), "discarded");
}

#[tokio::test]
async fn a_delayed_local_install_cannot_overwrite_a_later_committed_report() {
    let (_dir, pool) = make_test_pool().await;
    let older = seed_rendered_publish_record(&pool, None, fixed_time()).await;
    let newer = seed_rendered_publish_record(&pool, None, fixed_time()).await;
    let output = tempfile::tempdir().unwrap();
    let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    let mut delayed = Interrupted::fails_renames(output.path(), 0);
    Arc::get_mut(&mut delayed).unwrap().rename_gate = Some(gate.clone());
    let older_flow = flow(pool.clone(), delayed);
    let newer_flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output.path().into())),
    );
    let mut first = store_opts(fixed_time());
    first.report_title = "FIRST REPORT".into();
    first.path_template = Some("latest.md".into());
    let mut second = first.clone();
    second.report_title = "SECOND REPORT".into();
    let deadline = std::time::Duration::from_secs(10);
    let install_newer = async {
        gate.0.notified().await;
        let mut install = std::pin::pin!(newer_flow.store_local_record(newer, second));
        // Give the unprotected implementation time to install the newer file first.
        let concurrent =
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut install).await;
        gate.1.notify_one();
        match concurrent {
            Ok(result) => result,
            Err(_) => install.await,
        }
    };
    let (older_result, newer_result) = tokio::time::timeout(deadline, async {
        tokio::join!(older_flow.store_local_record(older, first), install_newer)
    })
    .await
    .unwrap();
    assert_eq!(older_result.status, PublishStoreLocalStatus::PublishedLocal);
    assert_eq!(newer_result.status, PublishStoreLocalStatus::PublishedLocal);
    let bytes = std::fs::read_to_string(output.path().join("latest.md")).unwrap();
    assert!(
        bytes.contains("SECOND REPORT") && !bytes.contains("FIRST REPORT"),
        "{bytes}"
    );
    assert_eq!(pending_rename(&pool, older).await, None);
    assert_eq!(pending_rename(&pool, newer).await, None);
}

#[tokio::test]
async fn cancelling_the_caller_preserves_the_installation_lock_until_rename_is_acknowledged() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_rendered_publish_record(&pool, None, fixed_time()).await;
    let output = tempfile::tempdir().unwrap();
    let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    let mut delayed = Interrupted::fails_renames(output.path(), 0);
    Arc::get_mut(&mut delayed).unwrap().rename_gate = Some(gate.clone());
    let flow = flow(pool.clone(), delayed);
    let mut opts = store_opts(fixed_time());
    opts.path_template = Some("latest.md".into());
    let mut caller = Box::pin(flow.store_local_record(id, opts));
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::select! {
            () = gate.0.notified() => {}
            _ = &mut caller => panic!("caller returned before installation"),
        }
        assert!(pending_rename(&pool, id).await.is_some());
        drop(caller);
        gate.1.notify_one();
        while pending_rename(&pool, id).await.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("installation must finish even when the waiting caller is dropped");
    assert!(
        std::fs::read_to_string(output.path().join("latest.md"))
            .unwrap()
            .contains("Daily AI")
    );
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

/// R9 Q5, review B5: the commit landed, the rename did not, and the temp
/// file is gone while an old report sits at P (a directory entry lost to a
/// power cut). "Temp file missing" no longer means "renamed": the mark
/// stays and `publish_local_file_missing` is reported until P holds the
/// committed report; once it does, the mark is cleared.
#[tokio::test]
async fn a_missing_temp_file_clears_the_mark_only_when_the_report_is_in_place() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let output_dir = tempfile::tempdir().unwrap();
    let mut opts = store_opts(rendered_at);
    opts.path_template = Some("{category_key}/latest.md".to_string());
    let file = output_dir.path().join("ai").join("latest.md");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "old report").unwrap();
    let flow = short_lease_flow(
        pool.clone(),
        Interrupted::fails_renames(output_dir.path(), 1),
    );
    assert_eq!(
        flow.store_local_record(id, opts.clone()).await.status,
        PublishStoreLocalStatus::PublishedLocal
    );
    let temp = pending_rename(&pool, id).await.expect("pending");
    let committed = std::fs::read(&temp).unwrap();
    std::fs::remove_file(&temp).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;

    flow.store_local(opts.clone()).await;

    assert_eq!(
        pending_rename(&pool, id).await.as_deref(),
        Some(temp.as_str()),
        "kept"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "old report");
    let missing: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM run_events WHERE event_kind = 'publish_local_file_missing'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(missing, 1);

    std::fs::write(&file, &committed).unwrap();
    flow.store_local(opts).await;
    assert_eq!(
        pending_rename(&pool, id).await,
        None,
        "the committed report is in place"
    );
}

/// R21-3: a pending rename whose registered P holds a control character
/// (registered before T2) and whose temp file is gone. The
/// `publish_local_file_missing` message shows P escaped (no raw control
/// character) and its command names only the record (`rebuild-report
/// --to-registered-path` refuses such a P itself, R21-2); the mark stays.
#[tokio::test]
async fn a_missing_report_with_a_control_character_in_its_path_is_shown_escaped() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let output_dir = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(output_dir.path()).unwrap();
    let id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let dest = dir.join("a\tb.md");
    let temp = dir.join(format!(
        ".rss-ai-news.{}.0.0.0.tmp",
        rss_ai_news_publish::git_blob_sha(b"report")
    ));
    sqlx::query(
        "UPDATE publish_records SET state = 'published_local', local_path = ?, \
         local_pending_rename = ?, local_stored_at = ? WHERE id = ?",
    )
    .bind(dest.to_string_lossy().into_owned())
    .bind(temp.to_string_lossy().into_owned())
    .bind(OffsetDateTime::now_utc() - time::Duration::hours(1))
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let flow = short_lease_flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    flow.store_local(store_opts(rendered_at)).await;

    let message: String = sqlx::query_scalar(
        "SELECT message FROM run_events WHERE event_kind = 'publish_local_file_missing' \
         AND target_id = ?",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        message,
        format!(
            "the report of publish record {id} is not in place at {:?} and its temp file is \
             gone; regenerate it with `rss-ai-news rebuild-report --publish-id {id} \
             --to-registered-path` (the pending rename is kept until the report is in place)",
            dest.to_str().unwrap()
        )
    );
    assert!(!message.chars().any(char::is_control), "{message:?}");
    assert!(pending_rename(&pool, id).await.is_some(), "mark kept");
}

/// R9 Q8: twenty pending renames that fail every time do not starve the
/// twenty-first: one maintenance pass reaches it.
#[tokio::test]
async fn failing_pending_renames_do_not_starve_the_others() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let output_dir = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(output_dir.path()).unwrap();
    let old = OffsetDateTime::now_utc() - time::Duration::hours(1);
    for n in 0..20 {
        let id = seed_rendered_publish_record(&pool, None, rendered_at).await;
        sqlx::query(
            "UPDATE publish_records SET state = 'published_local', local_path = ?, \
             local_pending_rename = ?, local_stored_at = ? WHERE id = ?",
        )
        .bind(
            dir.join(format!("bad-{n}.md"))
                .to_string_lossy()
                .into_owned(),
        )
        .bind(
            dir.join(format!("not-a-temp-{n}"))
                .to_string_lossy()
                .into_owned(),
        )
        .bind(old + time::Duration::seconds(n))
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    }
    let good = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let temp = dir.join(format!(
        ".rss-ai-news.{}.0.0.0.tmp",
        rss_ai_news_publish::git_blob_sha(b"good report")
    ));
    std::fs::write(&temp, "good report").unwrap();
    let dest = dir.join("good.md");
    sqlx::query(
        "UPDATE publish_records SET state = 'published_local', local_path = ?, \
         local_pending_rename = ?, local_stored_at = ? WHERE id = ?",
    )
    .bind(dest.to_string_lossy().into_owned())
    .bind(temp.to_string_lossy().into_owned())
    .bind(old + time::Duration::seconds(30))
    .bind(good)
    .execute(&pool)
    .await
    .unwrap();
    let flow = short_lease_flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    flow.store_local(store_opts(rendered_at)).await;

    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "good report");
    assert_eq!(pending_rename(&pool, good).await, None);
}

/// R9 Q8: one pass takes at most 500 pending renames; the rest are counted
/// in one `publish_local_rename_pending` event (no record named).
#[tokio::test]
async fn pending_renames_beyond_one_pass_are_counted() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let output_dir = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(output_dir.path()).unwrap();
    let old = OffsetDateTime::now_utc() - time::Duration::hours(1);
    // The maintenance limit is per pending path. Freeze a real record once,
    // then clone the same fixture with distinct report and staging paths.
    let first = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let mut tx = pool.begin().await.unwrap();
    for n in 0..502 {
        let id = if n == 0 {
            first
        } else {
            let id:i64=sqlx::query_scalar(
                "INSERT INTO publish_records (idempotency_key,category_key,report_date,target_timezone,
                    render_version,selection_policy_version,state,snapshot_frozen_at,rendered_at)
                 SELECT 'rename-'||?,category_key,report_date,target_timezone,render_version,
                    selection_policy_version,'rendered',snapshot_frozen_at,rendered_at
                 FROM publish_records WHERE id=? RETURNING id"
            ).bind(n).bind(first).fetch_one(&mut *tx).await.unwrap();
            sqlx::query(
                "INSERT INTO publish_items(publish_record_id,position,article_id,
                article_ai_result_id,frozen_title,frozen_summary,frozen_tags_json,frozen_score,
                frozen_canonical_link,frozen_source_display_name)
                SELECT ?,position,article_id,article_ai_result_id,frozen_title,frozen_summary,
                    frozen_tags_json,frozen_score,frozen_canonical_link,frozen_source_display_name
                FROM publish_items WHERE publish_record_id=?",
            )
            .bind(id)
            .bind(first)
            .execute(&mut *tx)
            .await
            .unwrap();
            id
        };
        sqlx::query(
            "UPDATE publish_records SET state = 'published_local', local_path = ?, \
             local_pending_rename = ?, local_stored_at = ? WHERE id = ?",
        )
        .bind(
            dir.join(format!("bad-{n}.md"))
                .to_string_lossy()
                .into_owned(),
        )
        .bind(
            dir.join(format!("not-a-temp-{n}"))
                .to_string_lossy()
                .into_owned(),
        )
        .bind(old)
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM publish_records WHERE local_pending_rename IS NOT NULL"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        502
    );
    let flow = short_lease_flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    flow.store_local(store_opts(rendered_at)).await;

    let counted: Vec<String> = sqlx::query_scalar(
        "SELECT context_json FROM run_events \
         WHERE event_kind = 'publish_local_rename_pending' AND target_id IS NULL",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(counted.len(), 1, "{counted:?}");
    assert!(counted[0].contains("\"not_processed\":2"), "{}", counted[0]);
}

/// R10-2: a committed local store whose rename is pending, made old enough
/// for the maintenance pass: `local_path` / `local_pending_rename` as given.
async fn old_pending_rename(pool: &SqlitePool, local_path: &Path, temp: &Path, age_s: i64) -> i64 {
    let id = seed_rendered_publish_record(pool, None, fixed_time()).await;
    sqlx::query(
        "UPDATE publish_records SET state = 'published_local', local_path = ?, \
         local_pending_rename = ?, local_stored_at = ? WHERE id = ?",
    )
    .bind(local_path.to_string_lossy().into_owned())
    .bind(temp.to_string_lossy().into_owned())
    .bind(OffsetDateTime::now_utc() - time::Duration::seconds(age_s))
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn event_count(pool: &SqlitePool, kind: &str, id: i64) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM run_events WHERE event_kind = ? AND target_id = ?")
        .bind(kind)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Opens the FIFO at `path` for writing on another thread when dropped, so a
/// reader blocked on it (the behaviour under test failing) gets its EOF and
/// the test can end; nobody reads it otherwise, and the thread is left.
struct FifoWriterOnDrop(std::path::PathBuf);

impl Drop for FifoWriterOnDrop {
    fn drop(&mut self) {
        let path = self.0.clone();
        std::thread::spawn(move || drop(std::fs::OpenOptions::new().write(true).open(path)));
    }
}

/// R10-2, review BLOCKER 4: something other than a regular file at P, the
/// temp file gone: a FIFO nobody writes (opening it to read would wait for
/// a writer forever, at every publish entry), a FIFO a writer holds open
/// (reading it would wait for data), a socket. The pass returns, keeps each
/// mark with `publish_local_file_missing`, and still renames the next
/// record into place.
#[cfg(unix)]
#[tokio::test]
async fn special_files_at_the_report_path_do_not_hang_the_maintenance() {
    let (_dir, pool) = make_test_pool().await;
    let output_dir = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(output_dir.path()).unwrap();
    let mkfifo = |path: &Path| {
        let made = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .unwrap();
        assert!(made.success());
    };
    let alone = dir.join("alone.md");
    mkfifo(&alone);
    let _alone_writer = FifoWriterOnDrop(alone.clone());
    let held = dir.join("held.md");
    mkfifo(&held);
    let _held_open = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&held)
        .unwrap();
    let socket = dir.join("socket.md");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let gone = |name: &str| {
        dir.join(format!(
            ".rss-ai-news.{}.{name}.0.0.tmp",
            rss_ai_news_publish::git_blob_sha(b"committed")
        ))
    };
    let mut special = Vec::new();
    for (n, path) in [&alone, &held, &socket].into_iter().enumerate() {
        let age = 3600 - i64::try_from(n).unwrap() * 60;
        special.push(old_pending_rename(&pool, path, &gone(&n.to_string()), age).await);
    }
    let temp = dir.join(format!(
        ".rss-ai-news.{}.0.0.0.tmp",
        rss_ai_news_publish::git_blob_sha(b"next report")
    ));
    std::fs::write(&temp, "next report").unwrap();
    let dest = dir.join("next.md");
    let next = old_pending_rename(&pool, &dest, &temp, 1800).await;
    let flow = short_lease_flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    let ran = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        flow.store_local(store_opts(fixed_time())),
    )
    .await;

    assert!(ran.is_ok(), "the maintenance pass hung on a special file");
    for id in special {
        assert!(pending_rename(&pool, id).await.is_some(), "{id}: mark kept");
        assert_eq!(
            event_count(&pool, "publish_local_file_missing", id).await,
            1,
            "{id}"
        );
    }
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "next report");
    assert_eq!(pending_rename(&pool, next).await, None);
}

/// R10-2: a temp file whose metadata cannot be read for another reason than
/// "not found" (here its name is too long for the file system) is not
/// "gone": even with the committed report at P, the mark is kept and the
/// failure reported.
#[tokio::test]
async fn a_temp_that_cannot_be_checked_keeps_its_mark() {
    let (_dir, pool) = make_test_pool().await;
    let output_dir = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(output_dir.path()).unwrap();
    let dest = dir.join("report.md");
    std::fs::write(&dest, "committed").unwrap();
    let temp = dir.join(format!(
        ".rss-ai-news.{}.{}.0.0.tmp",
        rss_ai_news_publish::git_blob_sha(b"committed"),
        "0".repeat(300)
    ));
    let id = old_pending_rename(&pool, &dest, &temp, 3600).await;
    let flow = short_lease_flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    flow.store_local(store_opts(fixed_time())).await;

    assert!(pending_rename(&pool, id).await.is_some(), "mark kept");
    assert_eq!(
        event_count(&pool, "publish_local_rename_pending", id).await,
        1
    );
}

/// Runs `setfacl <args> <path>`; `false` (skip, with a message) when
/// `setfacl` is not installed or the file system has no ACL support.
#[cfg(target_os = "linux")]
fn setfacl_or_skip(args: &[&str], path: &Path) -> bool {
    let ran = match std::process::Command::new("setfacl")
        .args(args)
        .arg(path)
        .output()
    {
        Ok(ran) => ran,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipped: no setfacl ({error})");
            return false;
        }
        Err(error) => panic!("setfacl: {error}"),
    };
    let stderr = String::from_utf8_lossy(&ran.stderr);
    if stderr.contains("Operation not supported") {
        eprintln!("skipped: no ACL support at {} ({stderr})", path.display());
        return false;
    }
    assert!(ran.status.success(), "setfacl {args:?}: {stderr}");
    true
}

/// `getfacl -n --omit-header <path>`: the ACL entries, numeric.
#[cfg(target_os = "linux")]
fn getfacl(path: &Path) -> String {
    let ran = std::process::Command::new("getfacl")
        .args(["-n", "--omit-header"])
        .arg(path)
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    String::from_utf8(ran.stdout).unwrap()
}

/// R13-1 (J1), round 8 dry run B4, through the real staged path: the old
/// report P carries an access ACL and is in another group than the writer's
/// (copying `group::` would grant the writer's group), and its directory
/// has a default ACL with a named entry, which the staged temp file
/// inherits. The store commits; the rename is refused: P is as it was, the
/// mark is kept with one `publish_local_rename_pending` naming the group,
/// and the kept temp file is private (0600, so the mask grants the
/// inherited named entry nothing).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_refused_acl_copy_keeps_the_mark_and_the_temp_private() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let output_dir = tempfile::tempdir().unwrap();
    let mut opts = store_opts(rendered_at);
    opts.path_template = Some("{category_key}/latest.md".to_string());
    let dir = output_dir.path().join("ai");
    let file = dir.join("latest.md");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&file, "old report").unwrap();
    let (uid, gid) = {
        let metadata = std::fs::metadata(&file).unwrap();
        (metadata.uid(), metadata.gid())
    };
    let named = format!("u:{}:r", uid.wrapping_add(4242));
    if !setfacl_or_skip(&["-m", &named], &file) || !setfacl_or_skip(&["-d", "-m", &named], &dir) {
        return;
    }
    match std::os::unix::fs::chown(&file, None, Some(gid.wrapping_add(4242))) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("skipped: cannot chown {} ({error})", file.display());
            return;
        }
        Err(error) => panic!("chown: {error}"),
    }
    let acl = getfacl(&file);
    let flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    let stored = flow.store_local_record(id, opts).await;

    assert_eq!(stored.status, PublishStoreLocalStatus::PublishedLocal);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "old report");
    assert_eq!(getfacl(&file), acl);
    assert_eq!(
        std::fs::metadata(&file).unwrap().gid(),
        gid.wrapping_add(4242)
    );
    let temp = pending_rename(&pool, id).await.expect("the mark is kept");
    let temp = Path::new(&temp);
    let mode = std::fs::metadata(temp).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o600, "the kept temp file is private");
    let temp_acl = getfacl(temp);
    assert!(temp_acl.contains("mask::---"), "{temp_acl}");
    let messages: Vec<String> = sqlx::query_scalar(
        "SELECT message FROM run_events WHERE event_kind = 'publish_local_rename_pending'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(messages.len(), 1, "{messages:?}");
    let group = format!("group {} \u{2260} {gid}", gid.wrapping_add(4242));
    assert!(messages[0].contains(&group), "{}", messages[0]);
}

/// R14-1, round 9 review BLOCKER 2 (K-b), through the maintenance: the kept
/// temp path of a committed store has been replaced by a link to Q, the
/// report of another record, whose ACL limits who may read it. The rename is
/// refused, naming the temp file: Q keeps its ACL, mode and bytes, P is as it
/// was, and the mark is kept with one `publish_local_rename_pending`.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_temp_replaced_by_a_link_keeps_its_mark_and_the_link_target() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, pool) = make_test_pool().await;
    let output_dir = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(output_dir.path()).unwrap();
    let q = dir.join("q.md");
    std::fs::write(&q, "another report").unwrap();
    if !setfacl_or_skip(&["-m", "u:4242:r,g::-"], &q) {
        return;
    }
    let (q_acl, q_mode) = (
        getfacl(&q),
        std::fs::metadata(&q).unwrap().permissions().mode(),
    );
    let dest = dir.join("report.md");
    std::fs::write(&dest, "old report").unwrap();
    let temp = dir.join(format!(
        ".rss-ai-news.{}.0.0.0.tmp",
        rss_ai_news_publish::git_blob_sha(b"committed")
    ));
    std::os::unix::fs::symlink(&q, &temp).unwrap();
    let id = old_pending_rename(&pool, &dest, &temp, 3600).await;
    let flow = short_lease_flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    flow.store_local(store_opts(fixed_time())).await;

    assert!(pending_rename(&pool, id).await.is_some(), "mark kept");
    assert_eq!(getfacl(&q), q_acl, "Q keeps its ACL");
    assert_eq!(std::fs::metadata(&q).unwrap().permissions().mode(), q_mode);
    assert_eq!(std::fs::read_to_string(&q).unwrap(), "another report");
    assert!(std::fs::symlink_metadata(&dest).unwrap().is_file());
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old report");
    assert!(
        std::fs::symlink_metadata(&temp)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let messages: Vec<String> = sqlx::query_scalar(
        "SELECT message FROM run_events WHERE event_kind = 'publish_local_rename_pending' \
         AND target_id = ?",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(
        messages[0].contains("is a symbolic link, not a regular file; nothing was renamed"),
        "{}",
        messages[0]
    );
    assert!(
        messages[0].contains(
            "later maintenance runs retry it; while the cause of a refusal remains the mark \
             stays, unless a newer commit of the same path supersedes it"
        ),
        "{}",
        messages[0]
    );
}

/// R15-4 (L1 item 1, round 10 BLOCKER 1): the report path P is a final
/// symbolic link (to Q). The store is refused at the stage, before anything
/// is committed: the record is `failed` (`invalid_path` is permanent), not
/// stored (no pending rename, no commit time), its articles are not
/// promoted, P stays the link and Q unchanged.
#[cfg(unix)]
#[tokio::test]
async fn a_report_path_that_is_a_link_is_refused_before_the_commit() {
    let (_dir, pool) = make_test_pool().await;
    let rendered_at = fixed_time();
    let id = seed_rendered_publish_record(&pool, None, rendered_at).await;
    let output_dir = tempfile::tempdir().unwrap();
    let mut opts = store_opts(rendered_at);
    opts.path_template = Some("{category_key}/latest.md".to_string());
    let dir = output_dir.path().join("ai");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("q.md"), "another report").unwrap();
    std::os::unix::fs::symlink("q.md", dir.join("latest.md")).unwrap();
    let flow = flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    let stored = flow.store_local_record(id, opts).await;

    assert_eq!(
        stored.status,
        PublishStoreLocalStatus::Failed {
            error_kind: "invalid_path".to_string()
        }
    );
    assert_record_state(&pool, id, "failed").await;
    assert_eq!(pending_rename(&pool, id).await, None);
    let stored_at: Option<String> =
        sqlx::query_scalar("SELECT local_stored_at FROM publish_records WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored_at, None, "nothing committed");
    assert_referenced_articles_state(&pool, id, "ready_for_publish").await;
    assert!(
        std::fs::symlink_metadata(dir.join("latest.md"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("q.md")).unwrap(),
        "another report"
    );
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "no temp file");
}

/// R18-1 (S2, round 12 X4 / E3), through the maintenance: the kept temp file
/// of a committed store holds other bytes than its name records (restored
/// from a backup). The rename is refused: P keeps its bytes, the mark is
/// kept with one `publish_local_rename_pending` naming both blob ids.
#[tokio::test]
async fn a_temp_that_does_not_hold_its_report_keeps_its_mark() {
    let (_dir, pool) = make_test_pool().await;
    let output_dir = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(output_dir.path()).unwrap();
    let dest = dir.join("report.md");
    std::fs::write(&dest, "old report").unwrap();
    let want = rss_ai_news_publish::git_blob_sha(b"committed");
    let temp = dir.join(format!(".rss-ai-news.{want}.0.0.0.tmp"));
    std::fs::write(&temp, "restored from a backup").unwrap();
    let id = old_pending_rename(&pool, &dest, &temp, 3600).await;
    let flow = short_lease_flow(
        pool.clone(),
        Arc::new(LocalFsTarget::new(output_dir.path().to_path_buf())),
    );

    flow.store_local(store_opts(fixed_time())).await;

    assert!(pending_rename(&pool, id).await.is_some(), "mark kept");
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old report");
    assert_eq!(
        std::fs::read_to_string(&temp).unwrap(),
        "restored from a backup"
    );
    let messages: Vec<String> = sqlx::query_scalar(
        "SELECT message FROM run_events WHERE event_kind = 'publish_local_rename_pending' \
         AND target_id = ?",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(messages.len(), 1, "{messages:?}");
    let found = rss_ai_news_publish::git_blob_sha(b"restored from a backup");
    assert!(
        messages[0].contains(&format!(
            "does not hold the report its name records (blob {want}, found {found}); nothing \
             was renamed"
        )),
        "{}",
        messages[0]
    );
}
