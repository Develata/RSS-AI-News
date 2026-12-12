//! W11-P3-C-4：[`PublishRecordRepo`] + [`PublishItemRepo`] PG 分支冒烟。
//!
//! 覆盖：
//!   - `create_if_new` ON CONFLICT(idempotency_key) DO NOTHING + find_by_*
//!   - `claim_pending_for_freeze` PG FOR UPDATE SKIP LOCKED 路径
//!   - `release_advance` 跨状态推进
//!   - `release_terminal_advance_with_articles` 跨表事务（publish_records
//!     UPDATE + articles UPDATE * N）
//!   - `freeze_snapshot`（PublishItem）跨表事务
//!
//! 默认 `#[ignore]`，需要 docker。

mod common;

use std::num::NonZeroU32;

use common::pg::{PgTestContext, make_pg_test_pool};
use rss_ai_news_storage::{
    ClaimRequest, FreezeSnapshotItem, FreezeSnapshotStatus, NewPublishRecord, PublishAdvanceExtras,
    PublishItemRepo, PublishItemRepository, PublishRecordRepo, PublishRecordRepository,
    PublishState, PublishTimestampField, TerminalAdvanceStatus,
};
use time::OffsetDateTime;

fn lease_expires(now: OffsetDateTime) -> OffsetDateTime {
    now + time::Duration::minutes(5)
}

fn new_record(
    key: &str,
    category: &str,
    render_version: i64,
    selection_policy_version: i64,
) -> NewPublishRecord {
    NewPublishRecord {
        idempotency_key: key.to_string(),
        category_key: category.to_string(),
        report_date: "2026-05-17".to_string(),
        target_timezone: "UTC".to_string(),
        render_version,
        selection_policy_version,
        remote_target: None,
    }
}

/// 给 publish_records.render_version / selection_policy_version 准备一对 FK 满足的
/// rule_versions 行（kind 任意，status='superseded' 避免触发 partial unique）。
async fn seed_render_and_policy_rules(ctx: &PgTestContext, tag: &str) -> (i64, i64) {
    let render_id: i64 = sqlx::query_scalar(
        "INSERT INTO rule_versions (kind, version_tag, description, payload_sha256, status) \
         VALUES ('render', $1, 'r', $2, 'superseded') RETURNING id",
    )
    .bind(format!("render-{tag}"))
    .bind(format!("sha-render-{tag}"))
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    let policy_id: i64 = sqlx::query_scalar(
        "INSERT INTO rule_versions (kind, version_tag, description, payload_sha256, status) \
         VALUES ('selection_policy', $1, 'p', $2, 'superseded') RETURNING id",
    )
    .bind(format!("policy-{tag}"))
    .bind(format!("sha-policy-{tag}"))
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    (render_id, policy_id)
}

async fn seed_article(ctx: &PgTestContext, hash: &str, uid: &str, state: &str) -> i64 {
    let rule_id: i64 = sqlx::query_scalar(
        "INSERT INTO rule_versions (kind, version_tag, description, payload_sha256, status) \
         VALUES ('config', $1, 'c', $2, 'superseded') RETURNING id",
    )
    .bind(format!("cfg-{uid}"))
    .bind(format!("sha-cfg-{uid}"))
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    let source_id: i64 = sqlx::query_scalar(
        "INSERT INTO feed_sources (category_key, source_key, display_name, feed_url, \
            feed_kind, config_version) \
         VALUES ('ai', $1, 'AI Main', 'https://example.com/feed.xml', 'rss', $2) \
         RETURNING id",
    )
    .bind(format!("src-{uid}"))
    .bind(rule_id)
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    let entry_id: i64 = sqlx::query_scalar(
        "INSERT INTO feed_entries (source_id, feed_entry_uid, normalized_link, link_hash, \
            title_raw, discovered_at, state, dedup_decision) \
         VALUES ($1, $2, $3, $4, 'title', $5, 'pending_fetch', 'fresh') RETURNING id",
    )
    .bind(source_id)
    .bind(uid)
    .bind(format!("https://example.com/{uid}"))
    .bind(format!("hash-{uid}"))
    .bind(OffsetDateTime::now_utc())
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    let ext_id: i64 = sqlx::query_scalar(
        "INSERT INTO rule_versions (kind, version_tag, description, payload_sha256, status) \
         VALUES ('extractor', $1, 'e', $2, 'superseded') RETURNING id",
    )
    .bind(format!("ext-{uid}"))
    .bind(format!("sha-ext-{uid}"))
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    sqlx::query_scalar(
        "INSERT INTO articles (content_hash, canonical_link, title, body_text, \
            extractor_strategy, extractor_version, content_quality, origin_feed_entry_id, state) \
         VALUES ($1, 'https://example.com/a', 'title', 'body', 'readability', $2, 'high', $3, $4) \
         RETURNING id",
    )
    .bind(hash)
    .bind(ext_id)
    .bind(entry_id)
    .bind(state)
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_create_if_new_then_claim_then_release_advance() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "case1").await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());

    // create_if_new：首次返 Some(id)，二次返 None（ON CONFLICT DO NOTHING）
    let first = repo
        .create_if_new(&new_record("idem-1", "ai", render, policy))
        .await
        .expect("pg create_if_new first")
        .expect("first inserts");
    let second = repo
        .create_if_new(&new_record("idem-1", "ai", render, policy))
        .await
        .expect("pg create_if_new second");
    assert!(
        second.is_none(),
        "ON CONFLICT DO NOTHING returns no id on second call"
    );

    // claim_pending_for_freeze：拿到刚 INSERT 的 pending 行
    let now = OffsetDateTime::now_utc();
    let claimed = repo
        .claim_pending_for_freeze(&ClaimRequest {
            owner: "worker-A".to_string(),
            now,
            lease_expires_at: lease_expires(now),
            batch_size: 4,
            max_attempts: 5,
        })
        .await
        .expect("pg claim_pending");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, first);

    // release_advance pending → snapshot_frozen
    let advanced = repo
        .release_advance(
            first,
            "worker-A",
            PublishState::Pending,
            PublishState::SnapshotFrozen,
            PublishTimestampField::SnapshotFrozenAt,
            now,
            PublishAdvanceExtras::default(),
        )
        .await
        .expect("pg release_advance");
    assert!(advanced, "advance applied");

    let after = repo.find_by_id(first).await.unwrap().unwrap();
    assert_eq!(after.state, "snapshot_frozen");
    assert_eq!(after.lease_owner, None, "lease cleared after advance");
    assert!(after.snapshot_frozen_at.is_some());
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_release_empty_snapshot_returns_record_to_pending_and_refunds_attempt() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "empty").await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let id = repo
        .create_if_new(&new_record("idem-empty", "ai", render, policy))
        .await
        .expect("create")
        .expect("inserted");
    let now = OffsetDateTime::now_utc();
    let request = ClaimRequest {
        owner: "worker-A".to_string(),
        now,
        lease_expires_at: lease_expires(now),
        batch_size: 1,
        max_attempts: 5,
    };
    let claimed = repo
        .claim_publish_by_ids(&request, PublishState::Pending, &[id])
        .await
        .expect("claim");
    assert_eq!(claimed.len(), 1);

    assert!(
        !repo
            .release_empty_snapshot(id, "someone-else", now)
            .await
            .expect("foreign owner")
    );
    assert!(
        repo.release_empty_snapshot(id, "worker-A", now)
            .await
            .expect("release")
    );

    let after = repo.find_by_id(id).await.unwrap().unwrap();
    assert_eq!(after.state, "pending");
    assert_eq!(after.attempt_count, 0);
    assert_eq!(after.lease_owner, None);
    assert_eq!(after.last_error_kind.as_deref(), Some("snapshot_empty"));
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_claim_by_ids_skips_row_locked_by_another_transaction() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "skip-locked").await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let id = repo
        .create_if_new(&new_record("idem-locked", "ai", render, policy))
        .await
        .expect("create")
        .expect("inserted");

    let mut holder = ctx.pg_pool().begin().await.expect("begin");
    sqlx::query("SELECT id FROM publish_records WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut *holder)
        .await
        .expect("hold row lock");

    let now = OffsetDateTime::now_utc();
    let request = ClaimRequest {
        owner: "worker-B".to_string(),
        now,
        lease_expires_at: lease_expires(now),
        batch_size: 1,
        max_attempts: 5,
    };
    // A plain UPDATE would block here until `holder` ends.
    let claimed = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        repo.claim_publish_by_ids(&request, PublishState::Pending, &[id]),
    )
    .await
    .expect("claim must not wait for the row lock")
    .expect("claim");
    assert!(claimed.is_empty(), "locked row is skipped");

    holder.rollback().await.expect("release lock");
    let claimed = repo
        .claim_publish_by_ids(&request, PublishState::Pending, &[id])
        .await
        .expect("claim after release");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, id);
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_release_terminal_advance_with_articles_promotes_atomically() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "case2").await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());

    // 先准备 publish_record 至 stored_local 状态
    let pr_id = repo
        .create_if_new(&new_record("idem-terminal", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    let now = OffsetDateTime::now_utc();
    // claim → snapshot_frozen → rendered → stored_local（手动推进 3 状态）
    let _ = repo
        .claim_pending_for_freeze(&ClaimRequest {
            owner: "w".to_string(),
            now,
            lease_expires_at: lease_expires(now),
            batch_size: 1,
            max_attempts: 5,
        })
        .await
        .unwrap();
    repo.release_advance(
        pr_id,
        "w",
        PublishState::Pending,
        PublishState::SnapshotFrozen,
        PublishTimestampField::SnapshotFrozenAt,
        now,
        PublishAdvanceExtras::default(),
    )
    .await
    .unwrap();
    let _ = repo
        .claim_frozen_for_render(&ClaimRequest {
            owner: "w".to_string(),
            now,
            lease_expires_at: lease_expires(now),
            batch_size: 1,
            max_attempts: 5,
        })
        .await
        .unwrap();
    repo.release_advance(
        pr_id,
        "w",
        PublishState::SnapshotFrozen,
        PublishState::Rendered,
        PublishTimestampField::RenderedAt,
        now,
        PublishAdvanceExtras::default(),
    )
    .await
    .unwrap();
    let _ = repo
        .claim_rendered_for_local_store(&ClaimRequest {
            owner: "w".to_string(),
            now,
            lease_expires_at: lease_expires(now),
            batch_size: 1,
            max_attempts: 5,
        })
        .await
        .unwrap();
    repo.release_advance(
        pr_id,
        "w",
        PublishState::Rendered,
        PublishState::StoredLocal,
        PublishTimestampField::LocalStoredAt,
        now,
        PublishAdvanceExtras::default(),
    )
    .await
    .unwrap();
    // claim 4: stored_local → 准备走 terminal
    let claimed_for_remote = repo
        .claim_local_for_remote_publish(&ClaimRequest {
            owner: "w".to_string(),
            now,
            lease_expires_at: lease_expires(now),
            batch_size: 1,
            max_attempts: 5,
        })
        .await
        .unwrap();
    assert_eq!(claimed_for_remote.len(), 1);

    // 准备 ready_for_publish 的两篇 article
    let a1 = seed_article(&ctx, "hash-pub-1", "uid-pub-1", "ready_for_publish").await;
    let a2 = seed_article(&ctx, "hash-pub-2", "uid-pub-2", "ready_for_publish").await;

    let outcome = repo
        .release_terminal_advance_with_articles(
            pr_id,
            "w",
            PublishState::StoredLocal,
            PublishState::PublishedLocal,
            PublishTimestampField::RemotePublishedAt,
            vec![a1, a2],
            PublishAdvanceExtras::default(),
            now,
        )
        .await
        .expect("pg release_terminal");
    assert_eq!(outcome.status, TerminalAdvanceStatus::Advanced);

    // 验证两篇 article 都进 published
    for a in [a1, a2] {
        let state: String = sqlx::query_scalar("SELECT state FROM articles WHERE id = $1")
            .bind(a)
            .fetch_one(ctx.pg_pool())
            .await
            .unwrap();
        assert_eq!(state, "published");
    }
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_freeze_snapshot_inserts_publish_items_in_tx() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "case3").await;
    let pr_repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let item_repo = PublishItemRepo::new_with_storage(ctx.storage_pool().clone());

    let pr_id = pr_repo
        .create_if_new(&new_record("idem-freeze", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    let now = OffsetDateTime::now_utc();
    let _ = pr_repo
        .claim_pending_for_freeze(&ClaimRequest {
            owner: "frz".to_string(),
            now,
            lease_expires_at: lease_expires(now),
            batch_size: 1,
            max_attempts: 5,
        })
        .await
        .unwrap();

    let a1 = seed_article(&ctx, "hash-frz-1", "uid-frz-1", "persisted").await;
    let a2 = seed_article(&ctx, "hash-frz-2", "uid-frz-2", "persisted").await;

    let items = vec![
        FreezeSnapshotItem {
            position: 1,
            article_id: a1,
            article_ai_result_id: None,
            frozen_title: "Title 1".to_string(),
            frozen_summary: "Summary 1".to_string(),
            frozen_tags_json: "[]".to_string(),
            frozen_score: None,
            frozen_canonical_link: "https://example.com/1".to_string(),
            frozen_source_display_name: "AI Main".to_string(),
        },
        FreezeSnapshotItem {
            position: 2,
            article_id: a2,
            article_ai_result_id: None,
            frozen_title: "Title 2".to_string(),
            frozen_summary: "Summary 2".to_string(),
            frozen_tags_json: "[]".to_string(),
            frozen_score: None,
            frozen_canonical_link: "https://example.com/2".to_string(),
            frozen_source_display_name: "AI Main".to_string(),
        },
    ];

    let outcome = item_repo
        .freeze_snapshot(pr_id, "frz", items, vec![a1, a2], now)
        .await
        .expect("pg freeze_snapshot");
    assert_eq!(outcome.status, FreezeSnapshotStatus::Frozen);
    assert_eq!(outcome.item_ids.len(), 2);

    // publish_record 进 snapshot_frozen
    let pr = pr_repo.find_by_id(pr_id).await.unwrap().unwrap();
    assert_eq!(pr.state, "snapshot_frozen");
    assert!(pr.snapshot_frozen_at.is_some());

    // 两篇 article 进 ready_for_publish
    for a in [a1, a2] {
        let state: String = sqlx::query_scalar("SELECT state FROM articles WHERE id = $1")
            .bind(a)
            .fetch_one(ctx.pg_pool())
            .await
            .unwrap();
        assert_eq!(state, "ready_for_publish");
    }

    // publish_items 按 position 排序返回
    let items = item_repo.list_by_publish_record(pr_id).await.unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(item_repo.count_by_publish_record(pr_id).await.unwrap(), 2);
    assert_eq!(
        item_repo
            .article_ids_by_publish_record(pr_id)
            .await
            .unwrap(),
        vec![a1, a2]
    );
    assert_eq!(items[0].position, 1);
    assert_eq!(items[1].position, 2);
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_select_ai_off_passthrough_handles_null_columns() {
    // 验证 NULL::BIGINT / NULL::INTEGER 类型 cast 让 sqlx decode 工作
    let ctx = make_pg_test_pool().await;
    let item_repo = PublishItemRepo::new_with_storage(ctx.storage_pool().clone());

    seed_article(&ctx, "hash-passthrough", "uid-passthrough", "persisted").await;

    let rows = item_repo
        .select_ai_off_passthrough_candidates(
            "ai",
            time::OffsetDateTime::UNIX_EPOCH,
            time::OffsetDateTime::now_utc() + time::Duration::days(365),
            NonZeroU32::new(10).unwrap(),
        )
        .await
        .expect("pg select_ai_off_passthrough_candidates");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].article_ai_result_id, None);
    assert_eq!(rows[0].importance_score, None);
    assert_eq!(rows[0].category_key, "ai");
}

#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_ai_selection_includes_the_exact_microsecond_boundary() {
    let ctx = make_pg_test_pool().await;
    let pool = ctx.pg_pool();
    let repo = PublishItemRepo::new_with_storage(ctx.storage_pool().clone());
    let article = seed_article(&ctx, "window", "window", "ready_for_publish").await;
    let at = OffsetDateTime::from_unix_timestamp(1_700_006_399).unwrap()
        + time::Duration::microseconds(999_999);
    sqlx::query("UPDATE feed_entries SET published_at = $1 WHERE id = (SELECT origin_feed_entry_id FROM articles WHERE id = $2)")
        .bind(at)
        .bind(article)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "WITH rules AS (INSERT INTO rule_versions(kind, version_tag, description, payload_sha256) \
         VALUES ('prompt', 'window', '', 'p'), ('ai_output_schema', 'window', '', 's') RETURNING kind, id) \
         INSERT INTO article_ai_results(article_id, model_id, prompt_version, output_schema_version, \
             state, keep_decision, importance_score, summary, tags_json) \
         SELECT $1, v.model, p.id, s.id, 'succeeded', v.keep, v.score, v.model, v.tags \
         FROM rules p, rules s, (VALUES \
             (1,'lower',1,65,'[]'), (2,'first',1,80,'[\"winner\"]'), \
             (3,'tied',1,80,'[]'), (4,'filtered',0,99,'[]') \
         ) AS v(position,model,keep,score,tags) \
         WHERE p.kind = 'prompt' AND s.kind = 'ai_output_schema' ORDER BY v.position",
    )
    .bind(article)
    .execute(pool)
    .await
    .unwrap();
    let max = NonZeroU32::new(1).unwrap();
    let rows = repo
        .select_ai_path_candidates("ai", 0, at, at, max)
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.article_id).collect::<Vec<_>>(),
        [article]
    );
    assert_eq!(rows[0].summary, "first");
    assert_eq!(rows[0].importance_score, Some(80));
    assert_eq!(rows[0].tags_json, "[\"winner\"]");
    let next = at + time::Duration::MICROSECOND;
    assert!(
        repo.select_ai_path_candidates("ai", 0, next, next, max)
            .await
            .unwrap()
            .is_empty()
    );
}

