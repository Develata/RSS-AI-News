mod common;

use rss_ai_news_storage::{
    ClaimRequest, FreezeSnapshotItem, FreezeSnapshotStatus, NewPublishRecord, PublishItemRepo,
    PublishItemRepository, PublishRecordRepo, PublishRecordRepository, build_owner_id,
    lease_expires_at,
};
use sqlx::SqlitePool;
use time::{Duration, OffsetDateTime};

use common::{insert_rule, make_test_pool};
use std::num::NonZeroU32;

#[tokio::test]
async fn freeze_snapshot_inserts_items_advances_record_to_snapshot_frozen() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, owner) = claimed_publish_record(&pool).await;
    let article_id = seed_article(&pool, "freeze-ai", "ready_for_publish").await;
    let ai_id = seed_ai_row(&pool, article_id).await;
    let repo = PublishItemRepo::new(pool.clone());
    // A stray recorded write (e.g. left by a manual repair) is cleared like
    // every other stage-advance field (R5-2).
    sqlx::query(
        "UPDATE publish_records SET unverified_write_path = 'stray.md', \
         unverified_write_blob_shas = 'stray' WHERE id = ?",
    )
    .bind(record_id)
    .execute(&pool)
    .await
    .unwrap();

    let outcome = repo
        .freeze_snapshot(
            record_id,
            &owner,
            vec![ai_item(article_id, ai_id)],
            Vec::new(),
            now(),
        )
        .await
        .expect("freeze should succeed");

    assert_eq!(outcome.status, FreezeSnapshotStatus::Frozen);
    assert_eq!(outcome.item_ids.len(), 1);
    let state: String = sqlx::query_scalar("SELECT state FROM publish_records WHERE id = ?")
        .bind(record_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "snapshot_frozen");
    let recorded: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT unverified_write_path, unverified_write_blob_shas FROM publish_records \
         WHERE id = ?",
    )
    .bind(record_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(recorded, (None, None));
    let items = repo
        .list_by_publish_record(record_id)
        .await
        .expect("items should list");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].frozen_score.map(|score| score.get()), Some(88));
}

#[tokio::test]
async fn freeze_snapshot_promotes_ai_off_articles_persisted_to_ready_for_publish_in_same_tx() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, owner) = claimed_publish_record(&pool).await;
    let article_id = seed_article(&pool, "freeze-direct", "persisted").await;
    let repo = PublishItemRepo::new(pool.clone());

    let outcome = repo
        .freeze_snapshot(
            record_id,
            &owner,
            vec![direct_item(article_id)],
            vec![article_id],
            now(),
        )
        .await
        .expect("freeze should succeed");

    assert_eq!(outcome.status, FreezeSnapshotStatus::Frozen);
    let state: String = sqlx::query_scalar("SELECT state FROM articles WHERE id = ?")
        .bind(article_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "ready_for_publish");
}

#[tokio::test]
async fn freeze_snapshot_returns_publish_record_conflict_when_lease_owner_mismatched() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, _owner) = claimed_publish_record(&pool).await;
    let article_id = seed_article(&pool, "lease-conflict", "ready_for_publish").await;
    let ai_id = seed_ai_row(&pool, article_id).await;
    let repo = PublishItemRepo::new(pool.clone());

    let outcome = repo
        .freeze_snapshot(
            record_id,
            "other-owner",
            vec![ai_item(article_id, ai_id)],
            Vec::new(),
            now(),
        )
        .await
        .expect("freeze should return conflict");

    assert_eq!(outcome.status, FreezeSnapshotStatus::PublishRecordConflict);
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM publish_items WHERE publish_record_id = ?")
            .bind(record_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn freeze_snapshot_returns_publish_record_conflict_when_state_not_pending() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, owner) = claimed_publish_record(&pool).await;
    sqlx::query("UPDATE publish_records SET state = 'rendered' WHERE id = ?")
        .bind(record_id)
        .execute(&pool)
        .await
        .unwrap();
    let article_id = seed_article(&pool, "state-conflict", "ready_for_publish").await;
    let ai_id = seed_ai_row(&pool, article_id).await;
    let repo = PublishItemRepo::new(pool.clone());

    let outcome = repo
        .freeze_snapshot(
            record_id,
            &owner,
            vec![ai_item(article_id, ai_id)],
            Vec::new(),
            now(),
        )
        .await
        .expect("freeze should return conflict");

    assert_eq!(outcome.status, FreezeSnapshotStatus::PublishRecordConflict);
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM publish_items WHERE publish_record_id = ?")
            .bind(record_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn freeze_snapshot_returns_article_state_conflict_when_promote_target_already_advanced() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, owner) = claimed_publish_record(&pool).await;
    let article_id = seed_article(&pool, "article-conflict", "published").await;
    let repo = PublishItemRepo::new(pool.clone());

    let outcome = repo
        .freeze_snapshot(
            record_id,
            &owner,
            vec![direct_item(article_id)],
            vec![article_id],
            now(),
        )
        .await
        .expect("freeze should return article conflict");

    assert_eq!(
        outcome.status,
        FreezeSnapshotStatus::ArticleStateConflict { article_id }
    );
    let state: String = sqlx::query_scalar("SELECT state FROM publish_records WHERE id = ?")
        .bind(record_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "pending");
}

