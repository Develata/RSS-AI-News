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
    assert_eq!(repo.count_by_publish_record(record_id).await.unwrap(), 1);
    assert_eq!(
        repo.article_ids_by_publish_record(record_id).await.unwrap(),
        vec![article_id]
    );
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

/// R7 L4: a failed-unknown owner (failed, marked) holds its articles in
/// both selections, in the freeze re-check and before a send; one the
/// settle released (`remote_write_absent`) or a plain failure does not.
#[tokio::test]
async fn failed_unknown_owner_holds_its_articles_everywhere_a_new_send_could_reuse_them() {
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
    // The freeze re-check: a record frozen with the same article now is
    // refused, naming the owner.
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
    assert_eq!(
        late_freeze.status,
        FreezeSnapshotStatus::ArticleOwnershipConflict {
            article_id: ai_article,
            owner_record_id: owner_record,
        }
    );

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

/// R7 N1, the reviewer's interleaving: record B selects an article while it
/// is free; record A freezes it, is authorised to write and becomes
/// failed-unknown; B then freezes its earlier candidates. The freeze
/// re-check inside B's transaction refuses the article, so no two new
/// snapshots hold it.
#[tokio::test]
async fn freeze_after_the_owner_became_failed_unknown_since_selection_is_refused() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let article = seed_article(&pool, "race", "ready_for_publish").await;
    let ai_id = seed_ai_row(&pool, article).await;
    let (b, b_owner) = claimed_publish_record(&pool).await;
    assert_eq!(ai_candidates(&repo).await, vec![article], "B selects it");
    let a = frozen_record(&pool, &repo, &[article]).await;
    set_failed(&pool, a, "remote_write_unverified").await;
    assert!(
        ai_candidates(&repo).await.is_empty(),
        "selection now skips it"
    );

    let refused = repo
        .freeze_snapshot(
            b,
            &b_owner,
            vec![ai_item(article, ai_id)],
            Vec::new(),
            now(),
        )
        .await
        .unwrap();
    assert_eq!(
        refused.status,
        FreezeSnapshotStatus::ArticleOwnershipConflict {
            article_id: article,
            owner_record_id: a,
        }
    );
    let held: Vec<i64> =
        sqlx::query_scalar("SELECT publish_record_id FROM publish_items WHERE article_id = ?")
            .bind(article)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(held, vec![a], "one snapshot holds the article");
}

/// R7 L4 / DR2 #4, the upgrade story: record A failed in the remote stage
/// before the upgrade (a plain failure then, so it held nothing) and record
/// B — created earlier, so of a lower id — froze the same article
/// meanwhile. The upgrade makes A failed-unknown. Before B sends, the stage
/// ownership check names A whatever the ids: B waits until A is settled.
/// Absent → B goes on; found → the published A wins, as for any published
/// holder.
#[tokio::test]
async fn pre_upgrade_frozen_snapshot_waits_for_its_failed_unknown_owner() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishItemRepo::new(pool.clone());
    let records = PublishRecordRepo::new(pool.clone());
    let article = seed_article(&pool, "upgrade", "ready_for_publish").await;
    let (b, b_owner) = claimed_publish_record(&pool).await;
    let a = frozen_record(&pool, &repo, &[article]).await;
    assert!(a > b, "A is the higher id");
    set_failed(&pool, a, "remote_timeout").await;
    let frozen = repo
        .freeze_snapshot(b, &b_owner, vec![direct_item(article)], Vec::new(), now())
        .await
        .unwrap();
    assert_eq!(
        frozen.status,
        FreezeSnapshotStatus::Frozen,
        "A held nothing"
    );
    set_record_state(&pool, b, "stored_local").await;
    assert_eq!(
        repo.find_snapshot_ownership_conflict(b).await.unwrap(),
        None
    );

    // The upgrade quarantines A.
    set_failed(&pool, a, "remote_write_unverified").await;
    assert_eq!(
        repo.find_snapshot_ownership_conflict(b)
            .await
            .unwrap()
            .map(|conflict| (conflict.article_id, conflict.owner_record_id)),
        Some((article, a)),
        "a failed-unknown owner wins over a lower unpublished id"
    );

    // Absent: B may send.
    assert!(records.settle_absent(a, None, now()).await.unwrap());
    assert_eq!(
        repo.find_snapshot_ownership_conflict(b).await.unwrap(),
        None
    );

    // Found (another run of the story): the published owner wins.
    set_failed(&pool, a, "remote_write_unverified").await;
    let receipt = rss_ai_news_storage::PublishAdvanceExtras {
        local_path: None,
        remote_target: Some("github://o/r/main/p.md".to_string()),
        commit_sha: Some("c0ffee".to_string()),
    };
    assert!(
        records
            .settle_found(a, "ai", &receipt, now())
            .await
            .unwrap()
    );
    assert_eq!(
        repo.find_snapshot_ownership_conflict(b)
            .await
            .unwrap()
            .map(|conflict| (conflict.article_id, conflict.owner_record_id)),
        Some((article, a))
    );
}

