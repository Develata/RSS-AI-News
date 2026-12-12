mod common;

use rss_ai_news_domain::{
    model::FeedSource,
    state::{FeedKind, FeedSourceStatus},
};
use rss_ai_news_storage::{
    ArticleRepo, ArticleRepository, ClaimRequest, FeedEntryRepo, FeedEntryRepository,
    FeedSourceRepo, FeedSourceRepository, NewRawArtifact, RawArtifactRepo, RawArtifactRepository,
    ResetFailedFilter, UpdateContentHashOutcome, UpdateLinkHashOutcome,
};
use sqlx::SqlitePool;
use time::{Duration, OffsetDateTime};

#[tokio::test]
async fn raw_artifact_find_by_id_found() {
    let (_dir, pool) = common::make_test_pool().await;
    let repo = RawArtifactRepo::new(pool);
    let id = repo
        .upsert_inline(&artifact("feed_payload", "k1"))
        .await
        .unwrap();

    let found = repo.find_by_id(id).await.unwrap().unwrap();

    assert_eq!(found.artifact_key, "k1");
}

#[tokio::test]
async fn raw_artifact_find_by_id_missing() {
    let (_dir, pool) = common::make_test_pool().await;
    let repo = RawArtifactRepo::new(pool);

    assert!(repo.find_by_id(99).await.unwrap().is_none());
}

#[tokio::test]
async fn reset_failed_resets_all_failed() {
    let (_dir, pool) = common::make_test_pool().await;
    let source_id = common::seed_source(&pool).await;
    insert_entry_state(&pool, source_id, "a", "failed", OffsetDateTime::now_utc()).await;
    insert_entry_state(&pool, source_id, "b", "failed", OffsetDateTime::now_utc()).await;
    let repo = FeedEntryRepo::new(pool.clone());

    let outcome = repo
        .reset_failed_in_window(&ResetFailedFilter::default())
        .await
        .unwrap();

    assert_eq!(outcome.reset, 2);
    // 必须回到 pending_fetch（claim 认的状态），不是死状态 discovered。
    assert_eq!(count_state(&pool, "pending_fetch").await, 2);
    assert_eq!(count_state(&pool, "discovered").await, 0);
}

#[tokio::test]
async fn reset_failed_entries_are_reclaimable() {
    // 回归：reset_failed_in_window 重置后的条目必须能被 extract 的 claim
    // 重新领取（此前重置成 discovered，claim 不认 → 条目卡死，backfill 空操作）。
    let (_dir, pool) = common::make_test_pool().await;
    let source_id = common::seed_source(&pool).await;
    let id_a = insert_entry_state(&pool, source_id, "a", "failed", OffsetDateTime::now_utc()).await;
    // 高 attempt_count 同时验证重置会清零，使其重新落在 claim 的预算内。
    sqlx::query("UPDATE feed_entries SET attempt_count = 9 WHERE id = ?")
        .bind(id_a)
        .execute(&pool)
        .await
        .unwrap();
    let repo = FeedEntryRepo::new(pool.clone());

    repo.reset_failed_in_window(&ResetFailedFilter::default())
        .await
        .unwrap();

    let now = OffsetDateTime::now_utc();
    let claimed = repo
        .claim_pending_fetch(
            &ClaimRequest {
                owner: "test-worker".to_string(),
                now,
                lease_expires_at: now + Duration::minutes(5),
                batch_size: 10,
                max_attempts: 5,
            },
            &[],
        )
        .await
        .unwrap();

    assert_eq!(claimed.len(), 1, "reset 后的条目应被 claim 重新领取");
    assert_eq!(claimed[0].id, id_a);
}