#[tokio::test]
async fn freeze_snapshot_with_empty_items_only_advances_record() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, owner) = claimed_publish_record(&pool).await;
    let repo = PublishItemRepo::new(pool.clone());

    let outcome = repo
        .freeze_snapshot(record_id, &owner, Vec::new(), Vec::new(), now())
        .await
        .expect("empty freeze should advance");

    assert_eq!(outcome.status, FreezeSnapshotStatus::Frozen);
    assert!(outcome.item_ids.is_empty());
    let state: String = sqlx::query_scalar("SELECT state FROM publish_records WHERE id = ?")
        .bind(record_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "snapshot_frozen");
}

async fn claimed_publish_record(pool: &SqlitePool) -> (i64, String) {
    let render = insert_rule(
        pool,
        "render",
        &format!("render-{}", unique()),
        "render-sha",
    )
    .await;
    let policy = insert_rule(
        pool,
        "selection_policy",
        &format!("policy-{}", unique()),
        "policy-sha",
    )
    .await;
    let record_repo = PublishRecordRepo::new(pool.clone());
    let id = record_repo
        .create_if_new(&NewPublishRecord {
            idempotency_key: format!("ai-2026-04-28-v{}", unique()),
            category_key: "ai".to_string(),
            report_date: "2026-04-28".to_string(),
            target_timezone: "Asia/Shanghai".to_string(),
            render_version: render,
            selection_policy_version: policy,
            remote_target: None,
        })
        .await
        .unwrap()
        .unwrap();
    let owner = build_owner_id();
    let claim = ClaimRequest {
        owner: owner.clone(),
        now: now(),
        lease_expires_at: lease_expires_at(now(), Duration::seconds(30)),
        batch_size: 1,
        max_attempts: 5,
    };
    let rows = record_repo.claim_pending_for_freeze(&claim).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id);
    (id, owner)
}

