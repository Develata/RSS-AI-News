//! DR-S4: legacy `feed_entries.state = 'discovered'` rows, on both dialects.
//!
//! Up to v0.5.2 `reset_failed_in_window` (`backfill --target extract`) reset
//! `failed` rows to 'discovered', which no claim, reclaim or backfill path
//! consumes. The same backfill moves them to 'pending_fetch' only when asked
//! (`--include-legacy-discovered`, `ResetFailedFilter::include_legacy_discovered`),
//! inside its time window, and guarded: only a canonical row with no article,
//! no lease and no other row of its link holding an article is moved; every
//! other 'discovered' row is left in place and counted. Without the flag a
//! routine extract backfill touches none of them.

mod common;

use rss_ai_news_storage::{
    ClaimRequest, FeedEntryRepo, FeedEntryRepository, ResetFailedFilter, StoragePool,
};
use time::{Duration, OffsetDateTime};

/// Explicit ids and literal values, shared by both dialects.
///
/// | entry | state        | why                                              |
/// |-------|--------------|--------------------------------------------------|
/// | 9201  | discovered   | canonical, no article, no lease → recovered      |
/// | 9202  | discovered   | shadow of 9203's link → left                     |
/// | 9203  | persisted    | canonical of `lh-dup`, article 9301              |
/// | 9204  | discovered   | origin of article 9302 → left                    |
/// | 9205  | discovered   | holds a lease → left                             |
/// | 9206  | discovered   | canonical, but shadow 9207 of its link has 9303 → left |
/// | 9207  | persisted    | shadow of `lh-x`, article 9303                   |
/// | 9208  | failed       | reset as before                                  |
const SEED: &str = "
INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status)
VALUES (9001, 'config', 'dr-s4-config', 'c', 'dr-s4-config-sha', 'superseded'),
       (9002, 'extractor', 'dr-s4-extractor', 'e', 'dr-s4-extractor-sha', 'superseded');
INSERT INTO feed_sources (id, category_key, source_key, display_name, feed_url, feed_kind, config_version)
VALUES (9101, 'ai', 'dr-s4-src', 'S', 'https://example.test/s4.xml', 'rss', 9001);
INSERT INTO feed_entries (id, source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
                          discovered_at, state, dedup_decision, attempt_count, link_dedup_shadow)
VALUES (9201, 9101, 'u1', 'https://example.test/1', 'lh-1', 't', '2026-01-01T00:00:00Z', 'discovered', 'fresh', 0, FALSE),
       (9203, 9101, 'u3', 'https://example.test/dup', 'lh-dup', 't', '2026-01-01T00:00:00Z', 'persisted', 'fresh', 1, FALSE),
       (9202, 9101, 'u2', 'https://example.test/dup', 'lh-dup', 't', '2026-01-01T00:00:00Z', 'discovered', 'fresh', 0, TRUE),
       (9204, 9101, 'u4', 'https://example.test/4', 'lh-4', 't', '2026-01-01T00:00:00Z', 'discovered', 'fresh', 0, FALSE),
       (9205, 9101, 'u5', 'https://example.test/5', 'lh-5', 't', '2026-01-01T00:00:00Z', 'discovered', 'fresh', 0, FALSE),
       (9206, 9101, 'u6', 'https://example.test/x', 'lh-x', 't', '2026-01-01T00:00:00Z', 'discovered', 'fresh', 0, FALSE),
       (9207, 9101, 'u7', 'https://example.test/x', 'lh-x', 't', '2026-01-01T00:00:00Z', 'persisted', 'fresh', 1, TRUE),
       (9208, 9101, 'u8', 'https://example.test/8', 'lh-8', 't', '2026-01-01T00:00:00Z', 'failed', 'fresh', 5, FALSE);
INSERT INTO articles (id, content_hash, canonical_link, title, body_text, extractor_strategy,
                      extractor_version, content_quality, origin_feed_entry_id)
VALUES (9301, 'dr-s4-dup', 'https://example.test/dup', 't', 'b', 'readability', 9002, 'high', 9203),
       (9302, 'dr-s4-4', 'https://example.test/4', 't', 'b', 'readability', 9002, 'high', 9204),
       (9303, 'dr-s4-x', 'https://example.test/x', 't', 'b', 'readability', 9002, 'high', 9207);
UPDATE feed_entries SET article_id = 9301 WHERE id = 9203;
UPDATE feed_entries SET article_id = 9303 WHERE id = 9207;
UPDATE feed_entries SET lease_owner = 'someone', lease_expires_at = '2000-01-01T00:00:00Z'
WHERE id = 9205;
";

const LEFT_IN_PLACE: [i64; 4] = [9202, 9204, 9205, 9206];

async fn states(pool: &StoragePool) -> Vec<(i64, String)> {
    let sql = "SELECT id, state FROM feed_entries ORDER BY id";
    match pool {
        StoragePool::Sqlite(p) => sqlx::query_as(sql).fetch_all(p).await,
        StoragePool::Postgres(p) => sqlx::query_as(sql).fetch_all(p).await,
    }
    .expect("states")
}

