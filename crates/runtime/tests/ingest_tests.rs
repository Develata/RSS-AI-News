mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rss_ai_news_config::{RetentionPolicy, SourceSecrets};
use rss_ai_news_domain::SecretString;
use rss_ai_news_domain::dto::feed::FeedFetchRequest;
use rss_ai_news_domain::link_normalizer::normalize_link;
use rss_ai_news_feed::fetcher::RawFeedFetch;
use rss_ai_news_feed::{FeedError, FeedFetcher};
use rss_ai_news_runtime::{IngestFlow, IngestOptions, IngestSourceStatus};
use rss_ai_news_storage::{FeedEntryRepo, FeedEntryRepository, NewFeedEntry, RuleVersionRepo};
use sqlx::SqlitePool;
use time::OffsetDateTime;
use tokio::sync::Mutex;

use common::{
    app_config, category_with_sources, ingest_deps, insert_config_rule, insert_source,
    make_test_pool, make_test_pool_with_connections,
};

const RSS_BODY: &[u8] = include_bytes!("../../feed/tests/fixtures/rss_2.0_minimal.xml");

struct MockFeedFetcher {
    responses: Mutex<HashMap<i64, MockResponse>>,
    /// `(If-None-Match, If-Modified-Since)` inputs of every request.
    validators_sent: Mutex<Vec<(Option<String>, Option<String>)>>,
}

struct MockResponse {
    delay: Duration,
    result: Result<RawFeedFetch, FeedError>,
}

#[async_trait]
impl FeedFetcher for MockFeedFetcher {
    async fn fetch_raw(&self, req: &FeedFetchRequest) -> Result<RawFeedFetch, FeedError> {
        self.validators_sent
            .lock()
            .await
            .push((req.etag.clone(), req.last_modified.clone()));
        let response = {
            let mut guard = self.responses.lock().await;
            guard.remove(&req.source_id)
        };
        let Some(response) = response else {
            return Err(FeedError::ConnectionFailed {
                source: "missing mock response".to_string(),
            });
        };
        if !response.delay.is_zero() {
            tokio::time::sleep(response.delay).await;
        }
        response.result
    }
}

#[tokio::test]
async fn repeated_http_200_amortizes_pool_checkouts_through_the_ingest_flow() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (dir, seed) = make_test_pool().await;
    let config_id = insert_config_rule(&seed).await;
    let source_id = insert_source(&seed, config_id, "s1", "https://example.com/s1.xml").await;
    let checkouts = Arc::new(AtomicUsize::new(0));
    let counter = checkouts.clone();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .before_acquire(move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok(true) })
        })
        .connect_with(SqliteConnectOptions::new().filename(dir.join("test.sqlite")))
        .await
        .unwrap();
    let mut samples = [0; 3];
    // Seed once, then compare two already-known 200 responses. Source updates,
    // run events and both duplicate audits use the same single connection.
    for (round, count) in [1, 1, 193].into_iter().enumerate() {
        let items =
            "<item><guid>known</guid><title>N</title><link>https://example.com/n</link></item>"
                .repeat(count);
        let xml = format!(
            "<rss version='2.0'><channel><title>F</title><link>https://example.com</link><description>F</description>{items}</channel></rss>"
        );
        let before = checkouts.load(Ordering::Relaxed);
        let result = flow(
            pool.clone(),
            RetentionPolicy::OnFailure,
            1,
            category_with_sources(&["s1"]),
            responses([(source_id, ok_payload(source_id, xml.as_bytes()))]),
        )
        .run(IngestOptions::default())
        .await;
        assert_eq!(result.sources_succeeded, 1, "{result:?}");
        assert_eq!(result.entries_inserted, u32::from(round == 0));
        assert_eq!(
            result.entries_uid_dup as usize,
            count - usize::from(round == 0)
        );
        samples[round] = checkouts.load(Ordering::Relaxed) - before;
    }
    let [_, small, large] = samples;
    println!("Full ingest pool checkouts: 1 repeat = {small}, 193 repeats = {large}");
    assert!(
        large > small && large <= small + 8,
        "1 repeat used {small} checkouts; 193 repeats used {large}"
    );
}