#[tokio::test]
async fn reset_failed_honors_window() {
    let (_dir, pool) = common::make_test_pool().await;
    let source_id = common::seed_source(&pool).await;
    let now = OffsetDateTime::now_utc();
    insert_entry_state(&pool, source_id, "old", "failed", now - Duration::days(3)).await;
    insert_entry_state(&pool, source_id, "new", "failed", now).await;
    let repo = FeedEntryRepo::new(pool.clone());

    let outcome = repo
        .reset_failed_in_window(&ResetFailedFilter {
            date_from: Some(now - Duration::days(1)),
            date_to: None,
            ..ResetFailedFilter::default()
        })
        .await
        .unwrap();

    assert_eq!(outcome.examined, 1);
    assert_eq!(outcome.reset, 1);
}

/// Production rows never set `created_at`: SQLite fills it with
/// `CURRENT_TIMESTAMP` (`YYYY-MM-DD HH:MM:SS`, UTC), while sqlx writes
/// `OffsetDateTime` as RFC3339 with nanoseconds. The window must compare the
/// instants, not the text (D-008: `--date-from 2026-05-01 --date-to 2026-05-01`),
/// and must not use SQLite 3.46 `datetime()`, which turns
/// `2026-04-30T23:59:59.999999+00:00` into `2026-05-01 23:59:59`.
const WINDOW_CASES: [(&str, bool); 11] = [
    ("2026-04-30 23:59:59", false),
    ("2026-04-30T23:59:59.999999+00:00", false),
    ("2026-04-30T23:59:59.999999999Z", false),
    ("2026-05-01 00:00:00", true),
    ("2026-05-01T00:00:00.000000001Z", true),
    ("2026-05-01 12:00:00", true),
    ("2026-05-01 23:59:59", true),
    ("2026-05-01T23:59:59.999999999Z", true),
    ("2026-05-02 00:00:00", false),
    ("2026-05-02T00:00:00Z", false),
    ("2026-05-02 12:00:00", false),
];

fn may_first_day() -> ResetFailedFilter {
    let day = time::Date::from_calendar_date(2026, time::Month::May, 1).unwrap();
    ResetFailedFilter {
        date_from: Some(day.midnight().assume_utc()),
        date_to: Some(day.next_day().unwrap().midnight().assume_utc()),
        ..ResetFailedFilter::default()
    }
}

#[tokio::test]
async fn reset_failed_window_compares_current_timestamp_rows_by_instant() {
    let (_dir, pool) = common::make_test_pool().await;
    let source_id = common::seed_source(&pool).await;
    let entry_id = insert_entry_state(
        &pool,
        source_id,
        "window",
        "failed",
        OffsetDateTime::now_utc(),
    )
    .await;
    let repo = FeedEntryRepo::new(pool.clone());
    for (created_at, in_window) in WINDOW_CASES {
        sqlx::query("UPDATE feed_entries SET created_at = ?, state = 'failed' WHERE id = ?")
            .bind(created_at)
            .bind(entry_id)
            .execute(&pool)
            .await
            .unwrap();
        let outcome = repo.reset_failed_in_window(&may_first_day()).await.unwrap();
        assert_eq!(outcome.reset == 1, in_window, "{created_at}");
        assert_eq!(outcome.examined == 1, in_window, "{created_at}");
    }
}

#[tokio::test]
async fn article_backfill_window_compares_current_timestamp_rows_by_instant() {
    let (_dir, pool) = common::make_test_pool().await;
    let (_rule, _entry, article_id) = common::seed_article(&pool).await;
    let repo = ArticleRepo::new(pool.clone());
    let window = may_first_day();
    for (created_at, in_window) in WINDOW_CASES {
        sqlx::query("UPDATE articles SET created_at = ? WHERE id = ?")
            .bind(created_at)
            .bind(article_id)
            .execute(&pool)
            .await
            .unwrap();
        let rows = repo
            .list_in_window_for_backfill(
                "ai",
                window.date_from,
                window.date_to,
                10,
                0,
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(rows.len() == 1, in_window, "{created_at}");
    }
}

#[tokio::test]
async fn reset_failed_ignores_non_failed() {
    let (_dir, pool) = common::make_test_pool().await;
    let source_id = common::seed_source(&pool).await;
    insert_entry_state(
        &pool,
        source_id,
        "ok",
        "persisted",
        OffsetDateTime::now_utc(),
    )
    .await;
    let repo = FeedEntryRepo::new(pool);

    let outcome = repo
        .reset_failed_in_window(&ResetFailedFilter::default())
        .await
        .unwrap();

    assert_eq!(outcome.examined, 1);
    assert_eq!(outcome.reset, 0);
}

#[tokio::test]
async fn article_backfill_lists_all_non_retired() {
    let (_dir, pool) = common::make_test_pool().await;
    let (_rule, _entry, article_id) = common::seed_article(&pool).await;
    let repo = ArticleRepo::new(pool);

    let rows = repo
        .list_in_window_for_backfill("ai", None, None, 10, 0, Default::default())
        .await
        .unwrap();

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_id, article_id);
}

