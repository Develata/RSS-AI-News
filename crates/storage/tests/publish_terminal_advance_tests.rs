mod common;

use rss_ai_news_storage::{
    ClaimRequest, NewPublishRecord, PublishAdvanceExtras, PublishRecordRepo,
    PublishRecordRepository, PublishState, PublishTimestampField, TerminalAdvanceStatus,
    build_owner_id, lease_expires_at,
};
use sqlx::SqlitePool;
use time::{Duration, OffsetDateTime};

use common::{insert_rule, make_test_pool};

#[tokio::test]
async fn terminal_advance_published_local_advances_record_and_promotes_articles() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, owner) = claimed_rendered_record(&pool).await;
    let article_id = seed_article(&pool, "terminal-ok", "ready_for_publish").await;
    let repo = PublishRecordRepo::new(pool.clone());

    let outcome = repo
        .release_terminal_advance_with_articles(
            record_id,
            &owner,
            PublishState::Rendered,
            PublishState::PublishedLocal,
            PublishTimestampField::LocalStoredAt,
            vec![article_id],
            PublishAdvanceExtras {
                local_path: Some("out.md".to_string()),
                ..PublishAdvanceExtras::default()
            },
            now(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.status, TerminalAdvanceStatus::Advanced);
    assert_record_state(&pool, record_id, "published_local").await;
    assert_article_state(&pool, article_id, "published").await;
    let local_path: Option<String> =
        sqlx::query_scalar("SELECT local_path FROM publish_records WHERE id = ?")
            .bind(record_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(local_path.as_deref(), Some("out.md"));
}

#[tokio::test]
async fn publish_terminal_advance_stored_local_to_published_remote_with_articles() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, owner) = claimed_stored_local_record(&pool).await;
    let article_id = seed_article(&pool, "terminal-remote-ok", "ready_for_publish").await;
    let repo = PublishRecordRepo::new(pool.clone());

    let outcome = repo
        .release_terminal_advance_with_articles(
            record_id,
            &owner,
            PublishState::StoredLocal,
            PublishState::PublishedRemote,
            PublishTimestampField::RemotePublishedAt,
            vec![article_id],
            PublishAdvanceExtras {
                remote_target: Some("github://owner/repo/main/reports/ai.md".to_string()),
                commit_sha: Some("remote-commit-sha".to_string()),
                ..PublishAdvanceExtras::default()
            },
            now(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.status, TerminalAdvanceStatus::Advanced);
    assert_record_state(&pool, record_id, "published_remote").await;
    assert_article_state(&pool, article_id, "published").await;
    let row: (Option<String>, Option<String>, Option<OffsetDateTime>, Option<String>) =
        sqlx::query_as(
            "SELECT commit_sha, remote_target, remote_published_at, local_path FROM publish_records WHERE id = ?",
        )
        .bind(record_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row.0.as_deref(), Some("remote-commit-sha"));
    assert_eq!(
        row.1.as_deref(),
        Some("github://owner/repo/main/reports/ai.md")
    );
    assert!(row.2.is_some());
    assert_eq!(row.3.as_deref(), Some("local/report.md"));
}

#[tokio::test]
async fn terminal_advance_returns_publish_record_conflict_when_lease_owner_mismatched() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, _owner) = claimed_rendered_record(&pool).await;
    let article_id = seed_article(&pool, "terminal-owner-conflict", "ready_for_publish").await;
    let repo = PublishRecordRepo::new(pool.clone());

    let outcome = repo
        .release_terminal_advance_with_articles(
            record_id,
            "other-owner",
            PublishState::Rendered,
            PublishState::PublishedLocal,
            PublishTimestampField::LocalStoredAt,
            vec![article_id],
            PublishAdvanceExtras::default(),
            now(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.status, TerminalAdvanceStatus::PublishRecordConflict);
    assert_record_state(&pool, record_id, "rendered").await;
    assert_article_state(&pool, article_id, "ready_for_publish").await;
}