/// The settle scope of `category` for `target` over the last 48 hours.
fn scope<'a>(category: &'a str, target: &'a str) -> rss_ai_news_storage::SettleScope<'a> {
    rss_ai_news_storage::SettleScope {
        category_key: category,
        target_identity: target,
        window_since: now() - Duration::hours(48),
        window_until: now(),
        now: now(),
    }
}

/// Moves the entry time of `article`'s feed entry `days` back.
async fn age_article(pool: &SqlitePool, article: i64, days: i64) {
    sqlx::query(
        "UPDATE feed_entries SET discovered_at = ?, published_at = NULL \
         WHERE id = (SELECT origin_feed_entry_id FROM articles WHERE id = ?)",
    )
    .bind(now() - Duration::days(days))
    .bind(article)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn settle_uses_the_exact_source_instant_of_the_frozen_article() {
    use rss_ai_news_storage::{PublishRecordRepo, PublishRecordRepository, SettleScope};

    let (_dir, pool) = make_test_pool().await;
    let items = PublishItemRepo::new(pool.clone());
    let records = PublishRecordRepo::new(pool.clone());
    let article = seed_article(&pool, "settle-window", "ready_for_publish").await;
    let record = frozen_record(&pool, &items, &[article]).await;
    set_failed(&pool, record, "remote_write_unverified").await;

    let at = OffsetDateTime::from_unix_timestamp(1_700_006_399).unwrap()
        + Duration::nanoseconds(999_999_999);
    sqlx::query(
        "UPDATE feed_entries SET published_at = ? WHERE id = \
         (SELECT origin_feed_entry_id FROM articles WHERE id = ?)",
    )
    .bind(at.to_offset(time::UtcOffset::from_hms(15, 30, 0).unwrap()))
    .bind(article)
    .execute(&pool)
    .await
    .unwrap();

    let mut window = SettleScope {
        window_since: at,
        window_until: at,
        ..scope("ai", "o/r:main")
    };
    let rows = records.list_settle_candidates(&window, 5).await.unwrap();
    assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), [record]);
    window.window_since = at + Duration::NANOSECOND;
    window.window_until = window.window_since + Duration::HOUR;
    assert!(
        records
            .list_settle_candidates(&window, 5)
            .await
            .unwrap()
            .is_empty()
    );
}