#[tokio::test]
async fn article_backfill_honors_date_from() {
    let (_dir, pool) = common::make_test_pool().await;
    let (_rule, _entry, article_id) = common::seed_article(&pool).await;
    let now = OffsetDateTime::now_utc();
    sqlx::query("UPDATE articles SET created_at = ? WHERE id = ?")
        .bind(now)
        .bind(article_id)
        .execute(&pool)
        .await
        .unwrap();
    let repo = ArticleRepo::new(pool);

    let rows = repo
        .list_in_window_for_backfill(
            "ai",
            Some(now - Duration::hours(1)),
            None,
            10,
            0,
            Default::default(),
        )
        .await
        .unwrap();

    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn article_backfill_honors_date_to_and_after_id() {
    let (_dir, pool) = common::make_test_pool().await;
    let (_rule, _entry, first) = common::seed_article(&pool).await;
    let second = insert_article_with_hash(&pool, "content-hash-second").await;
    let repo = ArticleRepo::new(pool);

    let rows = repo
        .list_in_window_for_backfill(
            "ai",
            None,
            Some(OffsetDateTime::now_utc() + Duration::days(1)),
            10,
            first,
            Default::default(),
        )
        .await
        .unwrap();

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_id, second);
}

#[tokio::test]
async fn link_hash_reindex_lists_after_id() {
    let (_dir, pool) = common::make_test_pool().await;
    let source_id = common::seed_source(&pool).await;
    let first = common::insert_feed_entry(&pool, source_id, "a", "old-a").await;
    let second = common::insert_feed_entry(&pool, source_id, "b", "old-b").await;
    let repo = FeedEntryRepo::new(pool);

    let rows = repo.list_for_link_hash_reindex(first, 10).await.unwrap();

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, second);
}

#[tokio::test]
async fn update_link_hash_success() {
    let (_dir, pool) = common::make_test_pool().await;
    let source_id = common::seed_source(&pool).await;
    let id = common::insert_feed_entry(&pool, source_id, "a", "old").await;
    let repo = FeedEntryRepo::new(pool.clone());

    assert_eq!(
        repo.update_link_hash(id, "new").await.unwrap(),
        UpdateLinkHashOutcome::Updated
    );
    assert_eq!(entry_link_hash(&pool, id).await, "new");
}

#[tokio::test]
async fn update_link_hash_missing_false() {
    let (_dir, pool) = common::make_test_pool().await;
    let repo = FeedEntryRepo::new(pool);

    assert_eq!(
        repo.update_link_hash(99, "new").await.unwrap(),
        UpdateLinkHashOutcome::Missing
    );
}

#[tokio::test]
async fn update_link_hash_conflict_marks_shadow() {
    let (_dir, pool) = common::make_test_pool().await;
    let source_id = common::seed_source(&pool).await;
    let canonical = common::insert_feed_entry(&pool, source_id, "canonical", "shared").await;
    let candidate = common::insert_feed_entry(&pool, source_id, "candidate", "old").await;
    let repo = FeedEntryRepo::new(pool.clone());

    assert_eq!(
        repo.update_link_hash(candidate, "shared").await.unwrap(),
        UpdateLinkHashOutcome::ConflictShadowed
    );
    assert_eq!(entry_link_hash(&pool, candidate).await, "shared");
    assert!(!entry_link_shadow(&pool, canonical).await);
    assert!(entry_link_shadow(&pool, candidate).await);
}