#[tokio::test]
async fn feed_metrics_register_only_selected_categories_and_accumulate_confirmed_inserts() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    let make_flow = || {
        flow(
            pool.clone(),
            RetentionPolicy::Always,
            1,
            category_with_sources(&["s1"]),
            responses([(source_id, ok_payload(source_id, RSS_BODY))]),
        )
    };
    let metrics = rss_ai_news_observability::PrometheusMetrics::new();
    let excluded = IngestOptions {
        category_keys: vec!["other".into()],
        ..Default::default()
    };
    make_flow().run_with_metrics(excluded, Some(&metrics)).await;
    assert!(metrics.render().is_empty());

    let idle = IngestOptions {
        max_sources: Some(0),
        ..Default::default()
    };
    make_flow().run_with_metrics(idle, Some(&metrics)).await;
    assert!(
        metrics
            .render()
            .lines()
            .any(|line| line == r#"rss_entry_inserted_total{category="ai"} 0"#)
    );

    for expected_inserts in [3, 0] {
        let summary = make_flow()
            .run_with_metrics(IngestOptions::default(), Some(&metrics))
            .await;
        assert_eq!(summary.entries_inserted, expected_inserts);
    }
    let exported = metrics.render();
    for sample in [
        r#"rss_feed_fetch_total{category="ai",status="succeeded"} 2"#,
        r#"rss_entry_discovered_total{category="ai"} 6"#,
        r#"rss_entry_inserted_total{category="ai"} 3"#,
        r#"rss_entry_dedup_total{category="ai",layer="uid"} 3"#,
    ] {
        assert!(exported.lines().any(|line| line == sample), "{exported}");
    }
}

#[tokio::test]
async fn single_source_200_inserts_all_entries() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s1"]),
        responses([(source_id, ok_payload(source_id, RSS_BODY))]),
    );

    let summary = flow.run(IngestOptions::default()).await;
    let source_row: (Option<OffsetDateTime>, i64) = sqlx::query_as(
        "SELECT last_success_at, consecutive_failures FROM feed_sources WHERE id = ?",
    )
    .bind(source_id)
    .fetch_one(&pool)
    .await
    .expect("source should be readable");
    let artifact_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM raw_artifacts WHERE kind = 'feed_payload'")
            .fetch_one(&pool)
            .await
            .expect("artifact count should be readable");

    assert_eq!(summary.entries_inserted, 3);
    assert_eq!(summary.sources_succeeded, 1);
    assert!(source_row.0.is_some());
    assert_eq!(source_row.1, 0);
    assert_eq!(artifact_count, 1);
}

/// DR-S5: a GBK feed without BOM or XML declaration, whose response says
/// `charset=GBK`, is decoded by that charset, and the payload artifact
/// records it for replay.
#[tokio::test]
async fn gbk_feed_decodes_by_the_response_charset_and_records_it() {
    const GBK_FEED: &[u8] =
        include_bytes!("../../feed/tests/fixtures/rss_2.0_gbk_no_declaration.xml");
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    let mut response = raw(source_id, GBK_FEED.to_vec());
    response.content_type = Some("application/rss+xml; charset=GBK".to_string());
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        1,
        category_with_sources(&["s1"]),
        responses([(
            source_id,
            MockResponse {
                delay: Duration::ZERO,
                result: Ok(response),
            },
        )]),
    );

    let summary = flow.run(IngestOptions::default()).await;
    assert_eq!(summary.entries_inserted, 1);
    let title: String =
        sqlx::query_scalar("SELECT title_raw FROM feed_entries WHERE source_id = ?")
            .bind(source_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(title, "中文标题：量子计算新进展");
    let content_encoding: String = sqlx::query_scalar(
        "SELECT content_encoding FROM raw_artifacts WHERE kind = 'feed_payload'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(content_encoding, "charset=GBK");
}

/// DR-S5b: a JSON Feed with a non-ASCII title served with a mislabelled
/// Latin-1 charset keeps its UTF-8 title: JSON is never transcoded.
#[tokio::test]
async fn json_feed_title_stays_utf8_under_a_mislabelled_latin1_header() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.json").await;
    let body = "{\"version\":\"https://jsonfeed.org/version/1.1\",\"title\":\"t\",\
                \"items\":[{\"id\":\"j-1\",\"url\":\"https://example.com/j/1\",\
                \"title\":\"Café 咖啡\"}]}";
    let mut response = raw(source_id, body.as_bytes().to_vec());
    response.content_type = Some("application/feed+json; charset=ISO-8859-1".to_string());
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        1,
        category_with_sources(&["s1"]),
        responses([(
            source_id,
            MockResponse {
                delay: Duration::ZERO,
                result: Ok(response),
            },
        )]),
    );

    let summary = flow.run(IngestOptions::default()).await;
    assert_eq!(summary.entries_inserted, 1);
    let title: String =
        sqlx::query_scalar("SELECT title_raw FROM feed_entries WHERE source_id = ?")
            .bind(source_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(title, "Café 咖啡");
}