/// B1 / R7 N4 storage: settle candidates are failed-unknown records of the
/// category, initialised for the target identity (exact), holding a
/// recorded write and a snapshot article in the selection window (whatever
/// their report date), not waiting out a rate limit, least recently touched
/// first; a touch moves a record to the back. Legacy records (no recorded
/// path) are listed apart.
#[tokio::test]
async fn settle_candidates_are_scoped_by_the_selection_window_and_least_recently_touched_first() {
    use rss_ai_news_storage::{PublishRecordRepo, PublishRecordRepository};
    let (_dir, pool) = make_test_pool().await;
    let items = PublishItemRepo::new(pool.clone());
    let records = PublishRecordRepo::new(pool.clone());
    let article = |key: &'static str| {
        let pool = pool.clone();
        async move { seed_article(&pool, key, "ready_for_publish").await }
    };
    // The report date of every record here is 2026-04-28, long before the
    // window: only the articles' entry times put them in scope.
    let first = frozen_record(&pool, &items, &[article("sc-first").await]).await;
    let second = frozen_record(&pool, &items, &[article("sc-second").await]).await;
    let old_article = article("sc-old").await;
    let mixed_old = article("sc-mixed-old").await;
    let mixed_new = article("sc-mixed-new").await;
    let old = frozen_record(&pool, &items, &[old_article]).await;
    let mixed = frozen_record(&pool, &items, &[mixed_old, mixed_new]).await;
    let legacy = frozen_record(&pool, &items, &[article("sc-legacy").await]).await;
    let plain = frozen_record(&pool, &items, &[article("sc-plain").await]).await;
    let pending = frozen_record(&pool, &items, &[article("sc-pending").await]).await;
    let waiting = frozen_record(&pool, &items, &[article("sc-waiting").await]).await;
    let dead = frozen_record(&pool, &items, &[article("sc-dead").await]).await;
    age_article(&pool, old_article, 10).await;
    age_article(&pool, mixed_old, 10).await;
    for id in [first, second, old, mixed, legacy, waiting] {
        set_failed(&pool, id, "remote_write_unverified").await;
    }
    sqlx::query(
        "UPDATE publish_records SET unverified_write_path = NULL, \
         unverified_write_blob_shas = NULL WHERE id = ?",
    )
    .bind(legacy)
    .execute(&pool)
    .await
    .unwrap();
    set_failed(&pool, plain, "github_api_error").await;
    // A live marked stored_local record: its worker decides, not the settle.
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', lease_owner = 'w', lease_expires_at = ?, \
         last_error_kind = 'remote_write_unverified', remote_target = 'o/r:main', \
         unverified_write_path = 'p.md', unverified_write_blob_shas = 'a1' WHERE id = ?",
    )
    .bind(now() + Duration::minutes(5))
    .bind(pending)
    .execute(&pool)
    .await
    .unwrap();
    // R8 P4: a marked stored_local record whose lease expired (its attempt
    // died, or no claim will pick it again) is settled like failed-unknown.
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', lease_owner = 'gone', lease_expires_at = ?, \
         last_error_kind = 'remote_write_unverified', remote_target = 'o/r:main', \
         unverified_write_path = 'p.md', unverified_write_blob_shas = 'a1' WHERE id = ?",
    )
    .bind(now() - Duration::minutes(5))
    .bind(dead)
    .execute(&pool)
    .await
    .unwrap();
    // A whole second and half a second later: as RFC3339 text the later one
    // (`…:20.5Z`) sorts first, so only an instant comparison orders them.
    let whole = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
    for (id, at) in [
        (first, whole),
        (second, whole + Duration::milliseconds(500)),
        (mixed, whole + Duration::seconds(1)),
        (waiting, whole + Duration::seconds(2)),
        (dead, whole + Duration::seconds(3)),
    ] {
        sqlx::query("UPDATE publish_records SET updated_at = ? WHERE id = ?")
            .bind(at)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    // S-b: a settle attempt that met a rate limit waits until its reset.
    assert!(
        records
            .touch_settle_attempt(
                waiting,
                whole + Duration::seconds(2),
                Some(now() + Duration::hours(1))
            )
            .await
            .unwrap()
    );
    let ids = |rows: Vec<rss_ai_news_storage::SettleCandidate>| {
        rows.into_iter().map(|row| row.id).collect::<Vec<_>>()
    };
    let list = |scope: rss_ai_news_storage::SettleScope<'static>, limit: u32| {
        let records = records.clone();
        async move { ids(records.list_settle_candidates(&scope, limit).await.unwrap()) }
    };
    assert_eq!(
        list(scope("ai", "o/r:main"), 10).await,
        vec![first, second, mixed, dead],
        "in window (one article suffices), fair order; not the old, legacy, plain, \
         live or waiting record"
    );
    assert_eq!(list(scope("ml", "o/r:main"), 10).await, Vec::<i64>::new());
    assert_eq!(list(scope("ai", "O/R:main"), 10).await, Vec::<i64>::new());
    assert_eq!(list(scope("ai", "o/r:main"), 1).await, vec![first]);
    let wide = rss_ai_news_storage::SettleScope {
        window_since: now() - Duration::days(30),
        ..scope("ai", "o/r:main")
    };
    assert_eq!(
        list(wide, 10).await,
        vec![first, second, mixed, dead, old],
        "the old record joins once the window covers its article"
    );
    let later = rss_ai_news_storage::SettleScope {
        now: now() + Duration::hours(2),
        ..scope("ai", "o/r:main")
    };
    assert!(
        list(later, 10).await.contains(&waiting),
        "after the reset it is listed again"
    );
    let candidate = &records
        .list_settle_candidates(&scope("ai", "o/r:main"), 1)
        .await
        .unwrap()[0];
    assert_eq!(candidate.unverified_write_path.as_deref(), Some("p.md"));
    assert_eq!(candidate.unverified_candidates(), vec!["a1"]);
    assert_eq!(
        ids(records
            .list_settle_legacy(&scope("ai", "o/r:main"), 0, 10)
            .await
            .unwrap()),
        vec![legacy]
    );

    assert!(
        records
            .touch_settle_attempt(first, now(), None)
            .await
            .unwrap()
    );
    assert_eq!(
        list(scope("ai", "o/r:main"), 10).await,
        vec![second, mixed, dead, first]
    );
    // R8 P9: a plain touch never shortens a wait another run persisted.
    assert!(
        records
            .touch_settle_attempt(waiting, now(), None)
            .await
            .unwrap()
    );
    assert!(
        !list(scope("ai", "o/r:main"), 10).await.contains(&waiting),
        "the wait is kept"
    );
    assert!(
        records
            .touch_settle_attempt(waiting, now(), Some(now() + Duration::minutes(1)))
            .await
            .unwrap()
    );
    let shorter = rss_ai_news_storage::SettleScope {
        now: now() + Duration::minutes(30),
        ..scope("ai", "o/r:main")
    };
    assert!(
        !list(shorter, 10).await.contains(&waiting),
        "an earlier reset does not move the wait forward"
    );
    for id in [plain, pending] {
        assert!(
            !records.touch_settle_attempt(id, now(), None).await.unwrap(),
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
    assert!(
        !records
            .settle_found(found, "ml", &receipt, at)
            .await
            .unwrap(),
        "R8 P6: another category's settle writes nothing"
    );
    assert_eq!(
        records.find_by_id(found).await.unwrap().unwrap().state,
        "failed"
    );
    assert!(
        records
            .settle_found(found, "ai", &receipt, at)
            .await
            .unwrap()
    );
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
    assert!(
        !records
            .settle_found(found, "ai", &receipt, at)
            .await
            .unwrap()
    );
    assert!(!records.settle_absent(found, None, at).await.unwrap());

    let released = seed_article(&pool, "settle-released", "ready_for_publish").await;
    let absent = frozen_record(&pool, &items, &[released]).await;
    set_failed(&pool, absent, "remote_write_unverified").await;
    assert!(
        ai_off_candidates(&items).await.is_empty(),
        "held while unknown"
    );
    assert!(
        !records.settle_absent(absent, Some("ml"), at).await.unwrap(),
        "R8 P6: refused for another category"
    );
    assert!(ai_off_candidates(&items).await.is_empty(), "still held");
    assert!(records.settle_absent(absent, Some("ai"), at).await.unwrap());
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
    assert!(
        !records
            .settle_found(absent, "ai", &receipt, at)
            .await
            .unwrap()
    );
    assert!(!records.settle_absent(absent, None, at).await.unwrap());
    assert!(
        !records
            .touch_settle_attempt(absent, at, None)
            .await
            .unwrap()
    );

    // Neither a plain failure nor a marked record with a live lease is an
    // unsettled write.
    let plain = frozen_record(&pool, &items, &[]).await;
    set_failed(&pool, plain, "github_api_error").await;
    let live = frozen_record(&pool, &items, &[]).await;
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', lease_owner = 'w', lease_expires_at = ?, \
         last_error_kind = 'remote_write_unverified' WHERE id = ?",
    )
    .bind(now() + Duration::minutes(5))
    .bind(live)
    .execute(&pool)
    .await
    .unwrap();
    for id in [plain, live] {
        assert!(
            !records.settle_found(id, "ai", &receipt, at).await.unwrap(),
            "{id}"
        );
        assert!(!records.settle_absent(id, None, at).await.unwrap(), "{id}");
        assert!(
            !records.touch_settle_attempt(id, at, None).await.unwrap(),
            "{id}"
        );
    }
    assert_eq!(
        records.find_by_id(plain).await.unwrap().unwrap().state,
        "failed"
    );
    assert_eq!(
        records
            .find_by_id(live)
            .await
            .unwrap()
            .unwrap()
            .lease_owner
            .as_deref(),
        Some("w")
    );

    // R8 P4: once the lease expired, a marked stored_local record is found
    // (published, lease cleared) — or ruled absent by an operator, which is
    // terminal (failed, never sent again).
    let dead_article = seed_article(&pool, "settle-dead", "ready_for_publish").await;
    let dead = frozen_record(&pool, &items, &[dead_article]).await;
    let ruled_out = frozen_record(&pool, &items, &[]).await;
    for id in [dead, ruled_out] {
        sqlx::query(
            "UPDATE publish_records SET state = 'stored_local', lease_owner = 'gone', \
             lease_expires_at = ?, last_error_kind = 'remote_write_unverified', \
             unverified_write_path = 'p.md', unverified_write_blob_shas = 'a1' WHERE id = ?",
        )
        // Expired relative to `at`, the instant the guards are asked at
        // below, not to the wall clock: `at` was taken well before this.
        .bind(at - Duration::seconds(1))
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    }
    assert!(
        records
            .settle_found(dead, "ai", &receipt, at)
            .await
            .unwrap()
    );
    let record = records.find_by_id(dead).await.unwrap().unwrap();
    assert_eq!(
        (
            record.state.as_str(),
            record.lease_owner,
            record.lease_expires_at
        ),
        ("published_remote", None, None)
    );
    assert_eq!(article(dead_article).await.0, "published");
    assert!(records.settle_absent(ruled_out, None, at).await.unwrap());
    let record = records.find_by_id(ruled_out).await.unwrap().unwrap();
    assert_eq!(
        (
            record.state.as_str(),
            record.last_error_kind.as_deref(),
            record.lease_owner
        ),
        ("failed", Some("remote_write_absent"), None)
    );
}