async fn seed_article(pool: &SqlitePool, content_hash: &str, state: &str) -> i64 {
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
        VALUES ('ai', ?, ?, ?, 'rss', ?)
        RETURNING id
        "#,
    )
    .bind(format!("source-{content_hash}"))
    .bind(format!("Source {content_hash}"))
    .bind(format!("https://example.com/{content_hash}.xml"))
    .bind(config)
    .fetch_one(pool)
    .await
    .unwrap();
    let entry_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO feed_entries (
            source_id, feed_entry_uid, normalized_link, link_hash, title_raw,
            summary_raw, discovered_at, state, dedup_decision
        )
        VALUES (?, ?, ?, ?, ?, 'summary', ?, 'persisted', 'fresh')
        RETURNING id
        "#,
    )
    .bind(source_id)
    .bind(format!("uid-{content_hash}"))
    .bind(format!("https://example.com/{content_hash}"))
    .bind(format!("link-{content_hash}"))
    .bind(format!("title raw {content_hash}"))
    .bind(now())
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO articles (
            content_hash, canonical_link, title, body_text, extractor_strategy,
            extractor_version, content_quality, word_count, origin_feed_entry_id, state
        )
        VALUES (?, ?, ?, 'body', 'readability', ?, 'high', 1, ?, ?)
        RETURNING id
        "#,
    )
    .bind(content_hash)
    .bind(format!("https://example.com/article/{content_hash}"))
    .bind(format!("title {content_hash}"))
    .bind(extractor)
    .bind(entry_id)
    .bind(state)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn seed_ai_row(pool: &SqlitePool, article_id: i64) -> i64 {
    let prompt = insert_rule(
        pool,
        "prompt",
        &format!("prompt-{article_id}"),
        "prompt-sha",
    )
    .await;
    let schema = insert_rule(
        pool,
        "ai_output_schema",
        &format!("schema-{article_id}"),
        "schema-sha",
    )
    .await;
    sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO article_ai_results (
            article_id, prompt_version, output_schema_version, model_id, state,
            summary, tags_json, importance_score, keep_decision
        )
        VALUES (?, ?, ?, 'model', 'succeeded', 'summary', '["ai"]', 88, 1)
        RETURNING id
        "#,
    )
    .bind(article_id)
    .bind(prompt)
    .bind(schema)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn ai_item(article_id: i64, ai_id: i64) -> FreezeSnapshotItem {
    FreezeSnapshotItem {
        position: 1,
        article_id,
        article_ai_result_id: Some(ai_id),
        frozen_title: "title".to_string(),
        frozen_summary: "summary".to_string(),
        frozen_tags_json: "[\"ai\"]".to_string(),
        frozen_score: Some(88),
        frozen_canonical_link: "https://example.com/article".to_string(),
        frozen_source_display_name: "AI Main".to_string(),
    }
}

fn direct_item(article_id: i64) -> FreezeSnapshotItem {
    FreezeSnapshotItem {
        position: 1,
        article_id,
        article_ai_result_id: None,
        frozen_title: "title".to_string(),
        frozen_summary: "summary".to_string(),
        frozen_tags_json: "[]".to_string(),
        frozen_score: None,
        frozen_canonical_link: "https://example.com/article".to_string(),
        frozen_source_display_name: "AI Main".to_string(),
    }
}

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

fn unique() -> i128 {
    OffsetDateTime::now_utc().unix_timestamp_nanos()
}

// === B2 (ADR 0012): cross-snapshot article ownership ===

fn window() -> (OffsetDateTime, OffsetDateTime) {
    (now() - Duration::days(1), now() + Duration::days(1))
}

async fn ai_candidates(repo: &PublishItemRepo) -> Vec<i64> {
    let (since, until) = window();
    repo.select_ai_path_candidates("ai", 0, since, until, NonZeroU32::new(10).unwrap())
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.article_id)
        .collect()
}

async fn ai_off_candidates(repo: &PublishItemRepo) -> Vec<i64> {
    let (since, until) = window();
    repo.select_ai_off_passthrough_candidates("ai", since, until, NonZeroU32::new(10).unwrap())
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.article_id)
        .collect()
}

async fn set_record_state(pool: &SqlitePool, id: i64, state: &str) {
    sqlx::query("UPDATE publish_records SET state = ? WHERE id = ?")
        .bind(state)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn selection_excludes_articles_owned_by_an_active_snapshot_until_it_fails() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let ai_article = seed_article(&pool, "owned-ai", "ready_for_publish").await;
    let ai_id = seed_ai_row(&pool, ai_article).await;
    let direct_article = seed_article(&pool, "owned-direct", "persisted").await;
    let (owner_record, owner) = claimed_publish_record(&pool).await;
    let frozen = repo
        .freeze_snapshot(
            owner_record,
            &owner,
            vec![ai_item(ai_article, ai_id), direct_item(direct_article)],
            vec![direct_article],
            now(),
        )
        .await
        .unwrap();
    assert_eq!(frozen.status, FreezeSnapshotStatus::Frozen);

    // Stuck after freeze (e.g. at stored_local): its articles stay owned.
    set_record_state(&pool, owner_record, "stored_local").await;
    assert!(ai_candidates(&repo).await.is_empty());
    assert!(ai_off_candidates(&repo).await.is_empty());

    // A failed record releases ownership.
    set_record_state(&pool, owner_record, "failed").await;
    assert_eq!(ai_candidates(&repo).await, vec![ai_article]);
    assert_eq!(ai_off_candidates(&repo).await, vec![direct_article]);
}

