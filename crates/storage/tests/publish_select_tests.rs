mod common;

use std::num::NonZeroU32;

use rss_ai_news_storage::{PublishItemRepo, PublishItemRepository};
use sqlx::SqlitePool;
use time::{Duration, OffsetDateTime};

use common::{insert_rule, make_test_pool};

const LIMIT_10: NonZeroU32 = match NonZeroU32::new(10) {
    Some(v) => v,
    None => unreachable!(),
};

fn since_all() -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH
}

fn until_future() -> OffsetDateTime {
    OffsetDateTime::now_utc() + Duration::days(365)
}

// A window inside one second catches RFC3339 text ordering and millisecond
// rounding. Test both selection paths, including offset and discovery fallback.
#[tokio::test]
async fn sqlite_publish_window_compares_source_instants_at_stored_precision() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let second = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
    let since = second + Duration::nanoseconds(120_000_000);
    let until = second + Duration::nanoseconds(120_000_100);

    for ai in [true, false] {
        let mut expected = Vec::new();
        for (name, at, included) in [
            ("before", since - Duration::NANOSECOND, false),
            ("from", since, true),
            ("inside", since + Duration::NANOSECOND, true),
            ("until", until, true),
            ("future", until + Duration::NANOSECOND, false),
        ] {
            let key = format!("{ai}-{name}");
            let id = if ai {
                seed_ai_article(&pool, "ai", &key, "ready_for_publish", 80, 1).await
            } else {
                seed_passthrough_article(&pool, "ai", &key, "persisted").await
            };
            if included {
                expected.push(id);
            }
            if name == "inside" {
                let offset = time::UtcOffset::from_hms(-15, -30, 0).unwrap();
                sqlx::query("UPDATE feed_entries SET discovered_at = ? WHERE id = (SELECT origin_feed_entry_id FROM articles WHERE id = ?)")
                    .bind(at.to_offset(offset))
                    .bind(id)
                    .execute(&pool)
                    .await
                    .unwrap();
            } else {
                set_feed_entry_published_at(&pool, id, at).await;
            }
        }
        let rows = if ai {
            repo.select_ai_path_candidates("ai", 0, since, until, LIMIT_10)
                .await
        } else {
            repo.select_ai_off_passthrough_candidates("ai", since, until, LIMIT_10)
                .await
        }
        .unwrap();
        let mut actual: Vec<_> = rows.iter().map(|row| row.article_id).collect();
        actual.sort_unstable();
        assert_eq!(actual, expected, "AI path: {ai}");
    }
}

#[tokio::test]
async fn selection_uses_the_first_highest_scoring_eligible_result_per_article() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let id = seed_ai_article(&pool, "ai", "ranked", "ready_for_publish", 60, 1).await;
    let mut expected = None;
    for (model, state, score, keep) in [
        ("first", "succeeded", 85, 1),
        ("tied", "succeeded", 85, 1),
        ("filtered", "succeeded", 100, 0),
        ("failed", "permanent_failed", 99, 1),
    ] {
        let result = sqlx::query_scalar::<_, i64>(
            "INSERT INTO article_ai_results(article_id, prompt_version, output_schema_version, \
             model_id, state, importance_score, keep_decision) \
             SELECT article_id, prompt_version, output_schema_version, ?, ?, ?, ? \
             FROM article_ai_results WHERE article_id = ? ORDER BY id LIMIT 1 RETURNING id",
        )
        .bind(model)
        .bind(state)
        .bind(score)
        .bind(keep)
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        if model == "first" {
            expected = Some(result);
        }
    }
    let rows = repo
        .select_ai_path_candidates("ai", 75, since_all(), until_future(), LIMIT_10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_ai_result_id, expected);
}

#[tokio::test]
async fn select_ai_path_returns_only_ready_for_publish_with_keep_and_min_score() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let keep = seed_ai_article(&pool, "ai", "keep", "ready_for_publish", 90, 1).await;
    seed_ai_article(&pool, "ai", "low", "ready_for_publish", 20, 1).await;
    seed_ai_article(&pool, "ai", "filtered", "ready_for_publish", 95, 0).await;
    seed_ai_article(&pool, "ai", "persisted", "persisted", 99, 1).await;

    let rows = repo
        .select_ai_path_candidates("ai", 50, since_all(), until_future(), LIMIT_10)
        .await
        .expect("selection should succeed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_id, keep);
    assert_eq!(rows[0].importance_score, Some(90));
}

#[tokio::test]
async fn select_ai_path_orders_by_score_desc_then_created_at_desc() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let older = seed_ai_article(&pool, "ai", "older", "ready_for_publish", 80, 1).await;
    let newer = seed_ai_article(&pool, "ai", "newer", "ready_for_publish", 80, 1).await;
    let top = seed_ai_article(&pool, "ai", "top", "ready_for_publish", 95, 1).await;
    set_article_created_at(&pool, older, OffsetDateTime::now_utc() - Duration::hours(2)).await;
    set_article_created_at(&pool, newer, OffsetDateTime::now_utc()).await;

    let ids = repo
        .select_ai_path_candidates("ai", 0, since_all(), until_future(), LIMIT_10)
        .await
        .expect("selection should succeed")
        .into_iter()
        .map(|row| row.article_id)
        .collect::<Vec<_>>();

    assert_eq!(ids, vec![top, newer, older]);
}