/// B8: the render timestamp is fixed at microsecond precision so it survives
/// the PostgreSQL `timestamptz` round trip unchanged; later stages read it
/// back from the claim to re-render byte-identical reports.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_claim_returns_rendered_at_unchanged_at_microsecond_precision() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "rendered-at").await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let id = repo
        .create_if_new(&new_record("idem-rendered-at", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    sqlx::query("UPDATE publish_records SET state = 'snapshot_frozen' WHERE id = $1")
        .bind(id)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    let now = OffsetDateTime::now_utc();
    let request = |owner: &str| ClaimRequest {
        owner: owner.to_string(),
        now,
        lease_expires_at: lease_expires(now),
        batch_size: 1,
        max_attempts: 5,
    };
    let claimed = repo
        .claim_publish_by_ids(&request("render"), PublishState::SnapshotFrozen, &[id])
        .await
        .unwrap();
    assert_eq!(claimed[0].rendered_at, None);
    let rendered_at = OffsetDateTime::from_unix_timestamp_nanos(1_763_700_000_123_456_000).unwrap();
    assert!(
        repo.release_advance(
            id,
            "render",
            PublishState::SnapshotFrozen,
            PublishState::Rendered,
            PublishTimestampField::RenderedAt,
            rendered_at,
            PublishAdvanceExtras::default(),
        )
        .await
        .unwrap()
    );

    let claimed = repo
        .claim_rendered_for_local_store(&request("store"))
        .await
        .unwrap();

    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].rendered_at, Some(rendered_at));
}