#[tokio::test]
async fn freeze_snapshot_rejects_article_owned_by_another_active_snapshot() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let article_id = seed_article(&pool, "contested", "ready_for_publish").await;
    let ai_id = seed_ai_row(&pool, article_id).await;
    let (first, first_owner) = claimed_publish_record(&pool).await;
    let (second, second_owner) = claimed_publish_record(&pool).await;
    // Both selected the article before either froze.
    let won = repo
        .freeze_snapshot(
            first,
            &first_owner,
            vec![ai_item(article_id, ai_id)],
            Vec::new(),
            now(),
        )
        .await
        .unwrap();
    assert_eq!(won.status, FreezeSnapshotStatus::Frozen);

    let lost = repo
        .freeze_snapshot(
            second,
            &second_owner,
            vec![ai_item(article_id, ai_id)],
            Vec::new(),
            now(),
        )
        .await
        .unwrap();

    assert_eq!(
        lost.status,
        FreezeSnapshotStatus::ArticleOwnershipConflict {
            article_id,
            owner_record_id: first,
        }
    );
    let (state, items): (String, i64) = sqlx::query_as(
        "SELECT state, (SELECT COUNT(*) FROM publish_items WHERE publish_record_id = r.id) \
         FROM publish_records r WHERE id = ?",
    )
    .bind(second)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((state.as_str(), items), ("pending", 0));
}

/// S9 / B2b: an AI-off `ready_for_publish` leftover (its earlier snapshot
/// failed) is selectable and frozen as is, alongside promoted `persisted`
/// articles, instead of rolling back the whole batch.
#[tokio::test]
async fn freeze_snapshot_keeps_unowned_ready_article_and_promotes_persisted_one() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let leftover = seed_article(&pool, "leftover", "ready_for_publish").await;
    let fresh = seed_article(&pool, "fresh", "persisted").await;
    let (failed_record, failed_owner) = claimed_publish_record(&pool).await;
    repo.freeze_snapshot(
        failed_record,
        &failed_owner,
        vec![direct_item(leftover)],
        Vec::new(),
        now(),
    )
    .await
    .unwrap();
    set_record_state(&pool, failed_record, "failed").await;
    let mut selected = ai_off_candidates(&repo).await;
    selected.sort_unstable();
    let mut expected = vec![leftover, fresh];
    expected.sort_unstable();
    assert_eq!(selected, expected);
    let (record, owner) = claimed_publish_record(&pool).await;

    let mut leftover_item = direct_item(leftover);
    leftover_item.position = 1;
    let mut fresh_item = direct_item(fresh);
    fresh_item.position = 2;
    let outcome = repo
        .freeze_snapshot(
            record,
            &owner,
            vec![leftover_item, fresh_item],
            vec![leftover, fresh],
            now(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.status, FreezeSnapshotStatus::Frozen);
    assert_eq!(outcome.item_ids.len(), 2);
    for article in [leftover, fresh] {
        let state: String = sqlx::query_scalar("SELECT state FROM articles WHERE id = ?")
            .bind(article)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "ready_for_publish");
    }
}
// === R6 / B1: failed-unknown snapshot owners and the settle ===