/// B1 / R7 N4 storage: the in-scope records a target cannot settle —
/// failed-unknown, of the category, initialised for another destination or
/// for none — lowest ids first; the target's own, out-of-window records and
/// plain failures are not among them.
#[tokio::test]
async fn settle_skipped_lists_failed_unknown_records_of_other_destinations() {
    use rss_ai_news_storage::{PublishRecordRepo, PublishRecordRepository};
    let (_dir, pool) = make_test_pool().await;
    let items = PublishItemRepo::new(pool.clone());
    let records = PublishRecordRepo::new(pool.clone());
    let mut ids = Vec::new();
    for key in ["sk-own", "sk-other", "sk-none", "sk-plain", "sk-old"] {
        let article = seed_article(&pool, key, "ready_for_publish").await;
        ids.push((frozen_record(&pool, &items, &[article]).await, article));
    }
    let [
        (own, _),
        (other, _),
        (none, _),
        (plain, _),
        (old, old_article),
    ] = ids[..]
    else {
        unreachable!()
    };
    for id in [own, other, none, old] {
        set_failed(&pool, id, "remote_write_unverified").await;
    }
    set_failed(&pool, plain, "github_api_error").await;
    age_article(&pool, old_article, 10).await;
    for (id, target) in [
        (other, Some("other/repo:main")),
        (none, None),
        (plain, Some("other/repo:main")),
        (old, Some("other/repo:main")),
    ] {
        sqlx::query("UPDATE publish_records SET remote_target = ? WHERE id = ?")
            .bind(target)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    let listed = |rows: Vec<rss_ai_news_storage::SettleCandidate>| {
        rows.into_iter().map(|row| row.id).collect::<Vec<_>>()
    };
    assert_eq!(
        listed(
            records
                .list_settle_skipped(&scope("ai", "o/r:main"), 10)
                .await
                .unwrap()
        ),
        vec![other, none]
    );
    assert_eq!(
        listed(
            records
                .list_settle_candidates(&scope("ai", "o/r:main"), 10)
                .await
                .unwrap()
        ),
        vec![own]
    );
}

/// R7 L3 / review #5: an operator confirms a legacy record's report at a
/// destination. The confirmation checks the holders of that destination as
/// a send authorisation does: another category's record unsettled there or
/// published there refuses it (nothing written); with none, the record is
/// published with the receipt and its articles promoted — and from then on
/// it holds the destination against another category's send.
#[tokio::test]
async fn operator_confirmation_rechecks_the_destination_holder() {
    use rss_ai_news_storage::{
        AuthorizeOutcome, ConfirmFoundOutcome, PublishAdvanceExtras, PublishRecordRepo,
        PublishRecordRepository, SettleConfirmation, WriteAuthorization,
    };
    let (_dir, pool) = make_test_pool().await;
    let items = PublishItemRepo::new(pool.clone());
    let records = PublishRecordRepo::new(pool.clone());
    let article = seed_article(&pool, "confirm", "ready_for_publish").await;
    let legacy = frozen_record(&pool, &items, &[article]).await;
    set_failed(&pool, legacy, "remote_write_unverified").await;
    sqlx::query(
        "UPDATE publish_records SET unverified_write_path = NULL, \
         unverified_write_blob_shas = NULL WHERE id = ?",
    )
    .bind(legacy)
    .execute(&pool)
    .await
    .unwrap();
    let other = frozen_record(&pool, &items, &[]).await;
    let path = "reports/ai/2026-11-23.md";
    let receipt_target = "github://o/r/main/reports/ai/2026-11-23.md";
    let destination = WriteAuthorization {
        id: legacy,
        category_key: "ai",
        target_identity: "o/r:main",
        receipt_target,
        path,
        blob_sha: "",
    };
    let receipt = PublishAdvanceExtras {
        local_path: None,
        remote_target: Some(receipt_target.to_string()),
        commit_sha: Some("c0ffee".to_string()),
    };
    let confirm = |category: Option<&'static str>| {
        let records = records.clone();
        let receipt = receipt.clone();
        async move {
            records
                .confirm_settle_found(&SettleConfirmation {
                    id: legacy,
                    category_key: category,
                    destination,
                    receipt: &receipt,
                    note: Some("confirmed by publish-audit"),
                    row_version: None,
                    now: now(),
                })
                .await
                .unwrap()
        }
    };
    let state_of = |id: i64| {
        let records = records.clone();
        async move { records.find_by_id(id).await.unwrap().unwrap().state }
    };
    // Another category's write there is unsettled (stored_local or
    // failed-unknown), then it is published there: held both times.
    for setup in [
        "UPDATE publish_records SET state = 'stored_local', category_key = 'ml', \
         last_error_kind = 'remote_write_unverified', remote_target = 'O/R:main', \
         unverified_write_path = 'Reports/AI/2026-11-23.md', \
         unverified_write_blob_shas = '6131000000000000000000000000000000000000' WHERE id = ?",
        "UPDATE publish_records SET state = 'published_remote', category_key = 'ml', \
         last_error_kind = NULL, unverified_write_path = NULL, unverified_write_blob_shas = NULL, \
         remote_target = 'github://o/r/main/reports/ai/2026-11-23.md' WHERE id = ?",
    ] {
        sqlx::query(setup).bind(other).execute(&pool).await.unwrap();
        assert_eq!(
            confirm(None).await,
            ConfirmFoundOutcome::HeldBy { holder_id: other }
        );
        assert_eq!(state_of(legacy).await, "failed", "nothing written");
        assert_eq!(ai_off_candidates(&items).await, Vec::<i64>::new());
    }

    // No holder: settled, articles promoted.
    sqlx::query("UPDATE publish_records SET state = 'failed', category_key = 'ml' WHERE id = ?")
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        confirm(Some("ml")).await,
        ConfirmFoundOutcome::NotFailedUnknown,
        "R8 P6: the final guard checks the category"
    );
    assert_eq!(state_of(legacy).await, "failed", "nothing written");
    assert_eq!(confirm(Some("ai")).await, ConfirmFoundOutcome::Settled);
    let record = records.find_by_id(legacy).await.unwrap().unwrap();
    assert_eq!(record.state, "published_remote");
    assert_eq!(
        record.last_error.as_deref(),
        Some("confirmed by publish-audit"),
        "R8 P5: the note is kept"
    );
    assert_eq!(record.remote_target.as_deref(), Some(receipt_target));
    assert_eq!(record.commit_sha.as_deref(), Some("c0ffee"));
    let article_state: String = sqlx::query_scalar("SELECT state FROM articles WHERE id = ?")
        .bind(article)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(article_state, "published");
    assert_eq!(confirm(None).await, ConfirmFoundOutcome::NotFailedUnknown);

    // The settled record now holds the destination against another
    // category's send authorisation.
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', lease_owner = 'w', \
         remote_target = 'o/r:main', last_error_kind = NULL WHERE id = ?",
    )
    .bind(other)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        records
            .authorize_remote_write(
                "w",
                &[WriteAuthorization {
                    id: other,
                    category_key: "ml",
                    blob_sha: "6131000000000000000000000000000000000000",
                    ..destination
                }],
                now()
            )
            .await
            .unwrap(),
        AuthorizeOutcome::HeldBy {
            record_id: other,
            holder_id: legacy
        }
    );
}