#[tokio::test]
async fn terminal_advance_returns_publish_record_conflict_when_state_not_matching_from() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, owner) = claimed_rendered_record(&pool).await;
    sqlx::query("UPDATE publish_records SET state = 'stored_local' WHERE id = ?")
        .bind(record_id)
        .execute(&pool)
        .await
        .unwrap();
    let article_id = seed_article(&pool, "terminal-state-conflict", "ready_for_publish").await;
    let repo = PublishRecordRepo::new(pool.clone());

    let outcome = repo
        .release_terminal_advance_with_articles(
            record_id,
            &owner,
            PublishState::Rendered,
            PublishState::PublishedLocal,
            PublishTimestampField::LocalStoredAt,
            vec![article_id],
            PublishAdvanceExtras::default(),
            now(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.status, TerminalAdvanceStatus::PublishRecordConflict);
    assert_record_state(&pool, record_id, "stored_local").await;
    assert_article_state(&pool, article_id, "ready_for_publish").await;
}

#[tokio::test]
async fn terminal_advance_returns_article_state_conflict_when_promote_target_already_published() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, owner) = claimed_rendered_record(&pool).await;
    let article_id = seed_article(&pool, "terminal-article-conflict", "published").await;
    let repo = PublishRecordRepo::new(pool.clone());

    let outcome = repo
        .release_terminal_advance_with_articles(
            record_id,
            &owner,
            PublishState::Rendered,
            PublishState::PublishedLocal,
            PublishTimestampField::LocalStoredAt,
            vec![article_id],
            PublishAdvanceExtras::default(),
            now(),
        )
        .await
        .unwrap();

    assert_eq!(
        outcome.status,
        TerminalAdvanceStatus::ArticleStateConflict { article_id }
    );
    assert_record_state(&pool, record_id, "rendered").await;
    assert_article_state(&pool, article_id, "published").await;
}