#[tokio::test]
async fn feed_entry_persist_error_marks_source_failed() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(
        &pool,
        config_id,
        "persist-fail",
        "https://example.com/fail.xml",
    )
    .await;
    sqlx::query(
        "CREATE TRIGGER fail_feed_entry_insert BEFORE INSERT ON feed_entries \
         BEGIN SELECT RAISE(ABORT, 'forced feed entry persist failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["persist-fail"]),
        responses([(source_id, ok_payload(source_id, RSS_BODY))]),
    );

    let summary = flow.run(IngestOptions::default()).await;
    assert_eq!(summary.sources_succeeded, 0);
    assert_eq!(summary.sources_failed, 1);
    assert_eq!(
        summary.failure_samples[0].status,
        IngestSourceStatus::Failed
    );
    let source_failures: i64 =
        sqlx::query_scalar("SELECT consecutive_failures FROM feed_sources WHERE id = ?")
            .bind(source_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(source_failures, 1);
    let event_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM run_events WHERE event_kind = 'source_persist_failed'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(event_count, 1);
}

#[tokio::test]
async fn single_source_304_marks_not_modified_no_entries() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s1"]),
        responses([(source_id, not_modified(source_id))]),
    );

    let summary = flow.run(IngestOptions::default()).await;
    let last_success_at: Option<OffsetDateTime> =
        sqlx::query_scalar("SELECT last_success_at FROM feed_sources WHERE id = ?")
            .bind(source_id)
            .fetch_one(&pool)
            .await
            .expect("source should be readable");

    assert_eq!(summary.entries_inserted, 0);
    assert_eq!(summary.sources_not_modified, 1);
    assert!(last_success_at.is_some());
}

/// A7: a 304 without `ETag` / `Last-Modified` keeps the stored validators, so
/// the next request is still conditional.
#[tokio::test]
async fn not_modified_without_validators_keeps_them_for_the_next_request() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    sqlx::query("UPDATE feed_sources SET etag = '\"e1\"', last_modified = 'lm-1' WHERE id = ?")
        .bind(source_id)
        .execute(&pool)
        .await
        .unwrap();
    let bare_304 = || MockResponse {
        delay: Duration::ZERO,
        result: Ok(RawFeedFetch {
            source_id,
            http_status: 304,
            etag: None,
            last_modified: None,
            not_modified: true,
            raw_payload_bytes: None,
            content_type: None,
        }),
    };
    let fetcher = Arc::new(MockFeedFetcher {
        responses: Mutex::new(responses([(source_id, bare_304())])),
        validators_sent: Mutex::default(),
    });
    let app = Arc::new(app_config(RetentionPolicy::Always, 1));
    let ctx = Arc::new(ingest_deps(pool.clone(), app, fetcher.clone()));
    let flow = IngestFlow::new(ctx, vec![category_with_sources(&["s1"])]);

    assert_eq!(
        flow.run(IngestOptions::default())
            .await
            .sources_not_modified,
        1
    );
    let stored: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT etag, last_modified FROM feed_sources WHERE id = ?")
            .bind(source_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        stored,
        (Some("\"e1\"".to_string()), Some("lm-1".to_string()))
    );

    fetcher.responses.lock().await.insert(source_id, bare_304());
    flow.run(IngestOptions::default()).await;
    let sent = fetcher.validators_sent.lock().await.clone();
    let expected = (Some("\"e1\"".to_string()), Some("lm-1".to_string()));
    assert_eq!(sent, vec![expected.clone(), expected]);
}

#[tokio::test]
async fn source_state_write_failure_after_304_is_a_storage_failure() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    // Fail exactly the success write-back (it is the only update setting it).
    sqlx::query(
        "CREATE TRIGGER fail_success_writeback BEFORE UPDATE ON feed_sources \
         WHEN NEW.last_success_at IS NOT NULL \
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s1"]),
        responses([(source_id, not_modified(source_id))]),
    );

    let summary = flow.run(IngestOptions::default()).await;

    assert_eq!(summary.sources_not_modified, 0, "not reported as a success");
    assert_eq!(summary.sources_failed, 1);
    assert_eq!(summary.sources_storage_failed, 1);
}