/// B13 parity: PostgreSQL compares `timestamptz` by instant, so a lease ending
/// 0.5 s after a whole-second `now` is live for every lease predicate (the
/// SQLite twin is `sqlite_lease_predicates_compare_instants_not_rfc3339_text`).
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_lease_predicates_treat_subsecond_lease_as_live() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "subsec").await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let live = repo
        .create_if_new(&new_record("idem-subsec-live", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    let exhausted = repo
        .create_if_new(&new_record("idem-subsec-exhausted", "ml", render, policy))
        .await
        .unwrap()
        .unwrap();
    let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
    let lease_until = now + time::Duration::milliseconds(500);
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', lease_owner = 'holder', \
         lease_expires_at = $1, attempt_count = CASE WHEN id = $2 THEN 5 ELSE 1 END, \
         stage_attempt_count = CASE WHEN id = $2 THEN 5 ELSE 1 END \
         WHERE id IN ($2, $3)",
    )
    .bind(lease_until)
    .bind(exhausted)
    .bind(live)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    let request = ClaimRequest {
        owner: "thief".to_string(),
        now,
        lease_expires_at: lease_expires(now),
        batch_size: 4,
        max_attempts: 5,
    };

    assert_eq!(repo.reclaim_expired_leases(now).await.unwrap(), 0);
    assert!(
        repo.claim_local_for_remote_publish(&request)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        repo.claim_publish_by_ids(&request, PublishState::StoredLocal, &[live])
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(repo.terminalize_exhausted(5, now).await.unwrap(), 0);

    let later = now + time::Duration::seconds(1);
    assert_eq!(repo.terminalize_exhausted(5, later).await.unwrap(), 1);
    assert_eq!(repo.reclaim_expired_leases(later).await.unwrap(), 1);
}

/// B1 (ADR 0012) on PostgreSQL: the budget is per stage. With
/// `max_attempts = 1` a record still advances freeze → render (the advance
/// resets the stage counter), and one retryable failure in the render stage
/// exhausts that stage's budget.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_publish_budget_is_per_stage() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "stage-budget").await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let id = repo
        .create_if_new(&new_record("idem-stage-budget", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    let now = OffsetDateTime::now_utc();
    let request = |owner: &str| ClaimRequest {
        owner: owner.to_string(),
        now,
        lease_expires_at: lease_expires(now),
        batch_size: 1,
        max_attempts: 1,
    };
    assert_eq!(
        repo.claim_publish_by_ids(&request("freeze"), PublishState::Pending, &[id])
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        repo.release_advance(
            id,
            "freeze",
            PublishState::Pending,
            PublishState::SnapshotFrozen,
            PublishTimestampField::SnapshotFrozenAt,
            now,
            PublishAdvanceExtras::default(),
        )
        .await
        .unwrap()
    );
    let counters = || async {
        sqlx::query_as::<_, (String, i64, i64)>(
            "SELECT state, attempt_count, stage_attempt_count FROM publish_records WHERE id = $1",
        )
        .bind(id)
        .fetch_one(ctx.pg_pool())
        .await
        .unwrap()
    };
    assert_eq!(counters().await, ("snapshot_frozen".to_string(), 1, 0));

    let claimed = repo
        .claim_frozen_for_render(&request("render"))
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1, "a new stage starts with a fresh budget");
    let outcome = repo
        .release_retryable_failure(id, "render", "boom", "db_timeout", 1, now)
        .await
        .unwrap();

    assert!(outcome.released && outcome.exhausted);
    assert_eq!(counters().await, ("failed".to_string(), 2, 1));
}

/// R1-P-S15 on PostgreSQL: the category-scoped pending claim skips an older
/// pending record of another category.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_pending_claim_in_category_skips_other_categories() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "cat-claim").await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let older_ai = repo
        .create_if_new(&new_record("idem-cat-ai", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    let ml = repo
        .create_if_new(&new_record("idem-cat-ml", "ml", render, policy))
        .await
        .unwrap()
        .unwrap();
    let now = OffsetDateTime::now_utc();
    let claimed = repo
        .claim_pending_for_freeze_in_category(
            &ClaimRequest {
                owner: "cat".to_string(),
                now,
                lease_expires_at: lease_expires(now),
                batch_size: 1,
                max_attempts: 5,
            },
            "ml",
        )
        .await
        .unwrap();
    assert_eq!(claimed.iter().map(|r| r.id).collect::<Vec<_>>(), vec![ml]);
    let ai_owner: Option<String> =
        sqlx::query_scalar("SELECT lease_owner FROM publish_records WHERE id = $1")
            .bind(older_ai)
            .fetch_one(ctx.pg_pool())
            .await
            .unwrap();
    assert_eq!(ai_owner, None);
}

/// R1-P-S12 on PostgreSQL: the rate-limit wait blocks the state-scan and
/// the by-id claim until its instant, and the next advance clears it.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_rate_limit_wait_is_honoured_by_every_claim_and_cleared_on_advance() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "rl-wait").await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let id = repo
        .create_if_new(&new_record("idem-rl-wait", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    sqlx::query("UPDATE publish_records SET state = 'stored_local' WHERE id = $1")
        .bind(id)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    let request = |owner: &str, now: OffsetDateTime| ClaimRequest {
        owner: owner.to_string(),
        now,
        lease_expires_at: lease_expires(now),
        batch_size: 1,
        max_attempts: 5,
    };
    let first = OffsetDateTime::now_utc();
    assert_eq!(
        repo.claim_local_for_remote_publish(&request("w1", first))
            .await
            .unwrap()
            .len(),
        1
    );
    let not_before = first + time::Duration::milliseconds(60_500);
    repo.release_retryable_failure_until(
        id,
        "w1",
        "rate limited",
        "github_rate_limit",
        5,
        Some(not_before),
        first,
    )
    .await
    .unwrap();

    let early = not_before - time::Duration::milliseconds(1);
    assert!(
        repo.claim_local_for_remote_publish(&request("w2", early))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        repo.claim_publish_by_ids(&request("w2", early), PublishState::StoredLocal, &[id])
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        repo.claim_publish_by_ids(&request("w3", not_before), PublishState::StoredLocal, &[id])
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        repo.release_advance(
            id,
            "w3",
            PublishState::StoredLocal,
            PublishState::PublishedRemote,
            PublishTimestampField::RemotePublishedAt,
            not_before,
            PublishAdvanceExtras::default(),
        )
        .await
        .unwrap()
    );
    let wait: Option<OffsetDateTime> =
        sqlx::query_scalar("SELECT next_attempt_at FROM publish_records WHERE id = $1")
            .bind(id)
            .fetch_one(ctx.pg_pool())
            .await
            .unwrap();
    assert_eq!(wait, None);
}

/// R3F-S15 on PostgreSQL: the by-id freeze claim filters the category in SQL.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_by_id_freeze_claim_requires_the_category() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "by-id-cat").await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let id = repo
        .create_if_new(&new_record("idem-by-id-cat", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    let now = OffsetDateTime::now_utc();
    let request = |owner: &str| ClaimRequest {
        owner: owner.to_string(),
        now,
        lease_expires_at: lease_expires(now),
        batch_size: 1,
        max_attempts: 5,
    };

    assert!(
        repo.claim_pending_for_freeze_by_id_in_category(&request("c1"), id, "ml")
            .await
            .unwrap()
            .is_empty()
    );
    let (attempts, lease_owner): (i64, Option<String>) =
        sqlx::query_as("SELECT attempt_count, lease_owner FROM publish_records WHERE id = $1")
            .bind(id)
            .fetch_one(ctx.pg_pool())
            .await
            .unwrap();
    assert_eq!((attempts, lease_owner), (0, None), "never claimed");
    assert_eq!(
        repo.claim_pending_for_freeze_by_id_in_category(&request("c2"), id, "ai")
            .await
            .unwrap()
            .len(),
        1
    );
}

/// R3F-B2 / S12 on PostgreSQL: a deferred retry keeps the state, clears the
/// lease, refunds the claim on both counters and persists the wait; a release
/// for another state changes nothing; `None` clears the wait.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_deferred_retry_keeps_state_refunds_the_claim_and_persists_the_wait() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "deferred").await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let id = repo
        .create_if_new(&new_record("idem-deferred", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    sqlx::query("UPDATE publish_records SET state = 'stored_local' WHERE id = $1")
        .bind(id)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    let request = |owner: &str, now: OffsetDateTime| ClaimRequest {
        owner: owner.to_string(),
        now,
        lease_expires_at: lease_expires(now),
        batch_size: 1,
        max_attempts: 5,
    };
    let row = |id: i64| {
        let pool = ctx.pg_pool().clone();
        async move {
            sqlx::query_as::<_, (String, i64, i64, Option<String>, Option<OffsetDateTime>)>(
                "SELECT state, attempt_count, stage_attempt_count, lease_owner, next_attempt_at \
                 FROM publish_records WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let first = OffsetDateTime::now_utc();
    assert_eq!(
        repo.claim_publish_by_ids(&request("d1", first), PublishState::StoredLocal, &[id])
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        !repo
            .release_deferred_retry(
                id,
                "d1",
                PublishState::Rendered,
                "x",
                "x",
                None,
                rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
                first
            )
            .await
            .unwrap()
    );
    let not_before = first + time::Duration::milliseconds(30_500);
    assert!(
        repo.release_deferred_retry(
            id,
            "d1",
            PublishState::StoredLocal,
            "verification incomplete",
            "remote_write_unverified",
            Some(not_before),
            rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
            first,
        )
        .await
        .unwrap()
    );
    let (state, attempts, stage_attempts, lease_owner, wait) = row(id).await;
    assert_eq!(
        (state.as_str(), attempts, stage_attempts, lease_owner),
        ("stored_local", 0, 0, None)
    );
    assert!(wait.is_some());
    assert!(
        repo.claim_local_for_remote_publish(&request(
            "d2",
            not_before - time::Duration::milliseconds(1)
        ))
        .await
        .unwrap()
        .is_empty()
    );
    let again = repo
        .claim_publish_by_ids(&request("d3", not_before), PublishState::StoredLocal, &[id])
        .await
        .unwrap();
    assert_eq!(again.len(), 1);
    // R4-1: the claim projection carries the kind of the last release.
    assert_eq!(
        again[0].last_error_kind.as_deref(),
        Some("remote_write_unverified")
    );
    assert!(
        repo.release_deferred_retry(
            id,
            "d3",
            PublishState::StoredLocal,
            "x",
            "y",
            None,
            rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
            not_before
        )
        .await
        .unwrap()
    );
    assert_eq!(row(id).await.4, None, "None clears the wait");
    let scanned = repo
        .claim_local_for_remote_publish(&request("d4", not_before))
        .await
        .unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].last_error_kind.as_deref(), Some("y"));
}

/// Three `stored_local` records of `ctx`, initialised for `o/r:main`.
async fn pg_destination_records(ctx: &PgTestContext, tag: &str) -> (PublishRecordRepo, Vec<i64>) {
    let (render, policy) = seed_render_and_policy_rules(ctx, tag).await;
    let repo = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let mut ids = Vec::new();
    for n in 0..3 {
        ids.push(
            repo.create_if_new(&new_record(
                &format!("idem-{tag}-{n}"),
                "ai",
                render,
                policy,
            ))
            .await
            .unwrap()
            .unwrap(),
        );
    }
    sqlx::query("UPDATE publish_records SET state = 'stored_local', remote_target = 'o/r:main'")
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    (repo, ids)
}

fn pg_claim(owner: &str, at: OffsetDateTime) -> ClaimRequest {
    ClaimRequest {
        owner: owner.to_string(),
        now: at,
        lease_expires_at: lease_expires(at),
        batch_size: 1,
        max_attempts: 50,
    }
}

const PG_MARK: &str = "remote_write_unverified";

/// `(last_error_kind, unverified_write_path, unverified_write_blob_shas)`.
async fn pg_candidates(
    ctx: &PgTestContext,
    id: i64,
) -> (Option<String>, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT last_error_kind, unverified_write_path, unverified_write_blob_shas \
         FROM publish_records WHERE id = $1",
    )
    .bind(id)
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap()
}

fn pg_some(value: &str) -> Option<String> {
    Some(value.to_string())
}

/// A git-blob-shaped id for test tag `tag` (R7: an authorisation takes 40
/// lowercase hex digits only): the tag's ASCII codes in hex, zero-padded.
fn bid(tag: &str) -> &'static str {
    let mut hex: String = tag.bytes().map(|byte| format!("{byte:02x}")).collect();
    while hex.len() < 40 {
        hex.push('0');
    }
    Box::leak(hex.into_boxed_str())
}

/// The stored candidate set of `tags`, in order.
fn bids(tags: &[&str]) -> String {
    tags.iter()
        .map(|tag| bid(tag))
        .collect::<Vec<_>>()
        .join(",")
}

/// A member sending the blob of test tag `tag` ([`bid`]).
fn pg_member<'a>(
    id: i64,
    category_key: &'a str,
    receipt_target: &'a str,
    path: &'a str,
    tag: &str,
) -> rss_ai_news_storage::WriteAuthorization<'a> {
    rss_ai_news_storage::WriteAuthorization {
        id,
        category_key,
        target_identity: "o/r:main",
        receipt_target,
        path,
        blob_sha: bid(tag),
    }
}

async fn pg_claim_stored(repo: &PublishRecordRepo, id: i64, owner: &str) {
    let claimed = repo
        .claim_publish_by_ids(
            &pg_claim(owner, OffsetDateTime::now_utc()),
            PublishState::StoredLocal,
            &[id],
        )
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1, "{owner}");
}

/// R6 on PostgreSQL: the authorisation checks ownership of every member in
/// one statement (all or nothing), records mark, note and path and appends
/// the blob — deduplicated, at most 8 — keeping the lease and counters;
/// refused requests write nothing.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_authorize_checks_ownership_then_appends_deduplicated_capped_candidates() {
    use rss_ai_news_storage::{AuthorizeOutcome, PENDING_WRITE_NOTE};
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "authorize").await;
    let (me, rendered) = (ids[0], ids[1]);
    sqlx::query("UPDATE publish_records SET state = 'rendered' WHERE id = $1")
        .bind(rendered)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    // Whole seconds: PostgreSQL keeps microseconds and Linux's clock has
    // nanoseconds, so the stored authorisation time is compared to this.
    let at = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    pg_claim_stored(&repo, me, "w1").await;
    repo.claim_publish_by_ids(&pg_claim("w1", at), PublishState::Rendered, &[rendered])
        .await
        .unwrap();
    let (path, receipt) = ("reports/ai.md", "github://o/r/main/reports/ai.md");
    let one = |blob: &'static str| [pg_member(me, "ai", receipt, path, blob)];

    assert_eq!(
        repo.authorize_remote_write("other", &one("a1"), at)
            .await
            .unwrap(),
        AuthorizeOutcome::LeaseLost
    );
    assert_eq!(
        repo.authorize_remote_write(
            "w1",
            &[
                pg_member(me, "ai", receipt, path, "a1"),
                pg_member(rendered, "ai", receipt, "reports/r.md", "a1"),
            ],
            at
        )
        .await
        .unwrap(),
        AuthorizeOutcome::LeaseLost,
        "one member not stored_local: nothing for anyone"
    );
    // Ownership comes first: not `stored_local` is a lost lease even where
    // another category holds the destination.
    let held_receipt = "github://o/r/main/reports/r.md";
    sqlx::query(
        "UPDATE publish_records SET state = 'published_remote', category_key = 'theirs', \
         remote_target = $1 WHERE id = $2",
    )
    .bind(held_receipt)
    .bind(ids[2])
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    assert_eq!(
        repo.authorize_remote_write(
            "w1",
            &[pg_member(
                rendered,
                "ai",
                held_receipt,
                "reports/r.md",
                "a1"
            )],
            at
        )
        .await
        .unwrap(),
        AuthorizeOutcome::LeaseLost,
        "the ownership statement checks the state"
    );
    assert_eq!(pg_candidates(&ctx, me).await, (None, None, None));

    for blob in ["a1", "a2", "a1", "a3", "a4", "a5", "a6", "a7", "a8"] {
        assert_eq!(
            repo.authorize_remote_write("w1", &one(blob), at)
                .await
                .unwrap(),
            AuthorizeOutcome::Authorized,
            "{blob}"
        );
    }
    let full = pg_some(&bids(&["a1", "a2", "a3", "a4", "a5", "a6", "a7", "a8"]));
    assert_eq!(
        pg_candidates(&ctx, me).await,
        (pg_some(PG_MARK), pg_some(path), full.clone())
    );
    assert_eq!(
        repo.authorize_remote_write("w1", &one("a9"), at)
            .await
            .unwrap(),
        AuthorizeOutcome::CandidatesFull { record_id: me }
    );
    assert_eq!(pg_candidates(&ctx, me).await.2, full);
    let row: (Option<String>, Option<String>, i64) = sqlx::query_as(
        "SELECT lease_owner, last_error, stage_attempt_count FROM publish_records WHERE id = $1",
    )
    .bind(me)
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    assert_eq!(row, (pg_some("w1"), pg_some(PENDING_WRITE_NOTE), 1));
    assert!(
        repo.authorize_remote_write(
            "w1",
            &[pg_member(me, "ai", receipt, "reports/elsewhere.md", "b1")],
            at
        )
        .await
        .is_err(),
        "another path while candidates are held"
    );
    let too_many = (0..501)
        .map(|n| pg_member(n, "ai", receipt, path, "a1"))
        .collect::<Vec<_>>();
    assert!(
        repo.authorize_remote_write("w1", &too_many, at)
            .await
            .is_err()
    );
    for (blob, why) in [
        ("a1", "a short blob id"),
        ("6131000000000000000000000000000000000ABC", "upper-case hex"),
    ] {
        let raw = [rss_ai_news_storage::WriteAuthorization {
            blob_sha: blob,
            ..pg_member(me, "ai", receipt, path, "a1")
        }];
        assert!(
            repo.authorize_remote_write("w1", &raw, at).await.is_err(),
            "{why}"
        );
    }
    let authorized_at: Option<OffsetDateTime> = sqlx::query_scalar(
        "SELECT unverified_write_authorized_at FROM publish_records WHERE id = $1",
    )
    .bind(me)
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    assert_eq!(authorized_at, Some(at), "R7 N2: the authorisation time");
    ctx.cleanup().await;
}

/// R5-5 / R5-8 / R6 on PostgreSQL: the same holder answers as SQLite —
/// another category's record published there, or unsettled there for the
/// same target (`stored_local` or failed-unknown, with that path; a marked
/// row without a path holds nothing), ASCII letters folded, non-ASCII
/// exact — from the authorisation and the read-only finder alike; a held
/// member records nothing; a later member sees an earlier member's record.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_authorize_and_destination_holder() {
    use rss_ai_news_storage::AuthorizeOutcome;
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "holder").await;
    let (me, other, third) = (ids[0], ids[1], ids[2]);
    let path = "报告/AI/É.md";
    let receipt = "github://o/r/main/报告/AI/É.md";
    let at = OffsetDateTime::now_utc();
    let mut round = 0;
    for (setup, held, why) in [
        (
            "UPDATE publish_records SET state = 'published_remote', \
             remote_target = 'github://o/r/main/报告/AI/É.md' WHERE id = $1",
            false,
            "same category",
        ),
        (
            "UPDATE publish_records SET state = 'stored_local', category_key = 'theirs', \
             remote_target = 'o/x:main', last_error_kind = 'remote_write_unverified', \
             unverified_write_path = '报告/AI/É.md' WHERE id = $1",
            false,
            "another target's write",
        ),
        (
            "UPDATE publish_records SET remote_target = 'O/R:main', \
             unverified_write_path = NULL WHERE id = $1",
            false,
            "a marked row without a path holds nothing",
        ),
        (
            "UPDATE publish_records SET unverified_write_path = '报告/ai/É.md' WHERE id = $1",
            true,
            "unsettled write, other ASCII case",
        ),
        (
            "UPDATE publish_records SET state = 'failed', remote_target = 'o/r:MAIN' WHERE id = $1",
            true,
            "failed-unknown write, other case",
        ),
        (
            "UPDATE publish_records SET last_error_kind = 'remote_write_absent' WHERE id = $1",
            false,
            "a settled row holds nothing",
        ),
        (
            "UPDATE publish_records SET state = 'published_remote', last_error_kind = NULL, \
             unverified_write_path = NULL, \
             remote_target = 'github://O/R/main/报告/ai/É.md' WHERE id = $1",
            true,
            "published there, other ASCII case",
        ),
        (
            "UPDATE publish_records SET remote_target = 'github://o/r/main/报告/AI/é.md' \
             WHERE id = $1",
            false,
            "non-ASCII letters are not folded",
        ),
    ] {
        sqlx::query(setup)
            .bind(other)
            .execute(ctx.pg_pool())
            .await
            .unwrap();
        round += 1;
        let owner = format!("w{round}");
        sqlx::query(
            "UPDATE publish_records SET lease_owner = $1, lease_expires_at = $2 WHERE id = $3",
        )
        .bind(&owner)
        .bind(lease_expires(at))
        .bind(me)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
        let before = pg_candidates(&ctx, me).await;
        let request = pg_member(me, "ai", receipt, path, "abc");
        assert_eq!(
            repo.find_remote_destination_holder(&request).await.unwrap(),
            held.then_some(other),
            "finder: {why}"
        );
        let expected = if held {
            AuthorizeOutcome::HeldBy {
                record_id: me,
                holder_id: other,
            }
        } else {
            AuthorizeOutcome::Authorized
        };
        assert_eq!(
            repo.authorize_remote_write(&owner, &[request], at)
                .await
                .unwrap(),
            expected,
            "{why}"
        );
        if held {
            assert_eq!(pg_candidates(&ctx, me).await, before, "held: {why}");
        } else {
            assert_eq!(
                pg_candidates(&ctx, me).await,
                (pg_some(PG_MARK), pg_some(path), pg_some(bid("abc"))),
                "{why}"
            );
        }
    }

    // Two categories aimed at one free path in one authorisation.
    sqlx::query("UPDATE publish_records SET category_key = 'bcat' WHERE id = $1")
        .bind(third)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', category_key = 'acat', \
         remote_target = 'o/r:main', last_error_kind = NULL WHERE id = $1",
    )
    .bind(other)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    for id in [other, third] {
        pg_claim_stored(&repo, id, "wb").await;
    }
    let free = "github://o/r/main/free/p.md";
    assert_eq!(
        repo.authorize_remote_write(
            "wb",
            &[
                pg_member(other, "acat", free, "free/p.md", "abc"),
                pg_member(third, "bcat", free, "free/p.md", "abc"),
            ],
            at
        )
        .await
        .unwrap(),
        AuthorizeOutcome::HeldBy {
            record_id: third,
            holder_id: other
        }
    );
    for id in [other, third] {
        assert_eq!(
            pg_candidates(&ctx, id).await,
            (None, None, None),
            "rolled back"
        );
    }
    ctx.cleanup().await;
}