#[tokio::test]
async fn chained_link_hash_moves_promote_remaining_shadow() {
    let (_dir, pool) = common::make_test_pool().await;
    let source_id = common::seed_source(&pool).await;
    let moving_canonical = common::insert_feed_entry(&pool, source_id, "canonical", "shared").await;
    let remaining = common::insert_feed_entry(&pool, source_id, "remaining", "old").await;
    let repo = FeedEntryRepo::new(pool.clone());

    assert_eq!(
        repo.update_link_hash(remaining, "shared").await.unwrap(),
        UpdateLinkHashOutcome::ConflictShadowed
    );
    assert!(entry_link_shadow(&pool, remaining).await);

    assert_eq!(
        repo.update_link_hash(moving_canonical, "moved")
            .await
            .unwrap(),
        UpdateLinkHashOutcome::Updated
    );
    assert!(
        !entry_link_shadow(&pool, remaining).await,
        "old group 只剩 shadow 时必须在同一 transaction 内 promote"
    );

    let invalid_groups: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM (\
             SELECT link_hash FROM feed_entries GROUP BY link_hash \
             HAVING SUM(CASE WHEN link_dedup_shadow = 0 THEN 1 ELSE 0 END) <> 1\
         )",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(invalid_groups, 0, "每个非空 hash group 恰一 canonical");
}

#[tokio::test]
async fn update_content_hash_updated() {
    let (_dir, pool) = common::make_test_pool().await;
    let (_rule, _entry, id) = common::seed_article(&pool).await;
    let repo = ArticleRepo::new(pool);

    assert_eq!(
        repo.update_content_hash(id, "new-content-hash")
            .await
            .unwrap(),
        UpdateContentHashOutcome::Updated
    );
}

#[tokio::test]
async fn update_content_hash_conflict() {
    let (_dir, pool) = common::make_test_pool().await;
    let (_rule, _entry, id) = common::seed_article(&pool).await;
    let other = insert_article_with_hash(&pool, "other-hash").await;
    let other_hash = article_hash(&pool, other).await;
    let repo = ArticleRepo::new(pool);

    assert_eq!(
        repo.update_content_hash(id, &other_hash).await.unwrap(),
        UpdateContentHashOutcome::Conflict
    );
}

#[tokio::test]
async fn update_content_hash_unchanged() {
    let (_dir, pool) = common::make_test_pool().await;
    let (_rule, _entry, id) = common::seed_article(&pool).await;
    let hash = article_hash(&pool, id).await;
    let repo = ArticleRepo::new(pool);

    assert_eq!(
        repo.update_content_hash(id, &hash).await.unwrap(),
        UpdateContentHashOutcome::Unchanged
    );
}

#[tokio::test]
async fn feed_source_list_all_returns_all_statuses() {
    let (_dir, pool) = common::make_test_pool().await;
    let repo = FeedSourceRepo::new(pool.clone());
    let config_version = common::insert_rule(&pool, "config", "cfg-list-all", "sha-list-all").await;
    repo.upsert(&feed_source(
        "ai",
        "active",
        FeedSourceStatus::Active,
        config_version,
    ))
    .await
    .unwrap();
    repo.upsert(&feed_source(
        "ai",
        "paused",
        FeedSourceStatus::Paused,
        config_version,
    ))
    .await
    .unwrap();

    let rows = repo.list_all().await.unwrap();

    assert_eq!(rows.len(), 2);
}