async fn seed(pool: &StoragePool) {
    match pool {
        StoragePool::Sqlite(p) => sqlx::raw_sql(SEED).execute(p).await.map(drop),
        StoragePool::Postgres(p) => sqlx::raw_sql(SEED).execute(p).await.map(drop),
    }
    .expect("seed");
}

fn with_flag() -> ResetFailedFilter {
    ResetFailedFilter {
        include_legacy_discovered: true,
        ..ResetFailedFilter::default()
    }
}

async fn a_routine_extract_backfill_leaves_legacy_rows_alone(pool: &StoragePool) {
    let repo = FeedEntryRepo::new_with_storage(pool.clone());
    let outcome = repo
        .reset_failed_in_window(&ResetFailedFilter::default())
        .await
        .expect("reset");
    assert_eq!(outcome.examined, 8);
    assert_eq!(outcome.reset, 1, "only the failed row 9208");
    assert_eq!(outcome.discovered_reset, 0);
    assert_eq!(
        outcome.discovered_skipped, 5,
        "every discovered row counted"
    );
    for (id, state) in states(pool).await {
        let expected = match id {
            9208 => "pending_fetch",
            9203 | 9207 => "persisted",
            9201 => "discovered",
            _ if LEFT_IN_PLACE.contains(&id) => "discovered",
            other => panic!("unexpected row {other}"),
        };
        assert_eq!(state, expected, "entry {id}");
    }
}

async fn legacy_discovered_rows_are_recovered_only_when_safe(pool: &StoragePool) {
    let repo = FeedEntryRepo::new_with_storage(pool.clone());
    let outcome = repo
        .reset_failed_in_window(&with_flag())
        .await
        .expect("reset");
    assert_eq!(outcome.examined, 8);
    assert_eq!(outcome.reset, 2, "9208 failed + 9201 discovered");
    assert_eq!(outcome.discovered_reset, 1);
    assert_eq!(outcome.discovered_skipped, 4);

    for (id, state) in states(pool).await {
        let expected = match id {
            9201 | 9208 => "pending_fetch",
            9203 | 9207 => "persisted",
            _ if LEFT_IN_PLACE.contains(&id) => "discovered",
            other => panic!("unexpected row {other}"),
        };
        assert_eq!(state, expected, "entry {id}");
    }

    // The recovered row is claimable by extract with a fresh budget.
    let now = OffsetDateTime::now_utc();
    let mut claimed: Vec<i64> = repo
        .claim_pending_fetch(
            &ClaimRequest {
                owner: "dr-s4".to_string(),
                now,
                lease_expires_at: now + Duration::minutes(5),
                batch_size: 10,
                max_attempts: 5,
            },
            &[],
        )
        .await
        .expect("claim")
        .into_iter()
        .map(|row| row.id)
        .collect();
    claimed.sort_unstable();
    assert_eq!(claimed, vec![9201, 9208]);

    // A second backfill changes nothing more.
    let again = repo
        .reset_failed_in_window(&with_flag())
        .await
        .expect("reset again");
    assert_eq!(again.reset, 0);
    assert_eq!(again.discovered_reset, 0);
    assert_eq!(again.discovered_skipped, 4);
}

async fn window_bounds_legacy_rows(pool: &StoragePool) {
    // With the flag, the recoverable row 9201 created before the window stays
    // `discovered`; the failed row inside the window is reset as usual.
    let backdate = "UPDATE feed_entries SET created_at = '2020-01-01 00:00:00' WHERE id = 9201";
    match pool {
        StoragePool::Sqlite(p) => sqlx::query(backdate).execute(p).await.map(drop),
        StoragePool::Postgres(p) => sqlx::query(backdate).execute(p).await.map(drop),
    }
    .expect("backdate 9201");
    let repo = FeedEntryRepo::new_with_storage(pool.clone());
    let outcome = repo
        .reset_failed_in_window(&ResetFailedFilter {
            date_from: Some(OffsetDateTime::now_utc() - Duration::days(1)),
            ..with_flag()
        })
        .await
        .expect("reset");
    assert_eq!(
        (
            outcome.examined,
            outcome.reset,
            outcome.discovered_reset,
            outcome.discovered_skipped
        ),
        (7, 1, 0, 4)
    );
    let states = states(pool).await;
    assert!(states.contains(&(9201, "discovered".to_string())));
    assert!(states.contains(&(9208, "pending_fetch".to_string())));
}