/// R5-7 / R6 on PostgreSQL: two records of different categories race for
/// one free path, both parked behind the destination's advisory lock held by
/// a third session. Once it is released, exactly one is authorised and the
/// other is held by it, its kind and candidate set unchanged.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_concurrent_authorizations_clear_one_writer_per_destination() {
    use rss_ai_news_storage::AuthorizeOutcome;
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "race").await;
    let (first, second) = (ids[0], ids[1]);
    sqlx::query("UPDATE publish_records SET category_key = 'bcat' WHERE id = $1")
        .bind(second)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    sqlx::query("UPDATE publish_records SET last_error_kind = 'github_api_error'")
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    let at = OffsetDateTime::now_utc();
    for (id, owner) in [(first, "wa"), (second, "wb")] {
        repo.claim_publish_by_ids(&pg_claim(owner, at), PublishState::StoredLocal, &[id])
            .await
            .unwrap();
    }
    let receipt = "github://o/r/main/p.md";
    let mut locker = ctx.pg_pool().acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 0))")
        .bind(receipt)
        .execute(&mut *locker)
        .await
        .unwrap();
    let contend = |id: i64, owner: &'static str, category: &'static str| {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.authorize_remote_write(
                owner,
                &[pg_member(id, category, receipt, "p.md", "abc")],
                at,
            )
            .await
            .unwrap()
        })
    };
    let a = contend(first, "wa", "ai");
    let b = contend(second, "wb", "bcat");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!a.is_finished() && !b.is_finished(), "both parked");
    sqlx::query("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
        .bind(receipt)
        .execute(&mut *locker)
        .await
        .unwrap();
    drop(locker);
    let outcomes = [(first, a.await.unwrap()), (second, b.await.unwrap())];
    let winners = outcomes
        .iter()
        .filter(|(_, outcome)| *outcome == AuthorizeOutcome::Authorized)
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    assert_eq!(winners.len(), 1, "{outcomes:?}");
    let winner = winners[0];
    let loser = if winner == first { second } else { first };
    assert!(
        outcomes.contains(&(
            loser,
            AuthorizeOutcome::HeldBy {
                record_id: loser,
                holder_id: winner
            }
        )),
        "{outcomes:?}"
    );
    assert_eq!(
        pg_candidates(&ctx, winner).await,
        (pg_some(PG_MARK), pg_some("p.md"), pg_some(bid("abc")))
    );
    assert_eq!(
        pg_candidates(&ctx, loser).await,
        (pg_some("github_api_error"), None, None),
        "the loser's kind and candidates are unchanged"
    );
    ctx.cleanup().await;
}

/// R6 on PostgreSQL: every release applies its candidate-set update and the
/// final-kind rule (the same answers as SQLite): `Keep` keeps the mark over
/// the caller's kind, `Remove` drops one id, the last one or `Clear` clears
/// path and set and persists the caller's kind; a permanent failure with
/// candidates is failed-unknown; the plain charged release, an advance
/// clear; both claims project path and candidates.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_releases_apply_the_candidate_update_and_the_final_kind_rule() {
    use rss_ai_news_storage::UnverifiedWriteUpdate;
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "releases").await;
    let (id, keep_failed, clear_failed) = (ids[0], ids[1], ids[2]);
    let path = "reports/ai.md";
    let at = OffsetDateTime::now_utc();
    let mut round = 0;
    let mut owner = || {
        round += 1;
        format!("r{round}")
    };
    async fn arm(repo: &PublishRecordRepo, id: i64, owner: &str, blobs: &[&str]) {
        pg_claim_stored(repo, id, owner).await;
        for blob in blobs {
            assert_eq!(
                repo.authorize_remote_write(
                    owner,
                    &[pg_member(
                        id,
                        "ai",
                        "github://o/r/main/reports/ai.md",
                        "reports/ai.md",
                        blob,
                    )],
                    OffsetDateTime::now_utc(),
                )
                .await
                .unwrap(),
                rss_ai_news_storage::AuthorizeOutcome::Authorized
            );
        }
    }
    let defer = |owner: String, update: UnverifiedWriteUpdate<'static>| {
        let repo = repo.clone();
        async move {
            assert!(
                repo.release_deferred_retry(
                    id,
                    &owner,
                    PublishState::StoredLocal,
                    "deferred",
                    "github_rate_limit",
                    None,
                    update,
                    at,
                )
                .await
                .unwrap()
            );
        }
    };

    let w = owner();
    arm(&repo, id, &w, &["b1", "b2"]).await;
    defer(w, UnverifiedWriteUpdate::Keep).await;
    assert_eq!(
        pg_candidates(&ctx, id).await,
        (
            pg_some(PG_MARK),
            pg_some(path),
            pg_some(&bids(&["b1", "b2"]))
        )
    );
    let scanned = repo
        .claim_local_for_remote_publish(&pg_claim("scan", at))
        .await
        .unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(
        scanned[0].unverified_candidates(),
        vec![bid("b1"), bid("b2")]
    );
    assert_eq!(scanned[0].unverified_write_path.as_deref(), Some(path));
    defer("scan".to_string(), UnverifiedWriteUpdate::Remove(bid("b1"))).await;
    assert_eq!(pg_candidates(&ctx, id).await.2, pg_some(bid("b2")));
    let w = owner();
    pg_claim_stored(&repo, id, &w).await;
    defer(w, UnverifiedWriteUpdate::Remove(bid("b2"))).await;
    assert_eq!(
        pg_candidates(&ctx, id).await,
        (pg_some("github_rate_limit"), None, None)
    );
    let w = owner();
    arm(&repo, id, &w, &["c1"]).await;
    defer(w, UnverifiedWriteUpdate::Clear).await;
    assert_eq!(
        pg_candidates(&ctx, id).await,
        (pg_some("github_rate_limit"), None, None)
    );

    let w = owner();
    arm(&repo, id, &w, &["d1", "d2"]).await;
    let charged = repo
        .release_retryable_failure_keeping_mark(
            id,
            &w,
            "charged",
            "github_api_error",
            50,
            None,
            UnverifiedWriteUpdate::Keep,
            at,
        )
        .await
        .unwrap();
    assert!(charged.released && !charged.exhausted);
    assert_eq!(
        pg_candidates(&ctx, id).await,
        (
            pg_some(PG_MARK),
            pg_some(path),
            pg_some(&bids(&["d1", "d2"]))
        )
    );
    let w = owner();
    pg_claim_stored(&repo, id, &w).await;
    repo.release_retryable_failure(id, &w, "plain", "github_api_error", 50, at)
        .await
        .unwrap();
    assert_eq!(
        pg_candidates(&ctx, id).await,
        (pg_some("github_api_error"), None, None)
    );

    let w = owner();
    arm(&repo, id, &w, &["e1"]).await;
    let advanced = repo
        .release_terminal_advance_with_articles(
            id,
            &w,
            PublishState::StoredLocal,
            PublishState::PublishedRemote,
            PublishTimestampField::RemotePublishedAt,
            Vec::new(),
            PublishAdvanceExtras::default(),
            at,
        )
        .await
        .unwrap();
    assert_eq!(advanced.status, TerminalAdvanceStatus::Advanced);
    assert_eq!(pg_candidates(&ctx, id).await, (None, None, None));

    for (record, update, expected) in [
        (
            keep_failed,
            UnverifiedWriteUpdate::Keep,
            (pg_some(PG_MARK), pg_some(path), pg_some(bid("g1"))),
        ),
        (
            clear_failed,
            UnverifiedWriteUpdate::Clear,
            (pg_some("github_auth_failed"), None, None),
        ),
    ] {
        arm(&repo, record, "p1", &["g1"]).await;
        assert!(
            repo.release_permanent_failure(
                record,
                "p1",
                "refused",
                "github_auth_failed",
                update,
                at
            )
            .await
            .unwrap()
        );
        let state: String = sqlx::query_scalar("SELECT state FROM publish_records WHERE id = $1")
            .bind(record)
            .fetch_one(ctx.pg_pool())
            .await
            .unwrap();
        assert_eq!(state, "failed");
        assert_eq!(pg_candidates(&ctx, record).await, expected);
        // A failed-unknown record holds the path against every other
        // record (R8 P1): settle it before the next one is armed there.
        sqlx::query(
            "UPDATE publish_records SET last_error_kind = 'remote_write_absent', \
             unverified_write_path = NULL, unverified_write_blob_shas = NULL \
             WHERE id = $1 AND last_error_kind = 'remote_write_unverified'",
        )
        .bind(record)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    }

    // The exhaustion sweep keeps the set and with it the mark.
    let swept = ids[0];
    sqlx::query("UPDATE publish_records SET state = 'stored_local' WHERE id = $1")
        .bind(swept)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    arm(&repo, swept, "s1", &["h1"]).await;
    sqlx::query(
        "UPDATE publish_records SET last_error_kind = NULL, stage_attempt_count = 9, \
         lease_expires_at = $1 WHERE id = $2",
    )
    .bind(at - time::Duration::seconds(1))
    .bind(swept)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    assert_eq!(repo.terminalize_exhausted(5, at).await.unwrap(), 1);
    let state: String = sqlx::query_scalar("SELECT state FROM publish_records WHERE id = $1")
        .bind(swept)
        .fetch_one(ctx.pg_pool())
        .await
        .unwrap();
    assert_eq!(state, "failed");
    assert_eq!(
        pg_candidates(&ctx, swept).await,
        (pg_some(PG_MARK), pg_some(path), pg_some(bid("h1")))
    );
    ctx.cleanup().await;
}