/// R7 L3: the audit listing names every failed-unknown record (legacy and
/// recorded), optionally of one category, lowest ids first, with what
/// `publish-audit` shows; plain failures are not listed.
#[tokio::test]
async fn failed_unknown_records_are_listed_for_the_audit() {
    use rss_ai_news_storage::{PublishRecordRepo, PublishRecordRepository};
    let (_dir, pool) = make_test_pool().await;
    let items = PublishItemRepo::new(pool.clone());
    let records = PublishRecordRepo::new(pool.clone());
    let recorded = frozen_record(&pool, &items, &[]).await;
    let legacy = frozen_record(&pool, &items, &[]).await;
    let plain = frozen_record(&pool, &items, &[]).await;
    let other_category = frozen_record(&pool, &items, &[]).await;
    let dead = frozen_record(&pool, &items, &[]).await;
    let live = frozen_record(&pool, &items, &[]).await;
    for id in [recorded, legacy, other_category] {
        set_failed(&pool, id, "remote_write_unverified").await;
    }
    // R8 P4: a marked stored_local record is listed once its lease expired.
    for (id, expires) in [
        (dead, now() - Duration::minutes(1)),
        (live, now() + Duration::minutes(5)),
    ] {
        sqlx::query(
            "UPDATE publish_records SET state = 'stored_local', lease_owner = 'w', \
             lease_expires_at = ?, last_error_kind = 'remote_write_unverified', \
             unverified_write_path = 'p.md', unverified_write_blob_shas = 'a1' WHERE id = ?",
        )
        .bind(expires)
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    }
    set_failed(&pool, plain, "github_api_error").await;
    sqlx::query(
        "UPDATE publish_records SET unverified_write_path = NULL, \
         unverified_write_blob_shas = NULL, last_error = 'quarantined at upgrade' WHERE id = ?",
    )
    .bind(legacy)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE publish_records SET category_key = 'ml' WHERE id = ?")
        .bind(other_category)
        .execute(&pool)
        .await
        .unwrap();
    let all = records.list_failed_unknown(None, now()).await.unwrap();
    assert_eq!(
        all.iter().map(|record| record.id).collect::<Vec<_>>(),
        vec![recorded, legacy, other_category, dead]
    );
    assert!(all[3].is_stored_local() && !all[0].is_stored_local());
    let ai = records
        .list_failed_unknown(Some("ai"), now())
        .await
        .unwrap();
    assert_eq!(
        ai.iter().map(|record| record.id).collect::<Vec<_>>(),
        vec![recorded, legacy, dead]
    );
    assert!(!ai[0].is_legacy());
    assert_eq!(ai[0].unverified_write_path.as_deref(), Some("p.md"));
    assert_eq!(ai[0].unverified_candidates(), vec!["a1"]);
    assert!(ai[1].is_legacy());
    assert_eq!(ai[1].last_error.as_deref(), Some("quarantined at upgrade"));
    assert_eq!(ai[1].remote_target.as_deref(), Some("o/r:main"));
    assert_eq!(ai[1].report_date, "2026-04-28");
}