#[tokio::test]
async fn feed_source_mark_archived_once() {
    let (_dir, pool) = common::make_test_pool().await;
    let repo = FeedSourceRepo::new(pool.clone());
    let config_version = common::insert_rule(&pool, "config", "cfg-archive", "sha-archive").await;
    let id = repo
        .upsert(&feed_source(
            "ai",
            "active",
            FeedSourceStatus::Active,
            config_version,
        ))
        .await
        .unwrap();

    assert!(repo.mark_archived(id).await.unwrap());
    assert!(!repo.mark_archived(id).await.unwrap());
}

#[tokio::test]
async fn feed_source_archived_hidden_from_list_by_category() {
    let (_dir, pool) = common::make_test_pool().await;
    let repo = FeedSourceRepo::new(pool.clone());
    let config_version = common::insert_rule(&pool, "config", "cfg-hidden", "sha-hidden").await;
    let id = repo
        .upsert(&feed_source(
            "ai",
            "active",
            FeedSourceStatus::Active,
            config_version,
        ))
        .await
        .unwrap();
    repo.mark_archived(id).await.unwrap();

    assert!(repo.list_by_category("ai").await.unwrap().is_empty());
}

fn artifact(kind: &str, key: &str) -> NewRawArtifact {
    NewRawArtifact {
        kind: kind.to_string(),
        artifact_key: key.to_string(),
        content_encoding: "utf8".to_string(),
        inline_body: b"body".to_vec(),
        byte_size: 4,
        sha256: format!("sha-{key}"),
        retention_policy: "always".to_string(),
        expires_at: None,
    }
}

async fn insert_entry_state(
    pool: &SqlitePool,
    source_id: i64,
    uid: &str,
    state: &str,
    created_at: OffsetDateTime,
) -> i64 {
    sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO feed_entries (
            source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
            discovered_at, state, dedup_decision, created_at
        )
        VALUES (?, ?, ?, ?, 'title', ?, ?, 'fresh', ?)
        RETURNING id
        "#,
    )
    .bind(source_id)
    .bind(uid)
    .bind(format!("https://example.com/{uid}"))
    .bind(format!("hash-{uid}"))
    .bind(created_at)
    .bind(state)
    .bind(created_at)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn count_state(pool: &SqlitePool, state: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM feed_entries WHERE state = ?")
        .bind(state)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn entry_link_hash(pool: &SqlitePool, id: i64) -> String {
    sqlx::query_scalar("SELECT link_hash FROM feed_entries WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn entry_link_shadow(pool: &SqlitePool, id: i64) -> bool {
    let value: i64 = sqlx::query_scalar("SELECT link_dedup_shadow FROM feed_entries WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    value != 0
}

async fn insert_article_with_hash(pool: &SqlitePool, hash: &str) -> i64 {
    let rule = common::insert_rule(pool, "extractor", hash, &format!("sha-{hash}")).await;
    let source = common::seed_source(pool).await;
    let entry = common::insert_feed_entry(pool, source, hash, &format!("link-{hash}")).await;
    common::insert_article(pool, hash, entry, rule)
        .await
        .unwrap()
}

async fn article_hash(pool: &SqlitePool, id: i64) -> String {
    sqlx::query_scalar("SELECT content_hash FROM articles WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn feed_source(
    category_key: &str,
    source_key: &str,
    status: FeedSourceStatus,
    config_version: i64,
) -> FeedSource {
    let now = OffsetDateTime::now_utc();
    FeedSource {
        id: 0,
        category_key: category_key.to_string(),
        source_key: source_key.to_string(),
        display_name: source_key.to_string(),
        feed_url: format!("https://example.com/{source_key}.xml"),
        feed_kind: FeedKind::Rss,
        status,
        priority: 1,
        etag: None,
        last_modified: None,
        newest_omitted_unix_s: None,
        last_fetched_at: None,
        last_success_at: None,
        consecutive_failures: 0,
        last_error: None,
        last_error_kind: None,
        config_version,
        created_at: now,
        updated_at: now,
    }
}