/// B1 storage on PostgreSQL: the settle candidates, `settle_found` (receipt,
/// mark / path / set cleared, the snapshot's articles still
/// `ready_for_publish` promoted, an article published elsewhere skipped),
/// `settle_absent` and the touch, each guarded by `failed` + mark.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_settle_found_and_absent_are_guarded_by_failed_unknown() {
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "settle").await;
    let (found, absent, plain) = (ids[0], ids[1], ids[2]);
    let ready = seed_article(
        &ctx,
        "hash-settle-ready",
        "uid-settle-ready",
        "ready_for_publish",
    )
    .await;
    let taken = seed_article(
        &ctx,
        "hash-settle-taken",
        "uid-settle-taken",
        "ready_for_publish",
    )
    .await;
    let released = seed_article(
        &ctx,
        "hash-settle-rel",
        "uid-settle-rel",
        "ready_for_publish",
    )
    .await;
    pg_insert_item(&ctx, found, 1, ready).await;
    pg_insert_item(&ctx, found, 2, taken).await;
    pg_insert_item(&ctx, absent, 1, released).await;
    // Whole seconds: compared below with the `updated_at` PostgreSQL stored.
    let taken_at =
        OffsetDateTime::now_utc().replace_nanosecond(0).unwrap() - time::Duration::hours(1);
    sqlx::query("UPDATE articles SET state = 'published', updated_at = $1 WHERE id = $2")
        .bind(taken_at)
        .bind(taken)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    for (id, kind, updated) in [
        (found, PG_MARK, 2),
        (absent, PG_MARK, 1),
        (plain, "github_api_error", 0),
    ] {
        sqlx::query(
            "UPDATE publish_records SET state = 'failed', last_error_kind = $1, \
             unverified_write_path = 'p.md', unverified_write_blob_shas = 'a1', \
             updated_at = $2 WHERE id = $3",
        )
        .bind(kind)
        .bind(OffsetDateTime::from_unix_timestamp(1_700_000_000 + updated).unwrap())
        .bind(id)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    }
    let scope = |target: &'static str, since_hours: i64| rss_ai_news_storage::SettleScope {
        category_key: "ai",
        target_identity: target,
        window_since: OffsetDateTime::now_utc() - time::Duration::hours(since_hours),
        window_until: OffsetDateTime::now_utc(),
        now: OffsetDateTime::now_utc(),
    };
    let list = |target: &'static str, limit: u32| {
        let repo = repo.clone();
        async move {
            repo.list_settle_candidates(&scope(target, 48), limit)
                .await
                .unwrap()
                .into_iter()
                .map(|candidate| candidate.id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(list("o/r:main", 10).await, vec![absent, found]);
    assert_eq!(list("o/r:main", 1).await, vec![absent]);
    assert_eq!(list("O/R:main", 10).await, Vec::<i64>::new());
    let old_window = rss_ai_news_storage::SettleScope {
        window_until: OffsetDateTime::now_utc() - time::Duration::hours(47),
        ..scope("o/r:main", 48)
    };
    assert_eq!(
        repo.list_settle_candidates(&old_window, 10)
            .await
            .unwrap()
            .len(),
        0,
        "R7 N4: no snapshot article in that window"
    );
    // Another configured identity cannot settle them: both are listed as
    // skipped for it (lowest id first), none for their own identity.
    let skipped = |target: &'static str| {
        let repo = repo.clone();
        async move {
            repo.list_settle_skipped(&scope(target, 48), 10)
                .await
                .unwrap()
                .into_iter()
                .map(|candidate| candidate.id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(skipped("o/r:main").await, Vec::<i64>::new());
    assert_eq!(skipped("other/repo:main").await, vec![found, absent]);
    let at = OffsetDateTime::now_utc();
    // S-b: a touch with a wait hides the record until the wait is over.
    assert!(
        repo.touch_settle_attempt(absent, at, Some(at + time::Duration::hours(1)))
            .await
            .unwrap()
    );
    assert_eq!(list("o/r:main", 10).await, vec![found]);
    let later = rss_ai_news_storage::SettleScope {
        now: at + time::Duration::hours(2),
        ..scope("o/r:main", 48)
    };
    assert_eq!(
        repo.list_settle_candidates(&later, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|candidate| candidate.id)
            .collect::<Vec<_>>(),
        vec![found, absent]
    );
    // R8 P9: a plain touch keeps a wait (monotonic), a shorter reset too.
    assert!(repo.touch_settle_attempt(absent, at, None).await.unwrap());
    assert_eq!(list("o/r:main", 10).await, vec![found], "the wait is kept");
    assert!(
        repo.touch_settle_attempt(absent, at, Some(at + time::Duration::minutes(1)))
            .await
            .unwrap()
    );
    let shorter = rss_ai_news_storage::SettleScope {
        now: at + time::Duration::minutes(30),
        ..scope("o/r:main", 48)
    };
    assert_eq!(
        repo.list_settle_candidates(&shorter, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|candidate| candidate.id)
            .collect::<Vec<_>>(),
        vec![found],
        "an earlier reset does not move the wait forward"
    );
    sqlx::query("UPDATE publish_records SET next_attempt_at = NULL WHERE id = $1")
        .bind(absent)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    assert_eq!(
        list("o/r:main", 10).await,
        vec![found, absent],
        "the touches moved it back"
    );
    // R7 L2: a legacy row (no recorded path) is listed apart.
    sqlx::query(
        "UPDATE publish_records SET unverified_write_path = NULL, \
         unverified_write_blob_shas = NULL WHERE id = $1",
    )
    .bind(found)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    assert_eq!(list("o/r:main", 10).await, vec![absent]);
    assert_eq!(
        repo.list_settle_legacy(&scope("o/r:main", 48), 0, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|candidate| candidate.id)
            .collect::<Vec<_>>(),
        vec![found]
    );
    assert_eq!(
        repo.list_settle_legacy(&scope("o/r:main", 48), found, 10)
            .await
            .unwrap()
            .len(),
        0,
        "R8 P10: the next page"
    );
    assert_eq!(
        repo.count_settle_legacy(&scope("o/r:main", 48), 0)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        repo.count_settle_legacy(&scope("o/r:main", 48), found)
            .await
            .unwrap(),
        0
    );
    let audit = repo.list_failed_unknown(Some("ai"), at).await.unwrap();
    assert_eq!(
        audit
            .iter()
            .map(|record| (record.id, record.is_legacy()))
            .collect::<Vec<_>>(),
        vec![(found, true), (absent, false)]
    );

    let receipt = PublishAdvanceExtras {
        local_path: None,
        remote_target: Some("github://o/r/main/p.md".to_string()),
        commit_sha: Some("c0ffee".to_string()),
    };
    assert!(
        !repo.settle_found(found, "ml", &receipt, at).await.unwrap(),
        "R8 P6: another category's settle writes nothing"
    );
    assert!(repo.settle_found(found, "ai", &receipt, at).await.unwrap());
    let record = repo.find_by_id(found).await.unwrap().unwrap();
    assert_eq!(record.state, "published_remote");
    assert_eq!(
        record.remote_target.as_deref(),
        Some("github://o/r/main/p.md")
    );
    assert_eq!(record.commit_sha.as_deref(), Some("c0ffee"));
    assert!(record.remote_published_at.is_some());
    assert_eq!(pg_candidates(&ctx, found).await, (None, None, None));
    let article = |id: i64| {
        let pool = ctx.pg_pool().clone();
        async move {
            sqlx::query_as::<_, (String, OffsetDateTime)>(
                "SELECT state, updated_at FROM articles WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(article(ready).await.0, "published");
    assert_eq!(article(taken).await, ("published".to_string(), taken_at));
    assert!(!repo.settle_found(found, "ai", &receipt, at).await.unwrap());

    assert!(
        !repo.settle_absent(absent, Some("ml"), at).await.unwrap(),
        "R8 P6: refused for another category"
    );
    assert!(repo.settle_absent(absent, Some("ai"), at).await.unwrap());
    assert_eq!(
        pg_candidates(&ctx, absent).await,
        (pg_some("remote_write_absent"), None, None)
    );
    assert_eq!(article(released).await.0, "ready_for_publish");
    assert!(!repo.settle_found(absent, "ai", &receipt, at).await.unwrap());
    assert!(!repo.touch_settle_attempt(absent, at, None).await.unwrap());
    for settled in [
        repo.settle_found(plain, "ai", &receipt, at).await.unwrap(),
        repo.settle_absent(plain, None, at).await.unwrap(),
        repo.touch_settle_attempt(plain, at, None).await.unwrap(),
    ] {
        assert!(!settled, "a plain failure is not failed-unknown");
    }

    // R8 P4: a marked stored_local record with a live lease is not an
    // unsettled write; once the lease expired it is found, or an operator
    // rules it absent (terminal).
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', last_error_kind = $1, \
         unverified_write_path = 'p.md', unverified_write_blob_shas = 'a1', \
         lease_owner = 'w', lease_expires_at = $2 WHERE id = $3",
    )
    .bind(PG_MARK)
    .bind(at + time::Duration::minutes(5))
    .bind(plain)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    assert!(!repo.settle_found(plain, "ai", &receipt, at).await.unwrap());
    assert!(!repo.settle_absent(plain, None, at).await.unwrap());
    assert!(!repo.touch_settle_attempt(plain, at, None).await.unwrap());
    assert!(
        !repo
            .list_failed_unknown(None, at)
            .await
            .unwrap()
            .iter()
            .any(|record| record.id == plain)
    );
    let expired = at + time::Duration::minutes(10);
    assert!(
        repo.list_failed_unknown(None, expired)
            .await
            .unwrap()
            .iter()
            .any(|record| record.id == plain && record.is_stored_local())
    );
    assert!(repo.settle_absent(plain, None, expired).await.unwrap());
    let record = repo.find_by_id(plain).await.unwrap().unwrap();
    assert_eq!(
        (
            record.state.as_str(),
            record.last_error_kind.as_deref(),
            record.lease_owner
        ),
        ("failed", Some("remote_write_absent"), None)
    );
    ctx.cleanup().await;
}

/// B2 (ADR 0012) on PostgreSQL under READ COMMITTED: a freeze locks its
/// articles before the ownership re-check, so it waits for a concurrent
/// freeze of the same article and then sees that snapshot's committed items
/// instead of both freezes passing the check.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_concurrent_freeze_of_the_same_article_serialises_on_the_article_lock() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "ownership").await;
    let records = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let rival = records
        .create_if_new(&new_record("idem-own-rival", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    let ours = records
        .create_if_new(&new_record("idem-own-ours", "ml", render, policy))
        .await
        .unwrap()
        .unwrap();
    let now = OffsetDateTime::now_utc();
    records
        .claim_publish_by_ids(
            &ClaimRequest {
                owner: "frz-ours".to_string(),
                now,
                lease_expires_at: lease_expires(now),
                batch_size: 1,
                max_attempts: 5,
            },
            PublishState::Pending,
            &[ours],
        )
        .await
        .unwrap();
    let article = seed_article(&ctx, "hash-own", "uid-own", "ready_for_publish").await;

    // The rival freeze holds the article lock and has written its items.
    let mut rival_tx = ctx.pg_pool().begin().await.unwrap();
    sqlx::query("SELECT id FROM articles WHERE id = $1 FOR UPDATE")
        .bind(article)
        .execute(&mut *rival_tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO publish_items (publish_record_id, position, article_id, frozen_title, \
         frozen_summary, frozen_tags_json, frozen_canonical_link, frozen_source_display_name) \
         VALUES ($1, 1, $2, 't', 's', '[]', 'https://example.com', 'src')",
    )
    .bind(rival)
    .bind(article)
    .execute(&mut *rival_tx)
    .await
    .unwrap();
    sqlx::query("UPDATE publish_records SET state = 'snapshot_frozen' WHERE id = $1")
        .bind(rival)
        .execute(&mut *rival_tx)
        .await
        .unwrap();

    let items = PublishItemRepo::new_with_storage(ctx.storage_pool().clone());
    let ours_freeze = tokio::spawn(async move {
        items
            .freeze_snapshot(
                ours,
                "frz-ours",
                vec![FreezeSnapshotItem {
                    position: 1,
                    article_id: article,
                    article_ai_result_id: None,
                    frozen_title: "t".to_string(),
                    frozen_summary: "s".to_string(),
                    frozen_tags_json: "[]".to_string(),
                    frozen_score: None,
                    frozen_canonical_link: "https://example.com".to_string(),
                    frozen_source_display_name: "src".to_string(),
                }],
                Vec::new(),
                OffsetDateTime::now_utc(),
            )
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !ours_freeze.is_finished(),
        "our freeze must wait for the rival's article lock"
    );
    rival_tx.commit().await.unwrap();

    let outcome = ours_freeze.await.unwrap().unwrap();

    assert_eq!(
        outcome.status,
        FreezeSnapshotStatus::ArticleOwnershipConflict {
            article_id: article,
            owner_record_id: rival,
        }
    );
    let (state, owned): (String, i64) = sqlx::query_as(
        "SELECT state, (SELECT COUNT(*) FROM publish_items WHERE publish_record_id = $1) \
         FROM publish_records WHERE id = $1",
    )
    .bind(ours)
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    assert_eq!((state.as_str(), owned), ("pending", 0));
}

/// R1-P-S4: the freeze's ownership re-check relies on READ COMMITTED (the
/// statement after the article lock sees the winner's committed items). A
/// session whose default is REPEATABLE READ would keep the snapshot taken
/// before the wait and let both freezes commit, so the freeze sets its own
/// isolation level.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_freeze_ownership_holds_when_the_session_defaults_to_repeatable_read() {
    use sqlx::Executor;
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "own-rr").await;
    let records = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let rival = records
        .create_if_new(&new_record("idem-rr-rival", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    let ours = records
        .create_if_new(&new_record("idem-rr-ours", "ml", render, policy))
        .await
        .unwrap()
        .unwrap();
    let now = OffsetDateTime::now_utc();
    records
        .claim_publish_by_ids(
            &ClaimRequest {
                owner: "frz-rr".to_string(),
                now,
                lease_expires_at: lease_expires(now),
                batch_size: 1,
                max_attempts: 5,
            },
            PublishState::Pending,
            &[ours],
        )
        .await
        .unwrap();
    let article = seed_article(&ctx, "hash-rr", "uid-rr", "ready_for_publish").await;

    let repeatable_read = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .after_connect(|connection, _| {
            Box::pin(async move {
                connection
                    .execute(
                        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ",
                    )
                    .await
                    .map(|_| ())
            })
        })
        .connect_with((*ctx.pg_pool().connect_options()).clone())
        .await
        .unwrap();
    let default_level: String = sqlx::query_scalar("SHOW default_transaction_isolation")
        .fetch_one(&repeatable_read)
        .await
        .unwrap();
    assert_eq!(default_level, "repeatable read");

    let mut rival_tx = ctx.pg_pool().begin().await.unwrap();
    sqlx::query("SELECT id FROM articles WHERE id = $1 FOR UPDATE")
        .bind(article)
        .execute(&mut *rival_tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO publish_items (publish_record_id, position, article_id, frozen_title, \
         frozen_summary, frozen_tags_json, frozen_canonical_link, frozen_source_display_name) \
         VALUES ($1, 1, $2, 't', 's', '[]', 'https://example.com', 'src')",
    )
    .bind(rival)
    .bind(article)
    .execute(&mut *rival_tx)
    .await
    .unwrap();
    sqlx::query("UPDATE publish_records SET state = 'snapshot_frozen' WHERE id = $1")
        .bind(rival)
        .execute(&mut *rival_tx)
        .await
        .unwrap();

    let items = PublishItemRepo::new_with_storage(rss_ai_news_storage::StoragePool::Postgres(
        repeatable_read,
    ));
    let ours_freeze = tokio::spawn(async move {
        items
            .freeze_snapshot(
                ours,
                "frz-rr",
                vec![FreezeSnapshotItem {
                    position: 1,
                    article_id: article,
                    article_ai_result_id: None,
                    frozen_title: "t".to_string(),
                    frozen_summary: "s".to_string(),
                    frozen_tags_json: "[]".to_string(),
                    frozen_score: None,
                    frozen_canonical_link: "https://example.com".to_string(),
                    frozen_source_display_name: "src".to_string(),
                }],
                Vec::new(),
                OffsetDateTime::now_utc(),
            )
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !ours_freeze.is_finished(),
        "our freeze must be waiting for the rival's article lock"
    );
    rival_tx.commit().await.unwrap();

    let outcome = ours_freeze.await.unwrap().unwrap();

    assert_eq!(
        outcome.status,
        FreezeSnapshotStatus::ArticleOwnershipConflict {
            article_id: article,
            owner_record_id: rival,
        }
    );
    let owners: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM publish_items WHERE article_id = $1")
            .bind(article)
            .fetch_one(ctx.pg_pool())
            .await
            .unwrap();
    assert_eq!(owners, 1, "exactly one snapshot owns the article");
}

/// B2 selection on PostgreSQL: an article in a non-failed snapshot is not a
/// candidate (AI-off SQL is dialect-specific).
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_ai_off_selection_excludes_article_owned_by_active_snapshot() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "own-select").await;
    let records = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let owner_record = records
        .create_if_new(&new_record("idem-own-select", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    let article = seed_article(&ctx, "hash-own-sel", "uid-own-sel", "ready_for_publish").await;
    sqlx::query(
        "INSERT INTO publish_items (publish_record_id, position, article_id, frozen_title, \
         frozen_summary, frozen_tags_json, frozen_canonical_link, frozen_source_display_name) \
         VALUES ($1, 1, $2, 't', 's', '[]', 'https://example.com', 'src')",
    )
    .bind(owner_record)
    .bind(article)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    let items = PublishItemRepo::new_with_storage(ctx.storage_pool().clone());
    let now = OffsetDateTime::now_utc();
    let select = || {
        items.select_ai_off_passthrough_candidates(
            "ai",
            now - time::Duration::days(1),
            now + time::Duration::days(1),
            NonZeroU32::new(10).unwrap(),
        )
    };
    // R6: a failed-unknown owner (failed, marked) keeps the article; one the
    // settle released does not.
    for (state, kind, expected) in [
        ("stored_local", None, 0),
        ("failed", None, 1),
        ("failed", Some("remote_write_unverified"), 0),
        ("failed", Some("remote_write_absent"), 1),
    ] {
        sqlx::query("UPDATE publish_records SET state = $1, last_error_kind = $2 WHERE id = $3")
            .bind(state)
            .bind(kind)
            .bind(owner_record)
            .execute(ctx.pg_pool())
            .await
            .unwrap();
        assert_eq!(
            select().await.unwrap().len(),
            expected,
            "owner {state} {kind:?}"
        );
    }
}

async fn pg_insert_item(ctx: &PgTestContext, record: i64, position: i64, article: i64) {
    sqlx::query(
        "INSERT INTO publish_items (publish_record_id, position, article_id, frozen_title, \
         frozen_summary, frozen_tags_json, frozen_canonical_link, frozen_source_display_name) \
         VALUES ($1, $2, $3, 't', 's', '[]', 'https://example.com', 'src')",
    )
    .bind(record)
    .bind(position)
    .bind(article)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
}

/// R3F-P-B1 on PostgreSQL: three holders of one article, the highest id
/// published. Both stopped records name the published one as the winner;
/// once it fails, the lowest id wins and the other names it.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_three_owners_all_name_the_same_top_ranked_winner() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "own-three").await;
    let records = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let mut ids = Vec::new();
    for (key, category) in [
        ("idem-three-a", "ai"),
        ("idem-three-b", "ml"),
        ("idem-three-c", "math"),
    ] {
        ids.push(
            records
                .create_if_new(&new_record(key, category, render, policy))
                .await
                .unwrap()
                .unwrap(),
        );
    }
    let (first, second, published) = (ids[0], ids[1], ids[2]);
    let shared = seed_article(&ctx, "hash-three", "uid-three", "ready_for_publish").await;
    for id in [first, second, published] {
        pg_insert_item(&ctx, id, 1, shared).await;
    }
    let set_state = |id: i64, state: &'static str| {
        let pool = ctx.pg_pool().clone();
        async move {
            sqlx::query("UPDATE publish_records SET state = $1 WHERE id = $2")
                .bind(state)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    set_state(first, "stored_local").await;
    set_state(second, "stored_local").await;
    set_state(published, "published_remote").await;
    let items = PublishItemRepo::new_with_storage(ctx.storage_pool().clone());
    let winner = |id: i64| {
        let items = &items;
        async move {
            items
                .find_snapshot_ownership_conflict(id)
                .await
                .unwrap()
                .map(|conflict| conflict.owner_record_id)
        }
    };

    assert_eq!(winner(first).await, Some(published));
    assert_eq!(winner(second).await, Some(published));

    set_state(published, "failed").await;
    assert_eq!(winner(first).await, None);
    assert_eq!(winner(second).await, Some(first));
}

/// P-B1 on PostgreSQL: of two (legacy) snapshots sharing an article the
/// lower id keeps it unless the other is already published; a failed owner
/// keeps nothing. The release refunds the claim and keeps the stage.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_snapshot_ownership_conflict_prefers_published_then_lowest_id() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "own-guard").await;
    let records = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let lower = records
        .create_if_new(&new_record("idem-guard-lower", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    let higher = records
        .create_if_new(&new_record("idem-guard-higher", "ml", render, policy))
        .await
        .unwrap()
        .unwrap();
    let shared = seed_article(&ctx, "hash-guard", "uid-guard", "ready_for_publish").await;
    pg_insert_item(&ctx, lower, 1, shared).await;
    pg_insert_item(&ctx, higher, 1, shared).await;
    let set_state = |id: i64, state: &'static str| {
        let pool = ctx.pg_pool().clone();
        async move {
            sqlx::query("UPDATE publish_records SET state = $1 WHERE id = $2")
                .bind(state)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    set_state(lower, "stored_local").await;
    set_state(higher, "stored_local").await;
    let items = PublishItemRepo::new_with_storage(ctx.storage_pool().clone());

    assert_eq!(
        items.find_snapshot_ownership_conflict(lower).await.unwrap(),
        None
    );
    let conflict = items
        .find_snapshot_ownership_conflict(higher)
        .await
        .unwrap()
        .expect("the higher record loses");
    assert_eq!(
        (conflict.article_id, conflict.owner_record_id),
        (shared, lower)
    );

    set_state(higher, "published_remote").await;
    let conflict = items
        .find_snapshot_ownership_conflict(lower)
        .await
        .unwrap()
        .expect("a published owner wins regardless of id");
    assert_eq!(conflict.owner_record_id, higher);

    set_state(higher, "failed").await;
    assert_eq!(
        items.find_snapshot_ownership_conflict(lower).await.unwrap(),
        None
    );
    // R7 L4: a failed-unknown holder wins over a lower unpublished id (a
    // snapshot frozen before the upgrade waits for the settle); once ruled
    // absent it holds nothing again.
    for (kind, expected) in [
        ("remote_write_unverified", Some(higher)),
        ("remote_write_absent", None),
    ] {
        sqlx::query("UPDATE publish_records SET last_error_kind = $1 WHERE id = $2")
            .bind(kind)
            .bind(higher)
            .execute(ctx.pg_pool())
            .await
            .unwrap();
        assert_eq!(
            items
                .find_snapshot_ownership_conflict(lower)
                .await
                .unwrap()
                .map(|conflict| conflict.owner_record_id),
            expected,
            "{kind}"
        );
    }

    let now = OffsetDateTime::now_utc();
    let claimed = records
        .claim_publish_by_ids(
            &ClaimRequest {
                owner: "guard-owner".to_string(),
                now,
                lease_expires_at: lease_expires(now),
                batch_size: 1,
                max_attempts: 5,
            },
            PublishState::StoredLocal,
            &[lower],
        )
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert!(
        records
            .release_ownership_conflict(
                lower,
                "guard-owner",
                PublishState::StoredLocal,
                "shared",
                "article_owned_by_active_snapshot",
                now,
            )
            .await
            .unwrap()
    );
    let row: (String, i64, i64, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT state, attempt_count, stage_attempt_count, lease_owner, last_error_kind \
         FROM publish_records WHERE id = $1",
    )
    .bind(lower)
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "stored_local".to_string(),
            0,
            0,
            None,
            Some("article_owned_by_active_snapshot".to_string())
        )
    );
}

/// B2 / R8 D2 (PG): the local store commit under the local-path advisory
/// lock — held by another category's record of that exact path in any
/// state, otherwise the record advances with the path and the pending
/// rename and a terminal local publish promotes its articles; a lost lease
/// or an article no longer ready rolls back. The pending rename is listed
/// (superseded once a later store records the path) until cleared.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_local_store_commit_checks_other_categories_then_advances() {
    use rss_ai_news_storage::{LocalPathHolder, LocalStoreCommit, LocalStoreOutcome};
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "lp").await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "lp-me").await;
    let path = "/out/01/02.md";
    for (id, category, state, local_path) in [
        (ids[0], "ai", "published_local", Some(path)),
        (ids[1], "math", "failed", Some(path)),
        (ids[2], "news", "stored_local", None),
    ] {
        sqlx::query(
            "UPDATE publish_records SET category_key = $1, state = $2, local_path = $3 \
             WHERE id = $4",
        )
        .bind(category)
        .bind(state)
        .bind(local_path)
        .bind(id)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    }
    // A `rendered` record of `category`, leased to `owner`.
    let mut seq = 0;
    let mut rendered = |category: &'static str, owner: &'static str| {
        seq += 1;
        let (repo, pool, key) = (
            repo.clone(),
            ctx.pg_pool().clone(),
            format!("idem-lp-me-{seq}"),
        );
        async move {
            let id = repo
                .create_if_new(&new_record(&key, category, render, policy))
                .await
                .unwrap()
                .unwrap();
            sqlx::query(
                "UPDATE publish_records SET state = 'rendered', lease_owner = $1, \
                 lease_expires_at = now() + interval '5 minutes' WHERE id = $2",
            )
            .bind(owner)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };
    let held = |id: i64, category: &str| {
        LocalStoreOutcome::HeldBy(LocalPathHolder {
            id,
            category_key: category.to_string(),
        })
    };
    let row = |id: i64| {
        let pool = ctx.pg_pool().clone();
        async move {
            sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
                "SELECT state, local_path, local_pending_rename FROM publish_records WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let commit = |id: i64,
                  owner: &'static str,
                  category: &'static str,
                  local_path: &'static str,
                  promote: Vec<i64>| LocalStoreCommit {
        id,
        owner,
        category_key: category,
        local_path,
        pending_rename: Some("/out/.tmp-pg"),
        to: PublishState::PublishedLocal,
        promote_article_ids: promote,
        extras: PublishAdvanceExtras::default(),
        now: OffsetDateTime::now_utc(),
    };
    for (category, expected, why) in [
        ("news", held(ids[0], "ai"), "lowest id of the others"),
        ("ai", held(ids[1], "math"), "own category skipped"),
        ("math", held(ids[0], "ai"), "any state holds"),
    ] {
        let me = rendered(category, "lp-w").await;
        assert_eq!(
            repo.commit_local_store(&commit(me, "lp-w", category, path, Vec::new()))
                .await
                .unwrap(),
            expected,
            "{why}"
        );
        assert_eq!(row(me).await, ("rendered".to_string(), None, None), "{why}");
    }
    let article = seed_article(&ctx, "hash-lp", "uid-lp", "ready_for_publish").await;
    let me = rendered("news", "lp-n").await;
    assert_eq!(
        repo.commit_local_store(&commit(
            me,
            "lp-n",
            "news",
            "/out/./01/02.md",
            vec![article]
        ))
        .await
        .unwrap(),
        LocalStoreOutcome::Committed,
        "compared as stored"
    );
    assert_eq!(
        row(me).await,
        (
            "published_local".to_string(),
            Some("/out/./01/02.md".to_string()),
            Some("/out/.tmp-pg".to_string())
        )
    );
    let state: String = sqlx::query_scalar("SELECT state FROM articles WHERE id = $1")
        .bind(article)
        .fetch_one(ctx.pg_pool())
        .await
        .unwrap();
    assert_eq!(state, "published");
    let lost = rendered("ml", "lp-l").await;
    assert_eq!(
        repo.commit_local_store(&commit(
            lost,
            "someone-else",
            "ml",
            "/out/lost.md",
            Vec::new()
        ))
        .await
        .unwrap(),
        LocalStoreOutcome::PublishRecordConflict
    );
    let late = rendered("ml", "lp-t").await;
    assert_eq!(
        repo.commit_local_store(&commit(late, "lp-t", "ml", "/out/late.md", vec![article]))
            .await
            .unwrap(),
        LocalStoreOutcome::ArticleStateConflict {
            article_id: article
        }
    );
    assert_eq!(row(late).await, ("rendered".to_string(), None, None));

    // Pending renames: listed until cleared; superseded by a later store.
    let pending = repo
        .list_pending_renames(OffsetDateTime::now_utc() + time::Duration::seconds(1), 10)
        .await
        .unwrap();
    assert_eq!(
        pending
            .iter()
            .map(|rename| (rename.id, rename.superseded))
            .collect::<Vec<_>>(),
        vec![(me, false)]
    );
    let newer = rendered("news", "lp-x").await;
    assert_eq!(
        repo.commit_local_store(&LocalStoreCommit {
            pending_rename: None,
            ..commit(newer, "lp-x", "news", "/out/./01/02.md", Vec::new())
        })
        .await
        .unwrap(),
        LocalStoreOutcome::Committed
    );
    let pending = repo
        .list_pending_renames(OffsetDateTime::now_utc() + time::Duration::seconds(1), 10)
        .await
        .unwrap();
    assert_eq!(
        pending
            .iter()
            .map(|rename| (rename.id, rename.superseded))
            .collect::<Vec<_>>(),
        vec![(me, true)]
    );
    assert!(repo.clear_pending_rename(me, "/out/.tmp-pg").await.unwrap());
    assert!(
        repo.list_pending_renames(OffsetDateTime::now_utc() + time::Duration::seconds(1), 10)
            .await
            .unwrap()
            .is_empty()
    );
    ctx.cleanup().await;
}

/// R7 N1 / L4 on PostgreSQL: the freeze re-check after the article lock
/// counts a failed-unknown owner — the reviewer's interleaving where the
/// owner became failed-unknown after this record selected the article — and
/// once the owner is ruled absent the article freezes.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_freeze_refuses_an_article_of_a_failed_unknown_owner() {
    let ctx = make_pg_test_pool().await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "fu-freeze").await;
    let records = PublishRecordRepo::new_with_storage(ctx.storage_pool().clone());
    let owner = records
        .create_if_new(&new_record("idem-fu-owner", "ai", render, policy))
        .await
        .unwrap()
        .unwrap();
    let ours = records
        .create_if_new(&new_record("idem-fu-ours", "ml", render, policy))
        .await
        .unwrap()
        .unwrap();
    let article = seed_article(&ctx, "hash-fu", "uid-fu", "ready_for_publish").await;
    pg_insert_item(&ctx, owner, 1, article).await;
    sqlx::query(
        "UPDATE publish_records SET state = 'failed', \
         last_error_kind = 'remote_write_unverified' WHERE id = $1",
    )
    .bind(owner)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    let claim = |id: i64, who: &'static str| {
        let records = records.clone();
        async move {
            let now = OffsetDateTime::now_utc();
            let claimed = records
                .claim_publish_by_ids(
                    &ClaimRequest {
                        owner: who.to_string(),
                        now,
                        lease_expires_at: lease_expires(now),
                        batch_size: 1,
                        max_attempts: 5,
                    },
                    PublishState::Pending,
                    &[id],
                )
                .await
                .unwrap();
            assert_eq!(claimed.len(), 1);
        }
    };
    let item = || FreezeSnapshotItem {
        position: 1,
        article_id: article,
        article_ai_result_id: None,
        frozen_title: "t".to_string(),
        frozen_summary: "s".to_string(),
        frozen_tags_json: "[]".to_string(),
        frozen_score: None,
        frozen_canonical_link: "https://example.com".to_string(),
        frozen_source_display_name: "src".to_string(),
    };
    let items = PublishItemRepo::new_with_storage(ctx.storage_pool().clone());
    claim(ours, "fu-ours").await;
    let refused = items
        .freeze_snapshot(
            ours,
            "fu-ours",
            vec![item()],
            Vec::new(),
            OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
    assert_eq!(
        refused.status,
        FreezeSnapshotStatus::ArticleOwnershipConflict {
            article_id: article,
            owner_record_id: owner,
        }
    );

    assert!(
        records
            .settle_absent(owner, None, OffsetDateTime::now_utc())
            .await
            .unwrap()
    );
    let later = records
        .create_if_new(&new_record("idem-fu-later", "ml", render, policy))
        .await
        .unwrap()
        .unwrap();
    claim(later, "fu-later").await;
    let frozen = items
        .freeze_snapshot(
            later,
            "fu-later",
            vec![item()],
            Vec::new(),
            OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
    assert_eq!(frozen.status, FreezeSnapshotStatus::Frozen);
    ctx.cleanup().await;
}

/// R7 L3 / review #5 on PostgreSQL: the operator's confirmation takes the
/// destination lock, refuses while another category holds the destination
/// and settles once none does.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_operator_confirmation_rechecks_the_destination_holder() {
    use rss_ai_news_storage::{ConfirmFoundOutcome, SettleConfirmation, WriteAuthorization};
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "confirm").await;
    let (legacy, other) = (ids[0], ids[1]);
    let article = seed_article(&ctx, "hash-confirm", "uid-confirm", "ready_for_publish").await;
    pg_insert_item(&ctx, legacy, 1, article).await;
    sqlx::query(
        "UPDATE publish_records SET state = 'failed', \
         last_error_kind = 'remote_write_unverified' WHERE id = $1",
    )
    .bind(legacy)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE publish_records SET category_key = 'ml', \
         last_error_kind = 'remote_write_unverified', \
         unverified_write_path = 'Reports/ai.md', unverified_write_blob_shas = $1 WHERE id = $2",
    )
    .bind(bid("a1"))
    .bind(other)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    let destination = WriteAuthorization {
        id: legacy,
        category_key: "ai",
        target_identity: "o/r:main",
        receipt_target: "github://o/r/main/reports/ai.md",
        path: "reports/ai.md",
        blob_sha: "",
    };
    let receipt = PublishAdvanceExtras {
        local_path: None,
        remote_target: Some("github://o/r/main/reports/ai.md".to_string()),
        commit_sha: Some("c0ffee".to_string()),
    };
    let at = OffsetDateTime::now_utc();
    let confirm = |category: Option<&'static str>| SettleConfirmation {
        id: legacy,
        category_key: category,
        destination,
        receipt: &receipt,
        note: Some("confirmed by publish-audit"),
        row_version: None,
        now: at,
    };
    assert_eq!(
        repo.confirm_settle_found(&confirm(None)).await.unwrap(),
        ConfirmFoundOutcome::HeldBy { holder_id: other }
    );
    assert_eq!(
        repo.find_by_id(legacy).await.unwrap().unwrap().state,
        "failed"
    );
    sqlx::query("UPDATE publish_records SET last_error_kind = NULL WHERE id = $1")
        .bind(other)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    assert_eq!(
        repo.confirm_settle_found(&confirm(Some("ml")))
            .await
            .unwrap(),
        ConfirmFoundOutcome::NotFailedUnknown,
        "R8 P6: the final guard checks the category"
    );
    assert_eq!(
        repo.confirm_settle_found(&confirm(Some("ai")))
            .await
            .unwrap(),
        ConfirmFoundOutcome::Settled
    );
    assert_eq!(
        repo.find_by_id(legacy)
            .await
            .unwrap()
            .unwrap()
            .last_error
            .as_deref(),
        Some("confirmed by publish-audit")
    );
    let state: String = sqlx::query_scalar("SELECT state FROM articles WHERE id = $1")
        .bind(article)
        .fetch_one(ctx.pg_pool())
        .await
        .unwrap();
    assert_eq!(state, "published");
    assert_eq!(
        repo.confirm_settle_found(&confirm(None)).await.unwrap(),
        ConfirmFoundOutcome::NotFailedUnknown
    );
    ctx.cleanup().await;
}

/// R8 P1 on PostgreSQL: an unsettled write (stored_local or failed-unknown)
/// holds its destination against every other record, the same category's
/// too; a published record of the same category does not (a republish
/// replaces its own report), one of another category does.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_unsettled_write_holds_its_destination_against_the_same_category() {
    use rss_ai_news_storage::WriteAuthorization;
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "p1").await;
    let (me, other) = (ids[0], ids[1]);
    let request = WriteAuthorization {
        id: me,
        category_key: "ai",
        target_identity: "o/r:main",
        receipt_target: "github://o/r/main/reports/ai.md",
        path: "reports/ai.md",
        blob_sha: bid("p1"),
    };
    for (state, category, remote_target, kind, path, held, why) in [
        (
            "stored_local",
            "ai",
            "o/r:main",
            Some(PG_MARK),
            Some("Reports/AI.md"),
            true,
            "same category, pending",
        ),
        (
            "failed",
            "ai",
            "o/r:main",
            Some(PG_MARK),
            Some("reports/ai.md"),
            true,
            "same category, failed-unknown",
        ),
        (
            "published_remote",
            "ai",
            "github://o/r/main/reports/ai.md",
            None,
            None,
            false,
            "same category, published",
        ),
        (
            "published_remote",
            "ml",
            "github://o/r/main/reports/ai.md",
            None,
            None,
            true,
            "another category, published",
        ),
    ] {
        sqlx::query(
            "UPDATE publish_records SET state = $1, category_key = $2, remote_target = $3, \
             last_error_kind = $4, unverified_write_path = $5, \
             unverified_write_blob_shas = CASE WHEN $5::TEXT IS NULL THEN NULL ELSE $6 END \
             WHERE id = $7",
        )
        .bind(state)
        .bind(category)
        .bind(remote_target)
        .bind(kind)
        .bind(path)
        .bind(bid("x1"))
        .bind(other)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
        assert_eq!(
            repo.find_remote_destination_holder(&request).await.unwrap(),
            held.then_some(other),
            "{why}"
        );
    }
    ctx.cleanup().await;
}

/// R8 P7 on PostgreSQL: the send authorisation and the local store commit
/// run with `synchronous_commit = on` whatever the connection's default.
/// A trigger records the setting each UPDATE of `publish_records` ran
/// with, through a pool whose connections start with `off`.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_authorisation_and_local_commit_wait_for_a_durable_commit() {
    use rss_ai_news_storage::{
        AuthorizeOutcome, LocalStoreCommit, LocalStoreOutcome, WriteAuthorization,
    };
    let ctx = make_pg_test_pool().await;
    for statement in [
        "CREATE TABLE sync_probe (record_id BIGINT, setting TEXT)",
        "CREATE FUNCTION probe_sync() RETURNS trigger AS $$ BEGIN \
         INSERT INTO sync_probe VALUES (NEW.id, current_setting('synchronous_commit')); \
         RETURN NEW; END $$ LANGUAGE plpgsql",
        "CREATE TRIGGER probe_sync AFTER UPDATE ON publish_records \
         FOR EACH ROW EXECUTE FUNCTION probe_sync()",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(ctx.pg_pool())
            .await
            .unwrap();
    }
    let off = ctx
        .storage_pool_with_setting("synchronous_commit", "off")
        .await;
    let rss_ai_news_storage::StoragePool::Postgres(off_pool) = &off else {
        unreachable!()
    };
    let default: String = sqlx::query_scalar("SHOW synchronous_commit")
        .fetch_one(off_pool)
        .await
        .unwrap();
    assert_eq!(default, "off", "the connection default");
    let repo = PublishRecordRepo::new_with_storage(off.clone());
    let (_, ids) = pg_destination_records(&ctx, "sync").await;
    let (sender, local) = (ids[0], ids[1]);
    sqlx::query("DELETE FROM sync_probe")
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE publish_records SET lease_owner = 'w', \
         lease_expires_at = now() + interval '5 minutes' WHERE id = $1",
    )
    .bind(sender)
    .execute(off_pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE publish_records SET state = 'rendered', lease_owner = 'w', \
         lease_expires_at = now() + interval '5 minutes' WHERE id = $1",
    )
    .bind(local)
    .execute(off_pool)
    .await
    .unwrap();
    let settings = |id: i64| {
        let pool = ctx.pg_pool().clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT setting FROM sync_probe WHERE record_id = $1")
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(settings(sender).await, vec!["off"], "a plain UPDATE");
    sqlx::query("DELETE FROM sync_probe")
        .execute(ctx.pg_pool())
        .await
        .unwrap();
    assert_eq!(
        repo.authorize_remote_write(
            "w",
            &[WriteAuthorization {
                id: sender,
                category_key: "ai",
                target_identity: "o/r:main",
                receipt_target: "github://o/r/main/reports/sync.md",
                path: "reports/sync.md",
                blob_sha: bid("s1"),
            }],
            OffsetDateTime::now_utc(),
        )
        .await
        .unwrap(),
        AuthorizeOutcome::Authorized
    );
    let during = settings(sender).await;
    assert!(
        !during.is_empty() && during.iter().all(|setting| setting == "on"),
        "{during:?}"
    );
    assert_eq!(
        repo.commit_local_store(&LocalStoreCommit {
            id: local,
            owner: "w",
            category_key: "ai",
            local_path: "/out/sync.md",
            pending_rename: Some("/out/.tmp-sync"),
            to: PublishState::StoredLocal,
            promote_article_ids: Vec::new(),
            extras: PublishAdvanceExtras::default(),
            now: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap(),
        LocalStoreOutcome::Committed
    );
    assert_eq!(settings(local).await, vec!["on"]);
    off_pool.close().await;
    ctx.cleanup().await;
}

/// R8 D1 on PostgreSQL: the authorisation time is the first authorisation
/// of the current candidate set; a later blob keeps it.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_authorisation_time_is_the_first_of_the_current_set() {
    use rss_ai_news_storage::{AuthorizeOutcome, WriteAuthorization};
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "first").await;
    let id = ids[0];
    sqlx::query(
        "UPDATE publish_records SET lease_owner = 'w', \
         lease_expires_at = now() + interval '1 hour' WHERE id = $1",
    )
    .bind(id)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    let first = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    for (blob, at) in [("f1", first), ("f2", first + time::Duration::minutes(5))] {
        assert_eq!(
            repo.authorize_remote_write(
                "w",
                &[WriteAuthorization {
                    id,
                    category_key: "ai",
                    target_identity: "o/r:main",
                    receipt_target: "github://o/r/main/reports/first.md",
                    path: "reports/first.md",
                    blob_sha: bid(blob),
                }],
                at,
            )
            .await
            .unwrap(),
            AuthorizeOutcome::Authorized
        );
    }
    let authorized: Option<OffsetDateTime> = sqlx::query_scalar(
        "SELECT unverified_write_authorized_at FROM publish_records WHERE id = $1",
    )
    .bind(id)
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    assert_eq!(authorized, Some(first));
    ctx.cleanup().await;
}