#[tokio::test]
async fn select_ai_path_filters_by_category_key() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let ai = seed_ai_article(&pool, "ai", "ai-cat", "ready_for_publish", 90, 1).await;
    seed_ai_article(&pool, "ml", "ml-cat", "ready_for_publish", 95, 1).await;

    let rows = repo
        .select_ai_path_candidates("ai", 0, since_all(), until_future(), LIMIT_10)
        .await
        .expect("selection should succeed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_id, ai);
    assert_eq!(rows[0].category_key, "ai");
}

#[tokio::test]
async fn select_ai_path_filters_out_candidates_older_than_published_since() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let fresh = seed_ai_article(&pool, "ai", "fresh", "ready_for_publish", 80, 1).await;
    let stale = seed_ai_article(&pool, "ai", "stale", "ready_for_publish", 95, 1).await;
    let cutoff = OffsetDateTime::now_utc() - Duration::hours(48);
    set_feed_entry_published_at(&pool, fresh, cutoff + Duration::hours(1)).await;
    set_feed_entry_published_at(&pool, stale, cutoff - Duration::seconds(1)).await;

    let rows = repo
        .select_ai_path_candidates("ai", 0, cutoff, until_future(), LIMIT_10)
        .await
        .expect("selection should succeed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_id, fresh);
}

#[tokio::test]
async fn select_ai_path_filters_out_candidates_newer_than_published_until() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let current = seed_ai_article(&pool, "ai", "current", "ready_for_publish", 80, 1).await;
    let future = seed_ai_article(&pool, "ai", "future", "ready_for_publish", 95, 1).await;
    let until = OffsetDateTime::now_utc();
    set_feed_entry_published_at(&pool, current, until - Duration::seconds(1)).await;
    set_feed_entry_published_at(&pool, future, until + Duration::seconds(1)).await;

    let rows = repo
        .select_ai_path_candidates("ai", 0, since_all(), until, LIMIT_10)
        .await
        .expect("selection should succeed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_id, current);
}

#[tokio::test]
async fn select_ai_off_passthrough_returns_persisted_articles_without_any_ai_row() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let article = seed_passthrough_article(&pool, "ai", "direct", "persisted").await;

    let rows = repo
        .select_ai_off_passthrough_candidates("ai", since_all(), until_future(), LIMIT_10)
        .await
        .expect("selection should succeed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_id, article);
    assert_eq!(rows[0].article_ai_result_id, None);
    assert_eq!(rows[0].importance_score, None);
    assert_eq!(rows[0].summary, "summary direct");
    assert_eq!(rows[0].tags_json, "[]");
}

#[tokio::test]
async fn select_ai_off_passthrough_filters_out_candidates_older_than_published_since() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let fresh = seed_passthrough_article(&pool, "ai", "fresh-direct", "persisted").await;
    let stale = seed_passthrough_article(&pool, "ai", "stale-direct", "persisted").await;
    let cutoff = OffsetDateTime::now_utc() - Duration::hours(48);
    set_feed_entry_published_at(&pool, fresh, cutoff + Duration::hours(1)).await;
    set_feed_entry_published_at(&pool, stale, cutoff - Duration::seconds(1)).await;

    let rows = repo
        .select_ai_off_passthrough_candidates("ai", cutoff, until_future(), LIMIT_10)
        .await
        .expect("selection should succeed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_id, fresh);
}

#[tokio::test]
async fn select_ai_off_passthrough_filters_out_candidates_newer_than_published_until() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let current = seed_passthrough_article(&pool, "ai", "current-direct", "persisted").await;
    let future = seed_passthrough_article(&pool, "ai", "future-direct", "persisted").await;
    let until = OffsetDateTime::now_utc();
    set_feed_entry_published_at(&pool, current, until - Duration::seconds(1)).await;
    set_feed_entry_published_at(&pool, future, until + Duration::seconds(1)).await;

    let rows = repo
        .select_ai_off_passthrough_candidates("ai", since_all(), until, LIMIT_10)
        .await
        .expect("selection should succeed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_id, current);
}

#[tokio::test]
async fn select_ai_off_passthrough_excludes_articles_with_filtered_or_permanent_failed_ai_rows() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let clean = seed_passthrough_article(&pool, "ai", "clean", "persisted").await;
    let filtered = seed_passthrough_article(&pool, "ai", "filtered-direct", "persisted").await;
    let failed = seed_passthrough_article(&pool, "ai", "failed-direct", "persisted").await;
    insert_ai_row(&pool, filtered, "filtered", None, 0).await;
    insert_ai_row(&pool, failed, "permanent_failed", None, 1).await;

    let rows = repo
        .select_ai_off_passthrough_candidates("ai", since_all(), until_future(), LIMIT_10)
        .await
        .expect("selection should succeed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_id, clean);
}