/// R8 P10: the legacy report pages by id, so every in-scope legacy record
/// is reported however many there are, and counts what a capped report
/// left out.
#[tokio::test]
async fn legacy_records_page_by_id_and_count_the_rest() {
    use rss_ai_news_storage::{PublishRecordRepo, PublishRecordRepository};
    let (_dir, pool) = make_test_pool().await;
    let items = PublishItemRepo::new(pool.clone());
    let records = PublishRecordRepo::new(pool.clone());
    let mut legacy = Vec::new();
    for key in ["lg-1", "lg-2", "lg-3"] {
        let article = seed_article(&pool, key, "ready_for_publish").await;
        let id = frozen_record(&pool, &items, &[article]).await;
        set_failed(&pool, id, "remote_write_unverified").await;
        sqlx::query(
            "UPDATE publish_records SET unverified_write_path = NULL, \
             unverified_write_blob_shas = NULL WHERE id = ?",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        legacy.push(id);
    }
    let page = |after: i64| {
        let records = records.clone();
        async move {
            records
                .list_settle_legacy(&scope("ai", "o/r:main"), after, 2)
                .await
                .unwrap()
                .into_iter()
                .map(|row| row.id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(page(0).await, legacy[..2].to_vec());
    assert_eq!(page(legacy[1]).await, legacy[2..].to_vec());
    assert_eq!(page(legacy[2]).await, Vec::<i64>::new());
    let count = |after: i64| {
        let records = records.clone();
        async move {
            records
                .count_settle_legacy(&scope("ai", "o/r:main"), after)
                .await
                .unwrap()
        }
    };
    assert_eq!(count(0).await, 3);
    assert_eq!(count(legacy[1]).await, 1);
    assert_eq!(count(legacy[2]).await, 0);
}

/// R9 Q1 / Q10: an operator's confirmation carries the row version the
/// listing showed. Any change of the record since (a claim, a send
/// authorisation, a release: each moves `updated_at` or a counter) makes
/// the final UPDATE match nothing: found and absent write nothing. At the
/// listed version the absent keeps its note as `last_error` in the same
/// statement.
#[tokio::test]
async fn a_confirmation_at_another_row_version_writes_nothing() {
    use rss_ai_news_storage::{
        AbsentConfirmation, ConfirmFoundOutcome, PublishAdvanceExtras, PublishRecordRepo,
        PublishRecordRepository, SettleConfirmation, WriteAuthorization,
    };
    let (_dir, pool) = make_test_pool().await;
    let items = PublishItemRepo::new(pool.clone());
    let records = PublishRecordRepo::new(pool.clone());
    let id = frozen_record(&pool, &items, &[]).await;
    set_failed(&pool, id, "remote_write_unverified").await;
    let version = |records: PublishRecordRepo| async move {
        records
            .list_failed_unknown(None, now())
            .await
            .unwrap()
            .into_iter()
            .find(|record| record.id == id)
            .unwrap()
            .row_version
    };
    let listed = version(records.clone()).await;
    let absent = |row_version: &str| {
        let records = records.clone();
        let row_version = row_version.to_string();
        async move {
            records
                .confirm_settle_absent(&AbsentConfirmation {
                    id,
                    category_key: Some("ai"),
                    row_version: Some(&row_version),
                    note: Some("publish-audit absent: evidence"),
                    now: now(),
                })
                .await
                .unwrap()
        }
    };
    sqlx::query("UPDATE publish_records SET attempt_count = attempt_count + 1 WHERE id = ?")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(!absent(&listed).await, "a counter moved");
    let counted = version(records.clone()).await;
    assert_ne!(counted, listed);
    sqlx::query("UPDATE publish_records SET updated_at = ? WHERE id = ?")
        .bind(now() + Duration::seconds(3))
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(!absent(&counted).await, "updated_at moved");
    let receipt = PublishAdvanceExtras {
        local_path: None,
        remote_target: Some("github://o/r/main/p.md".to_string()),
        commit_sha: Some("c0ffee".to_string()),
    };
    assert_eq!(
        records
            .confirm_settle_found(&SettleConfirmation {
                id,
                category_key: Some("ai"),
                destination: WriteAuthorization {
                    id,
                    category_key: "ai",
                    target_identity: "o/r:main",
                    receipt_target: "github://o/r/main/p.md",
                    path: "p.md",
                    blob_sha: "",
                },
                receipt: &receipt,
                note: Some("publish-audit found"),
                row_version: Some(&counted),
                now: now(),
            })
            .await
            .unwrap(),
        ConfirmFoundOutcome::NotFailedUnknown
    );
    let row: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT state, last_error_kind, last_error FROM publish_records WHERE id = ?",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.1.as_deref(), Some("remote_write_unverified"), "{row:?}");

    let current = version(records.clone()).await;
    assert!(absent(&current).await);
    let row: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT state, last_error_kind, last_error FROM publish_records WHERE id = ?",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "failed".to_string(),
            Some("remote_write_absent".to_string()),
            Some("publish-audit absent: evidence".to_string())
        )
    );
}