/// R9 Q1 / Q10 (PG): the row version the listing shows is the one the
/// final UPDATE compares (a fixed UTC rendering of `updated_at` and both
/// counters); any change since refuses found and absent alike, and the
/// absent at the listed version keeps its note as `last_error`.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_a_confirmation_at_another_row_version_writes_nothing() {
    use rss_ai_news_storage::{
        AbsentConfirmation, ConfirmFoundOutcome, SettleConfirmation, WriteAuthorization,
    };
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "rv").await;
    let id = ids[0];
    sqlx::query(
        "UPDATE publish_records SET state = 'failed',          last_error_kind = 'remote_write_unverified', unverified_write_path = 'p.md',          unverified_write_blob_shas = $1 WHERE id = $2",
    )
    .bind(bid("rv"))
    .bind(id)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    let version = |repo: PublishRecordRepo| async move {
        repo.list_failed_unknown(None, OffsetDateTime::now_utc())
            .await
            .unwrap()
            .into_iter()
            .find(|record| record.id == id)
            .unwrap()
            .row_version
    };
    let absent = |row_version: String| {
        let repo = repo.clone();
        async move {
            repo.confirm_settle_absent(&AbsentConfirmation {
                id,
                category_key: Some("ai"),
                row_version: Some(&row_version),
                note: Some("publish-audit absent: evidence"),
                now: OffsetDateTime::now_utc(),
            })
            .await
            .unwrap()
        }
    };
    let listed = version(repo.clone()).await;
    sqlx::query(
        "UPDATE publish_records SET stage_attempt_count = stage_attempt_count + 1 WHERE id = $1",
    )
    .bind(id)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    assert!(!absent(listed.clone()).await, "a counter moved");
    let counted = version(repo.clone()).await;
    assert_ne!(counted, listed);
    sqlx::query(
        "UPDATE publish_records SET updated_at = updated_at + interval '1 microsecond'          WHERE id = $1",
    )
    .bind(id)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    assert!(!absent(counted.clone()).await, "updated_at moved by 1 us");
    let receipt = PublishAdvanceExtras {
        local_path: None,
        remote_target: Some("github://o/r/main/p.md".to_string()),
        commit_sha: Some("c0ffee".to_string()),
    };
    assert_eq!(
        repo.confirm_settle_found(&SettleConfirmation {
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
            now: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap(),
        ConfirmFoundOutcome::NotFailedUnknown
    );
    assert_eq!(
        pg_candidates(&ctx, id).await.0.as_deref(),
        Some("remote_write_unverified")
    );
    let current = version(repo.clone()).await;
    assert!(absent(current).await);
    let row: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT last_error_kind, last_error FROM publish_records WHERE id = $1")
            .bind(id)
            .fetch_one(ctx.pg_pool())
            .await
            .unwrap();
    assert_eq!(
        row,
        (
            pg_some("remote_write_absent"),
            pg_some("publish-audit absent: evidence")
        )
    );
    ctx.cleanup().await;
}

/// R9 Q7 (PG): a local store's `local_stored_at` follows the commit order
/// of its path, not the time its caller sampled: B commits first with a
/// later `now`, A commits last with an earlier one; A is the newer store,
/// so its pending rename is not superseded.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_superseded_follows_the_commit_order_not_the_claim_time() {
    use rss_ai_news_storage::{LocalStoreCommit, LocalStoreOutcome};
    let ctx = make_pg_test_pool().await;
    let (repo, _) = pg_destination_records(&ctx, "co").await;
    let (render, policy) = seed_render_and_policy_rules(&ctx, "co-me").await;
    let mut rendered = Vec::new();
    for n in 0..2 {
        let id = repo
            .create_if_new(&new_record(
                &format!("idem-co-me-{n}"),
                "ai",
                render,
                policy,
            ))
            .await
            .unwrap()
            .unwrap();
        sqlx::query(
            "UPDATE publish_records SET state = 'rendered', lease_owner = 'co',              lease_expires_at = now() + interval '5 minutes' WHERE id = $1",
        )
        .bind(id)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
        rendered.push(id);
    }
    let (a, b) = (rendered[0], rendered[1]);
    let at = OffsetDateTime::now_utc();
    for (id, pending, now) in [
        (b, None, at - time::Duration::seconds(5)),
        (
            a,
            Some("/out/.rss-ai-news.a.tmp"),
            at - time::Duration::seconds(10),
        ),
    ] {
        assert_eq!(
            repo.commit_local_store(&LocalStoreCommit {
                id,
                owner: "co",
                category_key: "ai",
                local_path: "/out/co.md",
                pending_rename: pending,
                to: PublishState::PublishedLocal,
                promote_article_ids: Vec::new(),
                extras: PublishAdvanceExtras::default(),
                now,
            })
            .await
            .unwrap(),
            LocalStoreOutcome::Committed
        );
    }
    let pending = repo
        .list_pending_renames(at + time::Duration::hours(1), 10)
        .await
        .unwrap();
    assert_eq!(
        pending
            .iter()
            .map(|rename| (rename.id, rename.superseded))
            .collect::<Vec<_>>(),
        vec![(a, false)]
    );
    assert_eq!(
        repo.count_pending_renames(at + time::Duration::hours(1))
            .await
            .unwrap(),
        1
    );

    // Within one millisecond: B (the higher id) commits at T, A (the lower
    // id) at T + 0.4 ms; A's commit time is still at least 1 ms after B's.
    let mut fresh = Vec::new();
    for n in 2..4 {
        let id = repo
            .create_if_new(&new_record(
                &format!("idem-co-me-{n}"),
                "ai",
                render,
                policy,
            ))
            .await
            .unwrap()
            .unwrap();
        sqlx::query(
            "UPDATE publish_records SET state = 'rendered', lease_owner = 'co', \
             lease_expires_at = now() + interval '5 minutes' WHERE id = $1",
        )
        .bind(id)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
        fresh.push(id);
    }
    let (a, b) = (fresh[0], fresh[1]);
    let t = at.replace_nanosecond(0).unwrap() - time::Duration::seconds(3);
    for (id, pending, now) in [
        (b, None, t),
        (
            a,
            Some("/out/.rss-ai-news.a2.tmp"),
            t + time::Duration::microseconds(400),
        ),
    ] {
        assert_eq!(
            repo.commit_local_store(&LocalStoreCommit {
                id,
                owner: "co",
                category_key: "ai",
                local_path: "/out/co-ms.md",
                pending_rename: pending,
                to: PublishState::PublishedLocal,
                promote_article_ids: Vec::new(),
                extras: PublishAdvanceExtras::default(),
                now,
            })
            .await
            .unwrap(),
            LocalStoreOutcome::Committed
        );
    }
    let stored: Vec<OffsetDateTime> = sqlx::query_scalar(
        "SELECT local_stored_at FROM publish_records WHERE id IN ($1, $2) ORDER BY id",
    )
    .bind(a)
    .bind(b)
    .fetch_all(ctx.pg_pool())
    .await
    .unwrap();
    assert!(
        stored[0] >= stored[1] + time::Duration::milliseconds(1),
        "{stored:?}"
    );
    let pending = repo
        .list_pending_renames(at + time::Duration::hours(1), 10)
        .await
        .unwrap();
    assert!(
        pending
            .iter()
            .any(|rename| rename.id == a && !rename.superseded),
        "{pending:?}"
    );
    ctx.cleanup().await;
}