async fn seed_ai_article(
    pool: &SqlitePool,
    category_key: &str,
    content_hash: &str,
    state: &str,
    score: i32,
    keep: i32,
) -> i64 {
    let article_id =
        seed_article(pool, category_key, content_hash, state, Some("summary raw")).await;
    insert_ai_row(pool, article_id, "succeeded", Some(score), keep).await;
    article_id
}

async fn seed_passthrough_article(
    pool: &SqlitePool,
    category_key: &str,
    content_hash: &str,
    state: &str,
) -> i64 {
    seed_article(
        pool,
        category_key,
        content_hash,
        state,
        Some(&format!("summary {content_hash}")),
    )
    .await
}

async fn seed_article(
    pool: &SqlitePool,
    category_key: &str,
    content_hash: &str,
    state: &str,
    summary_raw: Option<&str>,
) -> i64 {
    let config = insert_rule(pool, "config", &format!("cfg-{content_hash}"), content_hash).await;
    let extractor = insert_rule(
        pool,
        "extractor",
        &format!("extractor-{content_hash}"),
        &format!("extractor-sha-{content_hash}"),
    )
    .await;
    let source_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO feed_sources (
            category_key, source_key, display_name, feed_url, feed_kind, config_version
        )
        VALUES (?, ?, ?, ?, 'rss', ?)
        RETURNING id
        "#,
    )
    .bind(category_key)
    .bind(format!("source-{content_hash}"))
    .bind(format!("Source {content_hash}"))
    .bind(format!("https://example.com/{content_hash}.xml"))
    .bind(config)
    .fetch_one(pool)
    .await
    .expect("source should insert");
    let entry_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO feed_entries (
            source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
            summary_raw, discovered_at, state, dedup_decision
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, 'persisted', 'fresh')
        RETURNING id
        "#,
    )
    .bind(source_id)
    .bind(format!("uid-{content_hash}"))
    .bind(format!("https://example.com/{content_hash}"))
    .bind(format!("link-{content_hash}"))
    .bind(format!("title raw {content_hash}"))
    .bind(summary_raw)
    .bind(OffsetDateTime::now_utc())
    .fetch_one(pool)
    .await
    .expect("entry should insert");
    sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO articles (
            content_hash, canonical_link, title, body_text, extractor_strategy,
            extractor_version, content_quality, word_count, origin_feed_entry_id, state
        )
        VALUES (?, ?, ?, ?, 'readability', ?, 'high', 2, ?, ?)
        RETURNING id
        "#,
    )
    .bind(content_hash)
    .bind(format!("https://example.com/article/{content_hash}"))
    .bind(format!("title {content_hash}"))
    .bind(format!("body {content_hash}"))
    .bind(extractor)
    .bind(entry_id)
    .bind(state)
    .fetch_one(pool)
    .await
    .expect("article should insert")
}

async fn insert_ai_row(
    pool: &SqlitePool,
    article_id: i64,
    state: &str,
    score: Option<i32>,
    keep: i32,
) -> i64 {
    let prompt = insert_rule(
        pool,
        "prompt",
        &format!("prompt-{article_id}-{state}"),
        "prompt-sha",
    )
    .await;
    let schema = insert_rule(
        pool,
        "ai_output_schema",
        &format!("schema-{article_id}-{state}"),
        "schema-sha",
    )
    .await;
    sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO article_ai_results (
            article_id, prompt_version, output_schema_version, model_id, state,
            summary, tags_json, importance_score, keep_decision
        )
        VALUES (?, ?, ?, ?, ?, 'ai summary', '["ai"]', ?, ?)
        RETURNING id
        "#,
    )
    .bind(article_id)
    .bind(prompt)
    .bind(schema)
    .bind(format!("model-{state}"))
    .bind(state)
    .bind(score)
    .bind(keep)
    .fetch_one(pool)
    .await
    .expect("AI row should insert")
}

async fn set_article_created_at(pool: &SqlitePool, article_id: i64, created_at: OffsetDateTime) {
    sqlx::query("UPDATE articles SET created_at = ? WHERE id = ?")
        .bind(created_at)
        .bind(article_id)
        .execute(pool)
        .await
        .expect("article timestamp should update");
}

async fn set_feed_entry_published_at(
    pool: &SqlitePool,
    article_id: i64,
    published_at: OffsetDateTime,
) {
    sqlx::query(
        r#"
        UPDATE feed_entries
        SET published_at = ?
        WHERE id = (
            SELECT origin_feed_entry_id FROM articles WHERE id = ?
        )
        "#,
    )
    .bind(published_at)
    .bind(article_id)
    .execute(pool)
    .await
    .expect("feed entry timestamp should update");
}