#[tokio::test]
async fn source_state_write_failure_after_200_is_a_storage_failure() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    sqlx::query(
        "CREATE TRIGGER fail_success_writeback BEFORE UPDATE ON feed_sources \
         WHEN NEW.last_success_at IS NOT NULL \
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s1"]),
        responses([(source_id, ok_payload(source_id, RSS_BODY))]),
    );

    let metrics = rss_ai_news_observability::InMemoryMetrics::default();
    let summary = flow
        .run_with_metrics(IngestOptions::default(), Some(&metrics))
        .await;
    assert_eq!(
        metrics.counter_total(
            "rss_feed_fetch_total",
            &[("category", "ai"), ("status", "failed")]
        ),
        1
    );
    assert_eq!(
        metrics.counter_total("rss_entry_inserted_total", &[("category", "ai")]),
        3
    );

    // Entries were stored, but the source state was not: not a success.
    assert!(summary.entries_inserted > 0);
    assert_eq!(summary.sources_succeeded, 0);
    assert_eq!(summary.sources_failed, 1);
    assert_eq!(summary.sources_storage_failed, 1);
}

/// A6: a source write-back that matches zero rows (`Ok(false)`) did not record
/// the source state; it must not be reported as a success.
#[tokio::test]
async fn source_success_writeback_matching_no_row_is_a_storage_failure() {
    for response in [not_modified as fn(i64) -> MockResponse, |id| {
        ok_payload(id, RSS_BODY)
    }] {
        let (_dir, pool) = make_test_pool().await;
        let config_id = insert_config_rule(&pool).await;
        let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
        // RAISE(IGNORE) skips the row silently: the UPDATE reports 0 rows.
        sqlx::query(
            "CREATE TRIGGER skip_success_writeback BEFORE UPDATE ON feed_sources \
             WHEN NEW.last_success_at IS NOT NULL \
             BEGIN SELECT RAISE(IGNORE); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let flow = flow(
            pool.clone(),
            RetentionPolicy::Always,
            2,
            category_with_sources(&["s1"]),
            responses([(source_id, response(source_id))]),
        );

        let summary = flow.run(IngestOptions::default()).await;

        assert_eq!(summary.sources_succeeded + summary.sources_not_modified, 0);
        assert_eq!(summary.sources_failed, 1);
        assert_eq!(summary.sources_storage_failed, 1);
        assert_eq!(
            summary.failure_samples[0].error_kind.as_deref(),
            Some("integrity")
        );
    }
}

#[tokio::test]
async fn source_failure_writeback_matching_no_row_is_a_storage_failure() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    sqlx::query(
        "CREATE TRIGGER skip_failure_writeback BEFORE UPDATE ON feed_sources \
         WHEN NEW.consecutive_failures > OLD.consecutive_failures \
         BEGIN SELECT RAISE(IGNORE); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s1"]),
        responses([(
            source_id,
            MockResponse {
                delay: Duration::ZERO,
                result: Err(FeedError::HttpStatus { code: 503 }),
            },
        )]),
    );

    let summary = flow.run(IngestOptions::default()).await;

    assert_eq!(summary.sources_failed, 1);
    assert_eq!(summary.sources_storage_failed, 1);
}

/// A6: a source row that cannot be read back after its upsert is a storage
/// integrity failure of that source, not a panic of the whole ingest.
#[tokio::test]
async fn unreadable_upserted_source_fails_that_source_without_panicking() {
    let (_dir, pool) = make_test_pool().await;
    insert_config_rule(&pool).await;
    // RETURNING reports the inserted id; the AFTER trigger then removes the row.
    sqlx::query(
        "CREATE TRIGGER vanish_after_insert AFTER INSERT ON feed_sources \
         WHEN NEW.source_key = 'ghost' \
         BEGIN DELETE FROM feed_sources WHERE id = NEW.id; END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["ghost"]),
        responses([]),
    );

    let summary = flow.run(IngestOptions::default()).await;

    assert_eq!(summary.sources_attempted, 1);
    assert_eq!(summary.sources_failed, 1);
    assert_eq!(summary.sources_storage_failed, 1);
    assert_eq!(
        summary.failure_samples[0].error_kind.as_deref(),
        Some("integrity")
    );
}