/// R10-1 (PG): a copy of record `template` (another idempotency key), with
/// `assignments` applied.
async fn pg_clone_record(ctx: &PgTestContext, template: i64, assignments: &str) -> i64 {
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name::TEXT FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = 'publish_records' \
         AND column_name NOT IN ('id', 'idempotency_key') ORDER BY ordinal_position",
    )
    .fetch_all(ctx.pg_pool())
    .await
    .unwrap();
    let columns = columns.join(", ");
    let id: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO publish_records (idempotency_key, {columns}) \
         SELECT 'clone-' || $1, {columns} FROM publish_records WHERE id = $2 RETURNING id"
    )))
    .bind(OffsetDateTime::now_utc().unix_timestamp_nanos().to_string())
    .bind(template)
    .fetch_one(ctx.pg_pool())
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE publish_records SET {assignments} WHERE id = $1"
    )))
    .bind(id)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    id
}

/// R10-1 (PG), the SQLite sweep's ordering test on `timestamptz`: for every
/// stored time of an earlier commit B of a path, a later commit A (the
/// lower id, its clock earlier) is the newer store in the pending-renames
/// listing (`LIST_PENDING_RENAMES_PG_SQL`).
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_the_last_local_commit_wins_whatever_the_stored_digits() {
    use rss_ai_news_storage::{LocalStoreCommit, LocalStoreOutcome};
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "sweep").await;
    let template = ids[0];
    sqlx::query(
        "UPDATE publish_records SET state = 'rendered', lease_owner = 'sw', \
         lease_expires_at = now() + interval '1 hour', local_path = NULL, \
         local_pending_rename = NULL, local_stored_at = NULL WHERE id = $1",
    )
    .bind(template)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    let mut pairs = Vec::new();
    for (n, (label, earlier)) in common::commit_order_sweep().iter().enumerate() {
        let path = format!("/out/sweep-{n}.md");
        let a = pg_clone_record(&ctx, template, "category_key = 'ai'").await;
        let b = pg_clone_record(
            &ctx,
            template,
            &format!(
                "state = 'published_local', lease_owner = NULL, lease_expires_at = NULL, \
                 local_path = '{path}', local_pending_rename = '/out/.b-{n}.tmp', \
                 local_stored_at = '{earlier}'::timestamptz"
            ),
        )
        .await;
        assert!(a < b);
        let temp = format!("/out/.a-{n}.tmp");
        assert_eq!(
            repo.commit_local_store(&LocalStoreCommit {
                id: a,
                owner: "sw",
                category_key: "ai",
                local_path: &path,
                pending_rename: Some(&temp),
                to: PublishState::PublishedLocal,
                promote_article_ids: Vec::new(),
                extras: PublishAdvanceExtras::default(),
                now: OffsetDateTime::now_utc(),
            })
            .await
            .unwrap(),
            LocalStoreOutcome::Committed,
            "{label}"
        );
        pairs.push((label.clone(), a, b));
    }

    let listed: std::collections::HashMap<i64, bool> = repo
        .list_pending_renames(
            OffsetDateTime::from_unix_timestamp(32_503_680_000).unwrap(),
            100_000,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|rename| (rename.id, rename.superseded))
        .collect();
    let mut lost = Vec::new();
    for (label, a, b) in &pairs {
        if listed.get(a) != Some(&false) || listed.get(b) != Some(&true) {
            lost.push(label.clone());
        }
    }
    assert!(
        lost.is_empty(),
        "the last commit lost in {} of {} cases: {lost:?}",
        lost.len(),
        pairs.len()
    );
    ctx.cleanup().await;
}