/// Marks `id` `failed` with `kind` (and, with a kind, an unsettled write at
/// `p.md`, candidate `a1`), initialised for `o/r:main`, released.
async fn set_failed(pool: &SqlitePool, id: i64, kind: &str) {
    let marked = kind == "remote_write_unverified";
    sqlx::query(
        "UPDATE publish_records SET state = 'failed', last_error_kind = ?, \
         remote_target = 'o/r:main', \
         unverified_write_path = CASE WHEN ? THEN 'p.md' ELSE NULL END, \
         unverified_write_blob_shas = CASE WHEN ? THEN 'a1' ELSE NULL END, \
         lease_owner = NULL, lease_expires_at = NULL WHERE id = ?",
    )
    .bind(kind)
    .bind(marked)
    .bind(marked)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// A record whose snapshot freezes `articles` (AI-off, already
/// `ready_for_publish`).
async fn frozen_record(pool: &SqlitePool, repo: &PublishItemRepo, articles: &[i64]) -> i64 {
    let (record, owner) = claimed_publish_record(pool).await;
    let items = articles
        .iter()
        .enumerate()
        .map(|(position, article)| FreezeSnapshotItem {
            position: position as i64 + 1,
            ..direct_item(*article)
        })
        .collect();
    let frozen = repo
        .freeze_snapshot(record, &owner, items, Vec::new(), now())
        .await
        .unwrap();
    assert_eq!(frozen.status, FreezeSnapshotStatus::Frozen);
    record
}

/// R6 / A3: a failed-unknown owner (failed, marked) keeps its articles out of
/// both selections; one the settle released (`remote_write_absent`) or a
/// plain failure does not. The freeze re-check and the stage ownership check
/// still ignore every failed owner, so a record frozen meanwhile is not
/// blocked by it.
#[tokio::test]
async fn selection_excludes_articles_of_a_failed_unknown_owner_only() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let ai_article = seed_article(&pool, "fu-ai", "ready_for_publish").await;
    let ai_id = seed_ai_row(&pool, ai_article).await;
    let direct_article = seed_article(&pool, "fu-direct", "persisted").await;
    let (owner_record, owner) = claimed_publish_record(&pool).await;
    let frozen = repo
        .freeze_snapshot(
            owner_record,
            &owner,
            vec![ai_item(ai_article, ai_id), direct_item(direct_article)],
            vec![direct_article],
            now(),
        )
        .await
        .unwrap();
    assert_eq!(frozen.status, FreezeSnapshotStatus::Frozen);

    set_failed(&pool, owner_record, "remote_write_unverified").await;
    assert!(ai_candidates(&repo).await.is_empty(), "AI path");
    assert!(ai_off_candidates(&repo).await.is_empty(), "AI off");

    // A3: only selection changed. A record frozen meanwhile with the same
    // article is neither refused by the freeze nor stopped before writing.
    let (late, late_owner) = claimed_publish_record(&pool).await;
    let late_freeze = repo
        .freeze_snapshot(
            late,
            &late_owner,
            vec![ai_item(ai_article, ai_id)],
            Vec::new(),
            now(),
        )
        .await
        .unwrap();
    assert_eq!(late_freeze.status, FreezeSnapshotStatus::Frozen);
    assert_eq!(
        repo.find_snapshot_ownership_conflict(late).await.unwrap(),
        None
    );
    set_record_state(&pool, late, "failed").await;

    for kind in ["remote_write_absent", "github_auth_failed"] {
        set_failed(&pool, owner_record, kind).await;
        assert_eq!(ai_candidates(&repo).await, vec![ai_article], "{kind}");
        assert_eq!(
            ai_off_candidates(&repo).await,
            vec![direct_article],
            "{kind}"
        );
    }
}