#[tokio::test]
async fn existing_source_is_synced_from_current_config_before_fetch() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "{RSSHUB}/s1.xml").await;
    sqlx::query(
        "UPDATE feed_sources SET consecutive_failures = 3, last_error = 'Feed URL 无效', last_error_kind = 'invalid_url' WHERE id = ?",
    )
    .bind(source_id)
    .execute(&pool)
    .await
    .expect("seed stale source error");

    let mut category = category_with_sources(&["s1"]);
    category.sources[0].feed_url = "http://rsshub:1200/s1.xml".to_string();
    let mut source_secrets = SourceSecrets::default();
    source_secrets.insert_rsshub_access_key("ai", "s1", SecretString::new("test-key"));
    let flow = flow_with_source_secrets(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category,
        responses([(source_id, ok_payload(source_id, RSS_BODY))]),
        source_secrets,
    );

    let summary = flow.run(IngestOptions::default()).await;
    let source_row: (String, i64, Option<String>) = sqlx::query_as(
        "SELECT feed_url, consecutive_failures, last_error_kind FROM feed_sources WHERE id = ?",
    )
    .bind(source_id)
    .fetch_one(&pool)
    .await
    .expect("source should be readable");

    assert_eq!(summary.sources_succeeded, 1);
    assert_eq!(source_row.0, "http://rsshub:1200/s1.xml");
    assert_eq!(source_row.1, 0);
    assert_eq!(source_row.2, None);
}

#[tokio::test]
async fn single_source_5xx_marks_failed_writes_event() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s1"]),
        responses([(
            source_id,
            MockResponse {
                delay: Duration::ZERO,
                result: Err(FeedError::HttpStatus { code: 503 }),
            },
        )]),
    );

    let summary = flow.run(IngestOptions::default()).await;
    let failures: i64 =
        sqlx::query_scalar("SELECT consecutive_failures FROM feed_sources WHERE id = ?")
            .bind(source_id)
            .fetch_one(&pool)
            .await
            .expect("source should be readable");
    let event_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM run_events WHERE event_kind = 'source_fetch_failed'",
    )
    .fetch_one(&pool)
    .await
    .expect("event count should be readable");

    assert_eq!(
        summary.failure_samples[0].status,
        IngestSourceStatus::Failed
    );
    assert_eq!(failures, 1);
    assert_eq!(event_count, 1);
}

#[tokio::test]
async fn link_hash_dup_skipped_aggregated_event() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    let link = normalize_link("https://example.com/rss/1").expect("link should normalize");
    FeedEntryRepo::new(pool.clone())
        .insert_if_new(&new_entry(
            source_id,
            "existing-uid",
            &link.normalized,
            &link.link_hash,
        ))
        .await
        .expect("seed entry should insert");
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s1"]),
        responses([(
            source_id,
            ok_payload(
                source_id,
                single_item("rss-new", "https://example.com/rss/1").as_bytes(),
            ),
        )]),
    );

    let summary = flow.run(IngestOptions::default()).await;
    let context_json: String = sqlx::query_scalar(
        "SELECT context_json FROM run_events WHERE event_kind = 'entry_dedup_skipped'",
    )
    .fetch_one(&pool)
    .await
    .expect("dedup event should exist");

    assert_eq!(summary.entries_inserted, 0);
    assert_eq!(summary.entries_link_dup, 1);
    assert!(context_json.contains("link_dup"));
}

#[tokio::test]
async fn uid_dup_skipped_aggregated_event() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    let seeded_link = normalize_link("https://example.com/seed").expect("link should normalize");
    FeedEntryRepo::new(pool.clone())
        .insert_if_new(&new_entry(
            source_id,
            "rss-1",
            &seeded_link.normalized,
            &seeded_link.link_hash,
        ))
        .await
        .expect("seed entry should insert");
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s1"]),
        responses([(
            source_id,
            ok_payload(
                source_id,
                single_item("rss-1", "https://example.com/rss/uid-new").as_bytes(),
            ),
        )]),
    );

    let summary = flow.run(IngestOptions::default()).await;
    let context_json: String = sqlx::query_scalar(
        "SELECT context_json FROM run_events WHERE event_kind = 'entry_dedup_skipped'",
    )
    .fetch_one(&pool)
    .await
    .expect("dedup event should exist");

    assert_eq!(summary.entries_inserted, 0);
    assert_eq!(summary.entries_uid_dup, 1);
    assert!(context_json.contains("uid_dup"));
}

#[tokio::test]
async fn parse_failure_keeps_artifact_marks_failed() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s1"]),
        responses([(source_id, ok_payload(source_id, b"<<not xml>>"))]),
    );

    let summary = flow.run(IngestOptions::default()).await;
    let artifact_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM raw_artifacts WHERE kind = 'feed_payload'")
            .fetch_one(&pool)
            .await
            .expect("artifact count should be readable");
    let event_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM run_events WHERE event_kind = 'source_fetch_failed'",
    )
    .fetch_one(&pool)
    .await
    .expect("event count should be readable");

    assert_eq!(
        summary.failure_samples[0].status,
        IngestSourceStatus::Failed
    );
    assert_eq!(artifact_count, 1);
    assert_eq!(event_count, 1);
}