#[tokio::test]
async fn terminal_advance_with_empty_promote_ids_only_advances_record() {
    let (_dir, pool) = make_test_pool().await;
    let (record_id, owner) = claimed_rendered_record(&pool).await;
    let repo = PublishRecordRepo::new(pool.clone());

    let outcome = repo
        .release_terminal_advance_with_articles(
            record_id,
            &owner,
            PublishState::Rendered,
            PublishState::PublishedLocal,
            PublishTimestampField::LocalStoredAt,
            Vec::new(),
            PublishAdvanceExtras::default(),
            now(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.status, TerminalAdvanceStatus::Advanced);
    assert_record_state(&pool, record_id, "published_local").await;
}

async fn claimed_rendered_record(pool: &SqlitePool) -> (i64, String) {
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
    let repo = PublishRecordRepo::new(pool.clone());
    let id = repo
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
    sqlx::query("UPDATE publish_records SET state = 'rendered' WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    let owner = build_owner_id();
    let rows = repo
        .claim_rendered_for_local_store(&ClaimRequest {
            owner: owner.clone(),
            now: now(),
            lease_expires_at: lease_expires_at(now(), Duration::seconds(30)),
            batch_size: 1,
            max_attempts: 5,
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    (id, owner)
}

async fn claimed_stored_local_record(pool: &SqlitePool) -> (i64, String) {
    let (id, _) = claimed_rendered_record(pool).await;
    sqlx::query(
        r#"
        UPDATE publish_records
        SET state = 'stored_local',
            local_path = 'local/report.md',
            local_stored_at = ?,
            remote_target = 'github://owner/repo/main/reports/ai.md',
            lease_owner = NULL,
            lease_expires_at = NULL
        WHERE id = ?
        "#,
    )
    .bind(now())
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    let owner = build_owner_id();
    let repo = PublishRecordRepo::new(pool.clone());
    let rows = repo
        .claim_local_for_remote_publish(&ClaimRequest {
            owner: owner.clone(),
            now: now(),
            lease_expires_at: lease_expires_at(now(), Duration::seconds(30)),
            batch_size: 1,
            max_attempts: 5,
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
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
        "INSERT INTO feed_sources (category_key, source_key, display_name, feed_url, feed_kind, config_version) VALUES ('ai', ?, ?, ?, 'rss', ?) RETURNING id",
    )
    .bind(format!("source-{content_hash}"))
    .bind(format!("Source {content_hash}"))
    .bind(format!("https://example.com/{content_hash}.xml"))
    .bind(config)
    .fetch_one(pool)
    .await
    .unwrap();
    let entry_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO feed_entries (source_id, feed_entry_uid, normalized_link, link_hash, title_raw, discovered_at, state, dedup_decision) VALUES (?, ?, ?, ?, 'title', ?, 'persisted', 'fresh') RETURNING id",
    )
    .bind(source_id)
    .bind(format!("uid-{content_hash}"))
    .bind(format!("https://example.com/{content_hash}"))
    .bind(format!("link-{content_hash}"))
    .bind(now())
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query_scalar::<_, i64>(
        "INSERT INTO articles (content_hash, canonical_link, title, body_text, extractor_strategy, extractor_version, content_quality, word_count, origin_feed_entry_id, state) VALUES (?, ?, ?, 'body', 'readability', ?, 'high', 1, ?, ?) RETURNING id",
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

async fn assert_record_state(pool: &SqlitePool, id: i64, expected: &str) {
    let state: String = sqlx::query_scalar("SELECT state FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(state, expected);
}

async fn assert_article_state(pool: &SqlitePool, id: i64, expected: &str) {
    let state: String = sqlx::query_scalar("SELECT state FROM articles WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(state, expected);
}

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

fn unique() -> i128 {
    OffsetDateTime::now_utc().unix_timestamp_nanos()
}
// === R8 D2: the local store commit ===

/// `(state, local_path, local_pending_rename)` of `id`.
async fn local_row(pool: &SqlitePool, id: i64) -> (String, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT state, local_path, local_pending_rename FROM publish_records WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A rendered record of `category`, claimed by the returned owner.
async fn rendered_of(pool: &SqlitePool, category: &str) -> (i64, String) {
    let (id, owner) = claimed_rendered_record(pool).await;
    sqlx::query("UPDATE publish_records SET category_key = ? WHERE id = ?")
        .bind(category)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    (id, owner)
}

/// B2 / R8 D2: the commit of a local store is one transaction. It is held
/// by the lowest-id record of another category whose `local_path` is that
/// exact spelling, in any state (nothing written); otherwise the record
/// advances with the path and the pending rename, and a terminal local
/// publish promotes its articles. A lost lease or an article no longer
/// ready rolls everything back.
#[tokio::test]
async fn local_store_commit_checks_other_categories_then_advances_and_promotes() {
    use rss_ai_news_storage::{LocalPathHolder, LocalStoreCommit, LocalStoreOutcome};
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let path = "/out/01/02.md";
    let mut holders = Vec::new();
    for (category, state) in [("ai", "published_local"), ("math", "failed")] {
        let (id, _) = rendered_of(&pool, category).await;
        sqlx::query(
            "UPDATE publish_records SET state = ?, local_path = ?, lease_owner = NULL, \
             lease_expires_at = NULL WHERE id = ?",
        )
        .bind(state)
        .bind(path)
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        holders.push(id);
    }
    let held = |id: i64, category: &str| {
        LocalStoreOutcome::HeldBy(LocalPathHolder {
            id,
            category_key: category.to_string(),
        })
    };
    for (category, local_path, expected, why) in [
        (
            "news",
            path,
            held(holders[0], "ai"),
            "lowest id of the others",
        ),
        ("ai", path, held(holders[1], "math"), "own category skipped"),
        ("math", path, held(holders[0], "ai"), "any state holds"),
    ] {
        let (me, owner) = rendered_of(&pool, category).await;
        let article =
            seed_article(&pool, &format!("lc-{category}-{me}"), "ready_for_publish").await;
        let commit = LocalStoreCommit {
            id: me,
            owner: &owner,
            category_key: category,
            local_path,
            pending_rename: Some("/out/01/.tmp-held"),
            to: PublishState::PublishedLocal,
            promote_article_ids: vec![article],
            extras: PublishAdvanceExtras::default(),
            now: now(),
        };
        assert_eq!(
            repo.commit_local_store(&commit).await.unwrap(),
            expected,
            "{why}"
        );
        assert_eq!(
            local_row(&pool, me).await,
            ("rendered".to_string(), None, None),
            "{why}: nothing written"
        );
        assert_article_state(&pool, article, "ready_for_publish").await;
    }

    // Another spelling of the path is another path; a terminal local
    // publish records the path, the pending rename and promotes.
    let (me, owner) = rendered_of(&pool, "news").await;
    let article = seed_article(&pool, "lc-commit", "ready_for_publish").await;
    let commit = LocalStoreCommit {
        id: me,
        owner: &owner,
        category_key: "news",
        local_path: "/out/./01/02.md",
        pending_rename: Some("/out/01/.tmp-1"),
        to: PublishState::PublishedLocal,
        promote_article_ids: vec![article],
        extras: PublishAdvanceExtras::default(),
        now: now(),
    };
    assert_eq!(
        repo.commit_local_store(&commit).await.unwrap(),
        LocalStoreOutcome::Committed
    );
    assert_eq!(
        local_row(&pool, me).await,
        (
            "published_local".to_string(),
            Some("/out/./01/02.md".to_string()),
            Some("/out/01/.tmp-1".to_string())
        )
    );
    assert_article_state(&pool, article, "published").await;
    assert_eq!(
        repo.commit_local_store(&commit).await.unwrap(),
        LocalStoreOutcome::PublishRecordConflict,
        "no longer rendered"
    );

    // The committed record now holds its path against another category.
    let (other, other_owner) = rendered_of(&pool, "ml").await;
    assert_eq!(
        repo.commit_local_store(&LocalStoreCommit {
            id: other,
            owner: &other_owner,
            category_key: "ml",
            pending_rename: None,
            promote_article_ids: Vec::new(),
            ..commit.clone()
        })
        .await
        .unwrap(),
        held(me, "news")
    );

    // A lost lease, or an article no longer ready: rolled back.
    let (lost, _) = rendered_of(&pool, "ml").await;
    assert_eq!(
        repo.commit_local_store(&LocalStoreCommit {
            id: lost,
            owner: "someone-else",
            category_key: "ml",
            local_path: "/out/lost.md",
            pending_rename: None,
            to: PublishState::StoredLocal,
            promote_article_ids: Vec::new(),
            extras: PublishAdvanceExtras::default(),
            now: now(),
        })
        .await
        .unwrap(),
        LocalStoreOutcome::PublishRecordConflict
    );
    assert_eq!(
        local_row(&pool, lost).await,
        ("rendered".to_string(), None, None)
    );
    let (late, late_owner) = rendered_of(&pool, "ml").await;
    let taken = seed_article(&pool, "lc-taken", "published").await;
    assert_eq!(
        repo.commit_local_store(&LocalStoreCommit {
            id: late,
            owner: &late_owner,
            category_key: "ml",
            local_path: "/out/late.md",
            pending_rename: Some("/out/.tmp-late"),
            to: PublishState::PublishedLocal,
            promote_article_ids: vec![taken],
            extras: PublishAdvanceExtras::default(),
            now: now(),
        })
        .await
        .unwrap(),
        LocalStoreOutcome::ArticleStateConflict { article_id: taken }
    );
    assert_eq!(
        local_row(&pool, late).await,
        ("rendered".to_string(), None, None)
    );

    // Remote mode: stored_local with the path, nothing promoted.
    assert_eq!(
        repo.commit_local_store(&LocalStoreCommit {
            id: late,
            owner: &late_owner,
            category_key: "ml",
            local_path: "/out/late.md",
            pending_rename: None,
            to: PublishState::StoredLocal,
            promote_article_ids: Vec::new(),
            extras: PublishAdvanceExtras::default(),
            now: now(),
        })
        .await
        .unwrap(),
        LocalStoreOutcome::Committed
    );
    assert_eq!(
        local_row(&pool, late).await,
        (
            "stored_local".to_string(),
            Some("/out/late.md".to_string()),
            None
        )
    );
}

/// R8 D2: a committed local store whose temp file was not renamed is listed
/// (oldest first, committed at or before the cutoff) until its rename is
/// cleared; it is `superseded` once a later store recorded the same path.
#[tokio::test]
async fn pending_renames_are_listed_until_cleared_and_marked_superseded() {
    use rss_ai_news_storage::{LocalStoreCommit, LocalStoreOutcome, PendingRename};
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let commit = |id: i64,
                  owner: String,
                  category: &'static str,
                  path: &'static str,
                  temp: Option<&'static str>,
                  at: OffsetDateTime| {
        let repo = repo.clone();
        async move {
            assert_eq!(
                repo.commit_local_store(&LocalStoreCommit {
                    id,
                    owner: &owner,
                    category_key: category,
                    local_path: path,
                    pending_rename: temp,
                    to: PublishState::PublishedLocal,
                    promote_article_ids: Vec::new(),
                    extras: PublishAdvanceExtras::default(),
                    now: at,
                })
                .await
                .unwrap(),
                LocalStoreOutcome::Committed
            );
        }
    };
    let base = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
    let (old, old_owner) = rendered_of(&pool, "ai").await;
    commit(
        old,
        old_owner,
        "ai",
        "/out/a.md",
        Some("/out/.tmp-old"),
        base,
    )
    .await;
    let (other, other_owner) = rendered_of(&pool, "ai").await;
    commit(
        other,
        other_owner,
        "ai",
        "/out/b.md",
        Some("/out/.tmp-b"),
        base + Duration::milliseconds(500),
    )
    .await;
    // R10-1: a commit is timed by itself; the listing's cutoff is checked
    // against these commit times.
    for (id, at) in [(old, base), (other, base + Duration::milliseconds(500))] {
        sqlx::query("UPDATE publish_records SET local_stored_at = ? WHERE id = ?")
            .bind(at)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    let pending = |cutoff: OffsetDateTime| {
        let repo = repo.clone();
        async move { repo.list_pending_renames(cutoff, 10).await.unwrap() }
    };
    let row = |id: i64, path: &str, temp: &str, superseded: bool| PendingRename {
        id,
        category_key: "ai".to_string(),
        local_path: path.to_string(),
        temp_path: temp.to_string(),
        superseded,
    };
    assert_eq!(
        pending(base + Duration::seconds(1)).await,
        vec![
            row(old, "/out/a.md", "/out/.tmp-old", false),
            row(other, "/out/b.md", "/out/.tmp-b", false)
        ]
    );
    assert_eq!(
        pending(base + Duration::milliseconds(100)).await,
        vec![row(old, "/out/a.md", "/out/.tmp-old", false)],
        "only stores committed at or before the cutoff"
    );
    // A later same-category store of the same path supersedes the older one.
    let (newer, newer_owner) = rendered_of(&pool, "ai").await;
    commit(
        newer,
        newer_owner,
        "ai",
        "/out/a.md",
        None,
        base + Duration::seconds(2),
    )
    .await;
    assert_eq!(
        pending(now() + Duration::seconds(3)).await,
        vec![
            row(old, "/out/a.md", "/out/.tmp-old", true),
            row(other, "/out/b.md", "/out/.tmp-b", false)
        ]
    );
    assert!(
        !repo
            .clear_pending_rename(old, "/out/.tmp-other")
            .await
            .unwrap()
    );
    assert!(
        repo.clear_pending_rename(old, "/out/.tmp-old")
            .await
            .unwrap()
    );
    assert_eq!(
        pending(now() + Duration::seconds(3)).await,
        vec![row(other, "/out/b.md", "/out/.tmp-b", false)]
    );
}

/// R9 Q7, review B7: A was claimed first (its `now` is earlier), B later;
/// B commits and renames first, A commits last and its rename fails. The
/// order that decides `superseded` is the commit order: A is the last
/// store of the path, not superseded by B.
#[tokio::test]
async fn superseded_follows_the_commit_order_not_the_claim_time() {
    use rss_ai_news_storage::{LocalStoreCommit, LocalStoreOutcome};
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let claimed_a = now() - Duration::seconds(10);
    let claimed_b = now() - Duration::seconds(5);
    let (a, a_owner) = rendered_of(&pool, "ai").await;
    let (b, b_owner) = rendered_of(&pool, "ai").await;
    for (id, owner, pending, at) in [
        (b, b_owner, None, claimed_b),
        (a, a_owner, Some("/out/.rss-ai-news.a.tmp"), claimed_a),
    ] {
        assert_eq!(
            repo.commit_local_store(&LocalStoreCommit {
                id,
                owner: &owner,
                category_key: "ai",
                local_path: "/out/latest.md",
                pending_rename: pending,
                to: PublishState::PublishedLocal,
                promote_article_ids: Vec::new(),
                extras: PublishAdvanceExtras::default(),
                now: at,
            })
            .await
            .unwrap(),
            LocalStoreOutcome::Committed
        );
    }

    let pending = repo
        .list_pending_renames(now() + Duration::hours(1), 10)
        .await
        .unwrap();

    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, a);
    assert!(!pending[0].superseded, "A committed last: {pending:?}");
}

/// R9 Q7, the same within one millisecond: B (the higher id) commits at T,
/// then A (the lower id) at T + 0.4 ms. SQLite compares `julianday`
/// (milliseconds), so equal times would fall back to the id and list A as
/// superseded; the commit time is at least 1 ms after B's, so A, committed
/// last, is the newer store. The count matches the listing.
#[tokio::test]
async fn superseded_follows_the_commit_order_within_one_millisecond() {
    use rss_ai_news_storage::{LocalStoreCommit, LocalStoreOutcome};
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let at = now().replace_nanosecond(0).unwrap() - Duration::seconds(5);
    let (a, a_owner) = rendered_of(&pool, "ai").await;
    let (b, b_owner) = rendered_of(&pool, "ai").await;
    assert!(a < b);
    for (id, owner, pending, at) in [
        (b, b_owner, None, at),
        (
            a,
            a_owner,
            Some("/out/.rss-ai-news.a.tmp"),
            at + Duration::microseconds(400),
        ),
    ] {
        assert_eq!(
            repo.commit_local_store(&LocalStoreCommit {
                id,
                owner: &owner,
                category_key: "ai",
                local_path: "/out/latest.md",
                pending_rename: pending,
                to: PublishState::PublishedLocal,
                promote_article_ids: Vec::new(),
                extras: PublishAdvanceExtras::default(),
                now: at,
            })
            .await
            .unwrap(),
            LocalStoreOutcome::Committed
        );
    }

    let pending = repo
        .list_pending_renames(now() + Duration::hours(1), 10)
        .await
        .unwrap();

    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, a);
    assert!(!pending[0].superseded, "A committed last: {pending:?}");
    assert_eq!(
        repo.count_pending_renames(now() + Duration::hours(1))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        repo.count_pending_renames(at - Duration::seconds(1))
            .await
            .unwrap(),
        0,
        "committed after the cutoff"
    );
}

/// R10-1: a copy of record `template` (another idempotency key), with
/// `assignments` applied.
async fn clone_record(pool: &SqlitePool, template: i64, assignments: &str) -> i64 {
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM pragma_table_info('publish_records') \
         WHERE name NOT IN ('id', 'idempotency_key')",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let columns = columns.join(", ");
    let id: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO publish_records (idempotency_key, {columns}) \
         SELECT 'clone-' || ? , {columns} FROM publish_records WHERE id = ? RETURNING id"
    )))
    .bind(unique().to_string())
    .bind(template)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE publish_records SET {assignments} WHERE id = ?"
    )))
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// R10-1, round 5: SQLite compares `julianday`, which keeps whole
/// milliseconds (it rounds the sub-millisecond digits and caps the fraction
/// at .999). For every stored time of an earlier commit B of a path in the
/// sweep, a later commit A of that path (the lower id, its clock earlier)
/// must be the newer store: in the pending-renames listing
/// (`LIST_PENDING_RENAMES_SQLITE_SQL`, through the repository) A is not
/// superseded and B is.
#[tokio::test]
async fn the_last_local_commit_wins_whatever_the_stored_digits() {
    use rss_ai_news_storage::{LocalStoreCommit, LocalStoreOutcome};
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let (template, owner) = claimed_rendered_record(&pool).await;
    let cases = common::commit_order_sweep();
    let mut pairs = Vec::new();
    for (n, (label, earlier)) in cases.iter().enumerate() {
        let path = format!("/out/sweep-{n}.md");
        let a = clone_record(&pool, template, "category_key = 'ai'").await;
        let b = clone_record(
            &pool,
            template,
            &format!(
                "state = 'published_local', lease_owner = NULL, lease_expires_at = NULL, \
                 local_path = '{path}', local_pending_rename = '/out/.b-{n}.tmp', \
                 local_stored_at = '{earlier}'"
            ),
        )
        .await;
        assert!(a < b);
        let temp = format!("/out/.a-{n}.tmp");
        assert_eq!(
            repo.commit_local_store(&LocalStoreCommit {
                id: a,
                owner: &owner,
                category_key: "ai",
                local_path: &path,
                pending_rename: Some(&temp),
                to: PublishState::PublishedLocal,
                promote_article_ids: Vec::new(),
                extras: PublishAdvanceExtras::default(),
                now: now(),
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
}

/// R10-1: the commit time is taken inside the commit transaction (SQLite:
/// once the write lock is held), not from the caller's clock sampled
/// before the claim; the maintenance cutoff counts from it.
#[tokio::test]
async fn a_local_store_is_timed_at_its_commit_not_by_its_caller() {
    use rss_ai_news_storage::{LocalStoreCommit, LocalStoreOutcome};
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let (id, owner) = rendered_of(&pool, "ai").await;
    let before = now();
    assert_eq!(
        repo.commit_local_store(&LocalStoreCommit {
            id,
            owner: &owner,
            category_key: "ai",
            local_path: "/out/timed.md",
            pending_rename: Some("/out/.rss-ai-news.timed.tmp"),
            to: PublishState::PublishedLocal,
            promote_article_ids: Vec::new(),
            extras: PublishAdvanceExtras::default(),
            now: before - Duration::hours(1),
        })
        .await
        .unwrap(),
        LocalStoreOutcome::Committed
    );
    let stored: OffsetDateTime =
        sqlx::query_scalar("SELECT local_stored_at FROM publish_records WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        stored >= before - Duration::milliseconds(1) && stored <= now(),
        "{stored} vs {before}"
    );
    assert_eq!(
        repo.count_pending_renames(before - Duration::minutes(1))
            .await
            .unwrap(),
        0,
        "not committed an hour ago"
    );
}

/// R11-4: the final inventory lists every record with a pending rename,
/// whatever its `local_path` and `local_stored_at` hold, and says whether
/// the stored time is readable (`julianday`).
#[tokio::test]
async fn every_pending_rename_is_inventoried() {
    use rss_ai_news_storage::RecordedPendingRename;
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let (template, _) = claimed_rendered_record(&pool).await;
    let mut expected = Vec::new();
    for (local_path, stored_at, valid) in [
        (None, Some("2026-01-01T00:00:00Z"), true),
        (Some("/out/null-time.md"), None, false),
        (Some("/out/garbled.md"), Some("not a time"), false),
        (Some("/out/far.md"), Some("9999-12-31T12:00:00Z"), true),
    ] {
        let id = clone_record(&pool, template, "lease_owner = NULL").await;
        sqlx::query(
            "UPDATE publish_records SET state = 'published_local', local_path = ?, \
             local_pending_rename = '/out/.t.tmp', local_stored_at = ? WHERE id = ?",
        )
        .bind(local_path)
        .bind(stored_at)
        .bind(id)
        .execute(&pool)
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
}

/// R12-2: a pending rename whose commit time is NULL is never due: the work
/// listing and its count leave it out (the inventory still lists it).
#[tokio::test]
async fn a_pending_rename_without_a_commit_time_is_not_due() {
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let (template, _) = claimed_rendered_record(&pool).await;
    let id = clone_record(
        &pool,
        template,
        "state = 'published_local', lease_owner = NULL, local_path = '/out/null.md', \
         local_pending_rename = '/out/.null.tmp', local_stored_at = NULL",
    )
    .await;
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
        vec![(id, false)]
    );
}