/// B1 storage: settle candidates are failed-unknown records of the category,
/// initialised for the target identity (exact), from the report date on,
/// least recently touched first; a touch moves a record to the back.
#[tokio::test]
async fn settle_candidates_are_filtered_and_least_recently_touched_first() {
    use rss_ai_news_storage::{PublishRecordRepo, PublishRecordRepository};
    let (_dir, pool) = make_test_pool().await;
    let records = PublishRecordRepo::new(pool.clone());
    let (first, _) = claimed_publish_record(&pool).await;
    let (second, _) = claimed_publish_record(&pool).await;
    let (plain, _) = claimed_publish_record(&pool).await;
    let (pending, _) = claimed_publish_record(&pool).await;
    for id in [first, second] {
        set_failed(&pool, id, "remote_write_unverified").await;
    }
    set_failed(&pool, plain, "github_api_error").await;
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', \
         last_error_kind = 'remote_write_unverified', remote_target = 'o/r:main' WHERE id = ?",
    )
    .bind(pending)
    .execute(&pool)
    .await
    .unwrap();
    let base = now();
    // A whole second and half a second later: as RFC3339 text the later one
    // (`…:20.5Z`) sorts first, so only an instant comparison orders them.
    let whole = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
    for (id, at) in [
        (first, whole),
        (second, whole + Duration::milliseconds(500)),
    ] {
        sqlx::query("UPDATE publish_records SET updated_at = ? WHERE id = ?")
            .bind(at)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    let list = |category: &'static str, target: &'static str, from: &'static str, limit: u32| {
        let records = records.clone();
        async move {
            records
                .list_settle_candidates(category, target, from, limit)
                .await
                .unwrap()
                .into_iter()
                .map(|candidate| candidate.id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        list("ai", "o/r:main", "2026-04-01", 10).await,
        vec![first, second]
    );
    assert_eq!(
        list("ml", "o/r:main", "2026-04-01", 10).await,
        Vec::<i64>::new()
    );
    assert_eq!(
        list("ai", "O/R:main", "2026-04-01", 10).await,
        Vec::<i64>::new()
    );
    assert_eq!(
        list("ai", "o/r:main", "2026-04-29", 10).await,
        Vec::<i64>::new()
    );
    assert_eq!(list("ai", "o/r:main", "2026-04-28", 1).await, vec![first]);
    let candidate = &records
        .list_settle_candidates("ai", "o/r:main", "2026-04-28", 1)
        .await
        .unwrap()[0];
    assert_eq!(candidate.unverified_write_path.as_deref(), Some("p.md"));
    assert_eq!(candidate.unverified_candidates(), vec!["a1"]);

    assert!(records.touch_settle_attempt(first, base).await.unwrap());
    assert_eq!(
        list("ai", "o/r:main", "2026-04-01", 10).await,
        vec![second, first]
    );
    for id in [plain, pending] {
        assert!(
            !records.touch_settle_attempt(id, base).await.unwrap(),
            "{id}"
        );
    }
}

/// B1 storage: `settle_found` publishes a failed-unknown record with its
/// receipt, clears mark, path and candidates and promotes the snapshot's
/// articles still `ready_for_publish` — one another record already published
/// is skipped, untouched, without an error. `settle_absent` releases the
/// articles (`remote_write_absent`). Every settle write is guarded by
/// `failed` + mark: once the record changed, nothing happens.
#[tokio::test]
async fn settle_found_and_absent_are_guarded_by_failed_unknown() {
    use rss_ai_news_storage::{PublishAdvanceExtras, PublishRecordRepo, PublishRecordRepository};
    let (_dir, pool) = make_test_pool().await;
    let items = PublishItemRepo::new(pool.clone());
    let records = PublishRecordRepo::new(pool.clone());
    let ready = seed_article(&pool, "settle-ready", "ready_for_publish").await;
    let taken = seed_article(&pool, "settle-taken", "ready_for_publish").await;
    let found = frozen_record(&pool, &items, &[ready, taken]).await;
    set_failed(&pool, found, "remote_write_unverified").await;
    let taken_at = now() - Duration::hours(1);
    sqlx::query("UPDATE articles SET state = 'published', updated_at = ? WHERE id = ?")
        .bind(taken_at)
        .bind(taken)
        .execute(&pool)
        .await
        .unwrap();
    let receipt = PublishAdvanceExtras {
        local_path: None,
        remote_target: Some("github://o/r/main/p.md".to_string()),
        commit_sha: Some("c0ffee".to_string()),
    };
    let at = now();
    assert!(records.settle_found(found, &receipt, at).await.unwrap());
    let record = records.find_by_id(found).await.unwrap().unwrap();
    assert_eq!(record.state, "published_remote");
    assert_eq!(
        record.remote_target.as_deref(),
        Some("github://o/r/main/p.md")
    );
    assert_eq!(record.commit_sha.as_deref(), Some("c0ffee"));
    assert!(record.remote_published_at.is_some());
    assert_eq!((record.last_error_kind, record.lease_owner), (None, None));
    let cleared: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT unverified_write_path, unverified_write_blob_shas FROM publish_records WHERE id = ?",
    )
    .bind(found)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(cleared, (None, None));
    let article = |id: i64| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (String, OffsetDateTime)>(
                "SELECT state, updated_at FROM articles WHERE id = ?",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(article(ready).await.0, "published");
    assert_eq!(
        article(taken).await,
        ("published".to_string(), taken_at),
        "already published elsewhere: skipped"
    );
    assert!(!records.settle_found(found, &receipt, at).await.unwrap());
    assert!(!records.settle_absent(found, at).await.unwrap());

    let released = seed_article(&pool, "settle-released", "ready_for_publish").await;
    let absent = frozen_record(&pool, &items, &[released]).await;
    set_failed(&pool, absent, "remote_write_unverified").await;
    assert!(
        ai_off_candidates(&items).await.is_empty(),
        "held while unknown"
    );
    assert!(records.settle_absent(absent, at).await.unwrap());
    let row: (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT state, last_error_kind, unverified_write_path, unverified_write_blob_shas \
         FROM publish_records WHERE id = ?",
    )
    .bind(absent)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "failed".to_string(),
            Some("remote_write_absent".to_string()),
            None,
            None
        )
    );
    assert_eq!(ai_off_candidates(&items).await, vec![released]);
    assert_eq!(article(released).await.0, "ready_for_publish");
    assert!(!records.settle_found(absent, &receipt, at).await.unwrap());
    assert!(!records.settle_absent(absent, at).await.unwrap());
    assert!(!records.touch_settle_attempt(absent, at).await.unwrap());

    // Neither a plain failure nor a live marked record is failed-unknown.
    let plain = frozen_record(&pool, &items, &[]).await;
    set_failed(&pool, plain, "github_api_error").await;
    let live = frozen_record(&pool, &items, &[]).await;
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', \
         last_error_kind = 'remote_write_unverified' WHERE id = ?",
    )
    .bind(live)
    .execute(&pool)
    .await
    .unwrap();
    for id in [plain, live] {
        assert!(
            !records.settle_found(id, &receipt, at).await.unwrap(),
            "{id}"
        );
        assert!(!records.settle_absent(id, at).await.unwrap(), "{id}");
    }
    assert_eq!(
        records.find_by_id(plain).await.unwrap().unwrap().state,
        "failed"
    );
}