#[tokio::test]
async fn on_failure_retention_keeps_feed_payload_only_when_parsing_fails() {
    // D-007: `on_failure` stores the payload exactly when the feed fails to
    // parse; a successful parse stores nothing.
    for (body, expected_artifacts) in [(RSS_BODY, 0_i64), (b"<<not xml>>".as_slice(), 1)] {
        let (_dir, pool) = make_test_pool().await;
        let config_id = insert_config_rule(&pool).await;
        let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
        let flow = flow(
            pool.clone(),
            RetentionPolicy::OnFailure,
            1,
            category_with_sources(&["s1"]),
            responses([(source_id, ok_payload(source_id, body))]),
        );

        flow.run(IngestOptions::default()).await;
        let artifact_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM raw_artifacts WHERE kind = 'feed_payload'")
                .fetch_one(&pool)
                .await
                .expect("artifact count should be readable");
        assert_eq!(artifact_count, expected_artifacts);
    }
}

#[tokio::test]
async fn multi_source_concurrent_within_limit() {
    let (_dir, pool) = make_test_pool_with_connections(8).await;
    let config_id = insert_config_rule(&pool).await;
    let keys = ["s1", "s2", "s3", "s4", "s5"];
    let mut response_items = Vec::new();
    for key in keys {
        let source_id = insert_source(
            &pool,
            config_id,
            key,
            &format!("https://example.com/{key}.xml"),
        )
        .await;
        response_items.push((
            source_id,
            MockResponse {
                delay: Duration::from_millis(100),
                result: Ok(raw(
                    source_id,
                    single_item(
                        &format!("{key}-uid"),
                        &format!("https://example.com/{key}/1"),
                    )
                    .into_bytes(),
                )),
            },
        ));
    }
    // Five serialized 100ms sleeps can also fit into 800ms, and a slow
    // filesystem used to fail even with two in flight. Observe fetches directly.
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Paired {
        inner: MockFeedFetcher,
        first_pair: tokio::sync::Barrier,
        started: AtomicUsize,
        active: AtomicUsize,
        peak: AtomicUsize,
    }
    #[async_trait]
    impl FeedFetcher for Paired {
        async fn fetch_raw(&self, req: &FeedFetchRequest) -> Result<RawFeedFetch, FeedError> {
            let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(current, Ordering::SeqCst);
            if self.started.fetch_add(1, Ordering::SeqCst) < 2 {
                self.first_pair.wait().await;
            }
            let result = self.inner.fetch_raw(req).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            result
        }
    }
    let fetcher = Arc::new(Paired {
        inner: MockFeedFetcher {
            responses: Mutex::new(responses(response_items)),
            validators_sent: Mutex::default(),
        },
        first_pair: tokio::sync::Barrier::new(2),
        started: AtomicUsize::new(0),
        active: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    });
    let ctx = Arc::new(ingest_deps(
        pool,
        Arc::new(app_config(RetentionPolicy::Always, 2)),
        fetcher.clone(),
    ));
    let flow = IngestFlow::new(ctx, vec![category_with_sources(&keys)]);
    let summary = tokio::time::timeout(Duration::from_secs(60), flow.run(IngestOptions::default()))
        .await
        .expect("the first two requests must be able to overlap");
    assert_eq!(summary.sources_succeeded, 5);
    assert_eq!(summary.entries_inserted, 5);
    assert_eq!(fetcher.started.load(Ordering::SeqCst), 5);
    assert_eq!(fetcher.peak.load(Ordering::SeqCst), 2);
    assert_eq!(fetcher.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ingest_bootstrap_writes_config_kind_id_into_feed_sources_config_version() {
    // F15-fix6：与 F15-fix3 同源——`feed_sources.config_version` 必须指向
    // `kind='config'` 的 rule_versions 行，**不**得指向硬编码 id=1 的非
    // config 行。本测试不预插任何 feed_source 与 `insert_config_rule`，
    // 强制 resolve_source 走 bootstrap：upsert 新 feed_source 时调
    // `active_rule_or_register("config", ...)` seed 出一行 kind='config'
    // 的 placeholder（tag='ingest-bootstrap'）；feed_sources.config_version
    // 反查 rule_versions.kind 必须 == 'config'。
    //
    // fetcher 用空 responses → 任何 source_id 都返回 ConnectionFailed，
    // 但那是 resolve_source 之后才发生；feed_sources 行已先落地。
    let (_dir, pool) = make_test_pool().await;

    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s-bootstrap"]),
        HashMap::new(),
    );

    let _summary = flow.run(IngestOptions::default()).await;

    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT rv.kind FROM feed_sources fs
         JOIN rule_versions rv ON rv.id = fs.config_version
         ORDER BY fs.id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(
        !kinds.is_empty(),
        "Ingest bootstrap 应当至少 upsert 一行 feed_sources"
    );
    for kind in &kinds {
        assert_eq!(
            kind, "config",
            "feed_sources.config_version 必须指向 kind='config' 行，实际：{kind}"
        );
    }
}

#[tokio::test]
async fn ingest_needs_sync_refreshes_config_version_to_current_active() {
    // W16（docs/plan/16-config-versioning.md §6）：存量 feed_source 因配置
    // 变化被重写时，config_version 必须跟随当前 active config 行——旧值是
    // 上一份 config 的事实，沿用会让"哪个配置产生了这行"在审计上指错。
    let (_dir, pool) = make_test_pool().await;

    // 第一次 run：bootstrap 建行，config_version 指向 placeholder。
    let first = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s-sync"]),
        HashMap::new(),
    );
    let _ = first.run(IngestOptions::default()).await;

    // 模拟 CLI 启动期轮换：真实 config sha 接管 active，placeholder 退位。
    let sha = "d".repeat(64);
    let active_id = RuleVersionRepo::new(pool.clone())
        .rotate_active_config(&sha, "test rotated config", OffsetDateTime::now_utc())
        .await
        .expect("rotate should succeed")
        .active_id();

    // 第二次 run：display_name 变化触发 needs_sync 重写。
    let mut category = category_with_sources(&["s-sync"]);
    category.sources[0].display_name = "Renamed Source".to_string();
    let second = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category,
        HashMap::new(),
    );
    let _ = second.run(IngestOptions::default()).await;

    let stamped: i64 =
        sqlx::query_scalar("SELECT config_version FROM feed_sources WHERE source_key = 's-sync'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        stamped, active_id,
        "needs_sync 重写后 config_version 必须指向当前 active config 行"
    );
}