/// R10-1 (PG): the commit time is taken under the path's lock, not from
/// the caller's clock; the maintenance cutoff counts from it.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_a_local_store_is_timed_at_its_commit_not_by_its_caller() {
    use rss_ai_news_storage::{LocalStoreCommit, LocalStoreOutcome};
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "timed").await;
    let id = ids[0];
    sqlx::query(
        "UPDATE publish_records SET state = 'rendered', lease_owner = 'tm', \
         lease_expires_at = now() + interval '1 hour' WHERE id = $1",
    )
    .bind(id)
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    let before = OffsetDateTime::now_utc();
    assert_eq!(
        repo.commit_local_store(&LocalStoreCommit {
            id,
            owner: "tm",
            category_key: "ai",
            local_path: "/out/timed.md",
            pending_rename: Some("/out/.rss-ai-news.timed.tmp"),
            to: PublishState::PublishedLocal,
            promote_article_ids: Vec::new(),
            extras: PublishAdvanceExtras::default(),
            now: before - time::Duration::hours(1),
        })
        .await
        .unwrap(),
        LocalStoreOutcome::Committed
    );
    let stored: OffsetDateTime =
        sqlx::query_scalar("SELECT local_stored_at FROM publish_records WHERE id = $1")
            .bind(id)
            .fetch_one(ctx.pg_pool())
            .await
            .unwrap();
    assert!(
        stored >= before - time::Duration::milliseconds(1),
        "{stored} vs {before}"
    );
    assert_eq!(
        repo.count_pending_renames(before - time::Duration::minutes(1))
            .await
            .unwrap(),
        0,
        "not committed an hour ago"
    );
    ctx.cleanup().await;
}

/// R11-4 (PG): the final inventory lists every record with a pending
/// rename, whatever its `local_path` and `local_stored_at` hold.
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_every_pending_rename_is_inventoried() {
    use rss_ai_news_storage::RecordedPendingRename;
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "inv").await;
    let mut expected = Vec::new();
    for (id, local_path, stored_at, valid) in [
        (ids[0], None, Some("2026-01-01T00:00:00Z"), true),
        (ids[1], Some("/out/null-time.md"), None, false),
        (
            ids[2],
            Some("/out/far.md"),
            Some("9999-12-31T12:00:00Z"),
            true,
        ),
    ] {
        sqlx::query(
            "UPDATE publish_records SET state = 'published_local', local_path = $1, \
             local_pending_rename = '/out/.t.tmp', local_stored_at = $2::timestamptz \
             WHERE id = $3",
        )
        .bind(local_path)
        .bind(stored_at)
        .bind(id)
        .execute(ctx.pg_pool())
        .await
        .unwrap();
        expected.push(RecordedPendingRename {
            id,
            local_path: local_path.map(str::to_string),
            temp_path: "/out/.t.tmp".to_string(),
            stored_at_valid: valid,
        });
    }

    assert_eq!(repo.list_all_pending_renames().await.unwrap(), expected);
    ctx.cleanup().await;
}

/// R12-2 (PG): a pending rename whose commit time is NULL is never due: the
/// work listing and its count leave it out (the inventory still lists it).
#[tokio::test]
#[ignore = "需要 docker daemon"]
async fn pg_a_pending_rename_without_a_commit_time_is_not_due() {
    let ctx = make_pg_test_pool().await;
    let (repo, ids) = pg_destination_records(&ctx, "nulltime").await;
    sqlx::query(
        "UPDATE publish_records SET state = 'published_local', local_path = '/out/null.md', \
         local_pending_rename = '/out/.null.tmp', local_stored_at = NULL WHERE id = $1",
    )
    .bind(ids[0])
    .execute(ctx.pg_pool())
    .await
    .unwrap();
    let far = OffsetDateTime::from_unix_timestamp(32_503_680_000).unwrap();

    assert!(repo.list_pending_renames(far, 10).await.unwrap().is_empty());
    assert_eq!(repo.count_pending_renames(far).await.unwrap(), 0);
    assert_eq!(
        repo.list_all_pending_renames()
            .await
            .unwrap()
            .into_iter()
            .map(|rename| (rename.id, rename.stored_at_valid))
            .collect::<Vec<_>>(),
        vec![(ids[0], false)]
    );
    ctx.cleanup().await;
}