/// B1 storage: the records a target cannot settle — failed-unknown, of the
/// category, from the report date on, initialised for another destination
/// or for none — lowest ids first; the target's own and plain failures are
/// not among them.
#[tokio::test]
async fn settle_skipped_lists_failed_unknown_records_of_other_destinations() {
    use rss_ai_news_storage::{PublishRecordRepo, PublishRecordRepository};
    let (_dir, pool) = make_test_pool().await;
    let records = PublishRecordRepo::new(pool.clone());
    let (own, _) = claimed_publish_record(&pool).await;
    let (other, _) = claimed_publish_record(&pool).await;
    let (none, _) = claimed_publish_record(&pool).await;
    let (plain, _) = claimed_publish_record(&pool).await;
    for id in [own, other, none] {
        set_failed(&pool, id, "remote_write_unverified").await;
    }
    set_failed(&pool, plain, "github_api_error").await;
    for (id, target) in [(other, Some("other/repo:main")), (none, None)] {
        sqlx::query(
            "UPDATE publish_records SET remote_target = ?, category_key = 'ai' WHERE id = ?",
        )
        .bind(target)
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE publish_records SET remote_target = 'other/repo:main' WHERE id = ?")
        .bind(plain)
        .execute(&pool)
        .await
        .unwrap();
    let skipped = |from: &'static str| {
        let records = records.clone();
        async move {
            records
                .list_settle_skipped("ai", "o/r:main", from, 10)
                .await
                .unwrap()
                .into_iter()
                .map(|record| record.id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(skipped("2026-04-01").await, vec![other, none]);
    assert_eq!(skipped("2026-04-29").await, Vec::<i64>::new());
    assert_eq!(
        records
            .list_settle_candidates("ai", "o/r:main", "2026-04-01", 10)
            .await
            .unwrap()
            .into_iter()
            .map(|record| record.id)
            .collect::<Vec<_>>(),
        vec![own]
    );
}