fn flow(
    pool: SqlitePool,
    retention_policy: RetentionPolicy,
    concurrent_feeds: u32,
    category: rss_ai_news_config::CategoryConfig,
    responses: HashMap<i64, MockResponse>,
) -> IngestFlow {
    flow_with_source_secrets(
        pool,
        retention_policy,
        concurrent_feeds,
        category,
        responses,
        SourceSecrets::default(),
    )
}

fn flow_with_source_secrets(
    pool: SqlitePool,
    retention_policy: RetentionPolicy,
    concurrent_feeds: u32,
    category: rss_ai_news_config::CategoryConfig,
    responses: HashMap<i64, MockResponse>,
    source_secrets: SourceSecrets,
) -> IngestFlow {
    let app = Arc::new(app_config(retention_policy, concurrent_feeds));
    let fetcher = Arc::new(MockFeedFetcher {
        responses: Mutex::new(responses),
        validators_sent: Mutex::default(),
    });
    let ctx = Arc::new(ingest_deps(pool, app, fetcher));
    IngestFlow::with_source_secrets(ctx, vec![category], source_secrets)
}

fn responses(items: impl IntoIterator<Item = (i64, MockResponse)>) -> HashMap<i64, MockResponse> {
    items.into_iter().collect()
}

fn ok_payload(source_id: i64, body: &[u8]) -> MockResponse {
    MockResponse {
        delay: Duration::ZERO,
        result: Ok(raw(source_id, body.to_vec())),
    }
}

fn raw(source_id: i64, body: Vec<u8>) -> RawFeedFetch {
    RawFeedFetch {
        source_id,
        http_status: 200,
        etag: Some(format!("etag-{source_id}")),
        last_modified: Some("Wed, 01 Jan 2025 00:00:00 GMT".to_string()),
        not_modified: false,
        raw_payload_bytes: Some(body),
        content_type: None,
    }
}

fn not_modified(source_id: i64) -> MockResponse {
    MockResponse {
        delay: Duration::ZERO,
        result: Ok(RawFeedFetch {
            source_id,
            http_status: 304,
            etag: Some(format!("etag-{source_id}")),
            last_modified: None,
            not_modified: true,
            raw_payload_bytes: None,
            content_type: None,
        }),
    }
}