/// DR-S4b (review R6): v0.10.4 inserted the article before pointing its
/// entry at it, so a crash between the two left `articles.origin_feed_entry_id
/// = 9207` with `9207.article_id` NULL. 9207's link (shared with 9206) is
/// then still taken, and 9206 must stay `discovered`.
async fn a_sibling_that_is_only_an_articles_origin_still_holds_the_link(pool: &StoragePool) {
    let detach = "UPDATE feed_entries SET article_id = NULL WHERE id = 9207";
    match pool {
        StoragePool::Sqlite(p) => sqlx::query(detach).execute(p).await.map(drop),
        StoragePool::Postgres(p) => sqlx::query(detach).execute(p).await.map(drop),
    }
    .expect("detach 9207 from its article");
    let outcome = FeedEntryRepo::new_with_storage(pool.clone())
        .reset_failed_in_window(&with_flag())
        .await
        .expect("reset");
    assert_eq!(
        (
            outcome.reset,
            outcome.discovered_reset,
            outcome.discovered_skipped
        ),
        (2, 1, 4)
    );
    let states = states(pool).await;
    assert!(
        states.contains(&(9206, "discovered".to_string())),
        "{states:?}"
    );
    assert!(states.contains(&(9201, "pending_fetch".to_string())));
}

/// The other half of the sibling check: 9207 only references an article
/// that originates elsewhere (as a dedup-skipped entry does). It still
/// holds the link, so 9206 stays `discovered`.
async fn a_sibling_that_only_references_an_article_still_holds_the_link(pool: &StoragePool) {
    let elsewhere = "UPDATE articles SET origin_feed_entry_id = 9203 WHERE id = 9303";
    match pool {
        StoragePool::Sqlite(p) => sqlx::query(elsewhere).execute(p).await.map(drop),
        StoragePool::Postgres(p) => sqlx::query(elsewhere).execute(p).await.map(drop),
    }
    .expect("move 9303's origin away from 9207");
    let outcome = FeedEntryRepo::new_with_storage(pool.clone())
        .reset_failed_in_window(&with_flag())
        .await
        .expect("reset");
    assert_eq!(
        (
            outcome.reset,
            outcome.discovered_reset,
            outcome.discovered_skipped
        ),
        (2, 1, 4)
    );
    assert!(
        states(pool)
            .await
            .contains(&(9206, "discovered".to_string()))
    );
}

#[tokio::test]
async fn sqlite_a_sibling_that_only_references_an_article_still_holds_the_link() {
    let (_dir, raw) = common::make_test_pool().await;
    let pool = StoragePool::Sqlite(raw);
    seed(&pool).await;
    a_sibling_that_only_references_an_article_still_holds_the_link(&pool).await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_a_sibling_that_only_references_an_article_still_holds_the_link() {
    let ctx = common::pg::make_pg_test_pool().await;
    seed(ctx.storage_pool()).await;
    a_sibling_that_only_references_an_article_still_holds_the_link(ctx.storage_pool()).await;
    ctx.cleanup().await;
}

#[tokio::test]
async fn sqlite_a_sibling_that_is_only_an_articles_origin_still_holds_the_link() {
    let (_dir, raw) = common::make_test_pool().await;
    let pool = StoragePool::Sqlite(raw);
    seed(&pool).await;
    a_sibling_that_is_only_an_articles_origin_still_holds_the_link(&pool).await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_a_sibling_that_is_only_an_articles_origin_still_holds_the_link() {
    let ctx = common::pg::make_pg_test_pool().await;
    seed(ctx.storage_pool()).await;
    a_sibling_that_is_only_an_articles_origin_still_holds_the_link(ctx.storage_pool()).await;
    ctx.cleanup().await;
}

#[tokio::test]
async fn sqlite_a_routine_extract_backfill_leaves_legacy_rows_alone() {
    let (_dir, raw) = common::make_test_pool().await;
    let pool = StoragePool::Sqlite(raw);
    seed(&pool).await;
    a_routine_extract_backfill_leaves_legacy_rows_alone(&pool).await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_a_routine_extract_backfill_leaves_legacy_rows_alone() {
    let ctx = common::pg::make_pg_test_pool().await;
    seed(ctx.storage_pool()).await;
    a_routine_extract_backfill_leaves_legacy_rows_alone(ctx.storage_pool()).await;
    ctx.cleanup().await;
}

#[tokio::test]
async fn sqlite_legacy_discovered_rows_are_recovered_only_when_safe() {
    let (_dir, raw) = common::make_test_pool().await;
    let pool = StoragePool::Sqlite(raw);
    seed(&pool).await;
    legacy_discovered_rows_are_recovered_only_when_safe(&pool).await;
}

#[tokio::test]
async fn sqlite_window_bounds_legacy_rows() {
    let (_dir, raw) = common::make_test_pool().await;
    let pool = StoragePool::Sqlite(raw);
    seed(&pool).await;
    window_bounds_legacy_rows(&pool).await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_legacy_discovered_rows_are_recovered_only_when_safe() {
    let ctx = common::pg::make_pg_test_pool().await;
    seed(ctx.storage_pool()).await;
    legacy_discovered_rows_are_recovered_only_when_safe(ctx.storage_pool()).await;
    ctx.cleanup().await;
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_window_bounds_legacy_rows() {
    let ctx = common::pg::make_pg_test_pool().await;
    seed(ctx.storage_pool()).await;
    window_bounds_legacy_rows(ctx.storage_pool()).await;
    ctx.cleanup().await;
}