fn new_entry(source_id: i64, uid: &str, normalized_link: &str, link_hash: &str) -> NewFeedEntry {
    NewFeedEntry {
        source_id,
        feed_entry_uid: uid.to_string(),
        normalized_link: normalized_link.to_string(),
        link_hash: link_hash.to_string(),
        title_raw: "seed".to_string(),
        summary_raw: None,
        published_at: None,
        discovered_at: OffsetDateTime::now_utc(),
    }
}

fn single_item(uid: &str, link: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>Example RSS</title>
    <link>https://example.com/</link>
    <description>Example RSS feed</description>
    <item>
      <guid>{uid}</guid>
      <title>{uid}</title>
      <link>{link}</link>
      <description>summary</description>
      <pubDate>Wed, 01 Jan 2025 00:00:00 GMT</pubDate>
    </item>
  </channel>
</rss>"#
    )
}

#[tokio::test]
async fn ingest_summary_retains_only_bounded_failure_samples() {
    let (_dir, pool) = make_test_pool().await;
    let keys: Vec<_> = (0..80).map(|i| format!("failed-{i}")).collect();
    let refs: Vec<_> = keys.iter().map(String::as_str).collect();
    let flow = flow(
        pool,
        RetentionPolicy::Always,
        2,
        category_with_sources(&refs),
        HashMap::new(),
    );
    let summary = flow.run(IngestOptions::default()).await;
    assert_eq!(summary.sources_attempted, 80);
    assert_eq!(summary.sources_failed, 80);
    assert_eq!(summary.tasks_panicked, 0);
    assert_eq!(summary.failure_samples.len(), 32);
}

/// R2-S12: config moves the source to endpoint B while the request to A is
/// in flight; A's 304 is a stale response — B does not get A's ETag, and the
/// source is reported failed (`endpoint_changed`), not as a storage failure.
#[tokio::test]
async fn a_response_for_a_moved_endpoint_is_stale_not_recorded() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s1"]),
        responses([(
            source_id,
            MockResponse {
                delay: Duration::from_millis(300),
                ..not_modified(source_id)
            },
        )]),
    );
    let mover = {
        let pool = pool.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            sqlx::query(
                "UPDATE feed_sources SET feed_url = 'https://example.com/b.xml', etag = NULL \
                 WHERE id = ?",
            )
            .bind(source_id)
            .execute(&pool)
            .await
            .unwrap();
        })
    };

    let summary = flow.run(IngestOptions::default()).await;
    mover.await.unwrap();

    assert_eq!(summary.sources_not_modified, 0);
    assert_eq!(summary.sources_failed, 1);
    assert_eq!(summary.sources_storage_failed, 0);
    assert_eq!(
        summary.failure_samples[0].error_kind.as_deref(),
        Some("endpoint_changed")
    );
    let etag: Option<String> = sqlx::query_scalar("SELECT etag FROM feed_sources WHERE id = ?")
        .bind(source_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(etag, None);
}

/// R3E-S12: the same move, but A answers 500. The failure write-back misses
/// (endpoint guard) and is reported as `endpoint_changed`, like the 200 / 304
/// branches — not as `http_5xx` — and B's row keeps no failure of A's.
#[tokio::test]
async fn a_failure_for_a_moved_endpoint_is_stale_not_recorded() {
    let (_dir, pool) = make_test_pool().await;
    let config_id = insert_config_rule(&pool).await;
    let source_id = insert_source(&pool, config_id, "s1", "https://example.com/s1.xml").await;
    let flow = flow(
        pool.clone(),
        RetentionPolicy::Always,
        2,
        category_with_sources(&["s1"]),
        responses([(
            source_id,
            MockResponse {
                delay: Duration::from_millis(300),
                result: Err(FeedError::HttpStatus { code: 500 }),
            },
        )]),
    );
    let mover = {
        let pool = pool.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            sqlx::query(
                "UPDATE feed_sources SET feed_url = 'https://example.com/b.xml' WHERE id = ?",
            )
            .bind(source_id)
            .execute(&pool)
            .await
            .unwrap();
        })
    };

    let summary = flow.run(IngestOptions::default()).await;
    mover.await.unwrap();

    assert_eq!(summary.sources_failed, 1);
    assert_eq!(summary.sources_storage_failed, 0);
    assert_eq!(
        summary.failure_samples[0].error_kind.as_deref(),
        Some("endpoint_changed")
    );
    let last_error_kind: Option<String> =
        sqlx::query_scalar("SELECT last_error_kind FROM feed_sources WHERE id = ?")
            .bind(source_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(last_error_kind, None);
}
