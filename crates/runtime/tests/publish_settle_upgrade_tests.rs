//! R6 / B1, the v0.10.4 upgrade story end to end on SQLite.
//!
//! A database at v0.10.4's schema (migrations 0001–0007, byte-identical to
//! v0.10.4's) holds yesterday's remote-mode record, driven with v0.10.4's own
//! statements (copied from `git show v0.10.4:crates/storage/src/repo/…`) to
//! `failed` with `remote_timeout`: its PUT timed out, whether it landed is
//! unknown. The upgrade (0008–0011) makes it failed-unknown. The next publish
//! run settles it before today's selection, looking for a file at its
//! report's path at HEAD:
//! - there → `published_remote`, its articles published and kept out of
//!   today's report;
//! - absent → `remote_write_absent`, its articles in today's report.

mod common;

use std::borrow::Cow;
use std::num::NonZeroU32;
use std::sync::Arc;

use rss_ai_news_config::RetentionPolicy;
use rss_ai_news_publish::{GitHubTarget, GitHubTargetConfig, LocalFsTarget, PublishTarget};
use rss_ai_news_runtime::{
    PublishFlow, PublishFreezeOptions, PublishFreezeStatus, PublishInitOptions, PublishInitOutcome,
};
use rss_ai_news_storage::{StoragePool, build_sqlite_pool, run_migrations};
use sqlx::SqlitePool;
use time::{Duration, OffsetDateTime};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{app_config, publish_deps, seed_ai_succeeded_article};

// ── v0.10.4 statements (verbatim) ─────────────────────────────────────

const V0104_CREATE_IF_NEW_SQL: &str = r#"
INSERT INTO publish_records (
    idempotency_key, category_key, report_date, target_timezone,
    render_version, selection_policy_version, remote_target
)
VALUES ($1, $2, $3, $4, $5, $6, $7)
ON CONFLICT(idempotency_key) DO NOTHING
RETURNING id
"#;

const V0104_CLAIM_PUBLISH_SQLITE_SQL: &str = r#"
UPDATE publish_records
SET lease_owner = $1, lease_expires_at = $2,
    attempt_count = attempt_count + 1, updated_at = $3
WHERE id IN (
    SELECT id FROM publish_records
    WHERE state = $4
      AND (lease_expires_at IS NULL OR lease_expires_at < $5)
      AND attempt_count < $6
    ORDER BY id ASC
    LIMIT $7
)
RETURNING id, idempotency_key, category_key, report_date, target_timezone,
          render_version, selection_policy_version, state, remote_target,
          attempt_count
"#;

/// v0.10.4 `publish_item.rs`.
const V0104_FREEZE_PUBLISH_RECORD_SQL: &str = r#"
UPDATE publish_records
SET state = 'snapshot_frozen',
    snapshot_frozen_at = $1,
    lease_owner = NULL,
    lease_expires_at = NULL,
    last_error = NULL,
    last_error_kind = NULL,
    updated_at = $2
WHERE id = $3 AND lease_owner = $4 AND state = 'pending'
"#;

/// v0.10.4 `publish_item.rs`.
const V0104_INSERT_PUBLISH_ITEM_SQL: &str = r#"
INSERT INTO publish_items (
    publish_record_id, position, article_id, article_ai_result_id,
    frozen_title, frozen_summary, frozen_tags_json, frozen_score,
    frozen_canonical_link, frozen_source_display_name
)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
RETURNING id
"#;

const V0104_ADVANCE_RENDERED_SQL: &str = "UPDATE publish_records SET state = $1, rendered_at = $2, local_path = COALESCE($3, local_path), remote_target = COALESCE($4, remote_target), commit_sha = COALESCE($5, commit_sha), lease_owner = NULL, lease_expires_at = NULL, last_error = NULL, last_error_kind = NULL, updated_at = $6 WHERE id = $7 AND lease_owner = $8 AND state = $9";
const V0104_ADVANCE_LOCAL_SQL: &str = "UPDATE publish_records SET state = $1, local_stored_at = $2, local_path = COALESCE($3, local_path), remote_target = COALESCE($4, remote_target), commit_sha = COALESCE($5, commit_sha), lease_owner = NULL, lease_expires_at = NULL, last_error = NULL, last_error_kind = NULL, updated_at = $6 WHERE id = $7 AND lease_owner = $8 AND state = $9";

const V0104_RELEASE_PUBLISH_RETRYABLE_FAILURE_SQL: &str = r#"
UPDATE publish_records
SET state = CASE WHEN attempt_count >= $1 THEN 'failed' ELSE state END,
    lease_owner = NULL, lease_expires_at = NULL,
    last_error = $2, last_error_kind = $3, updated_at = $4
WHERE id = $5 AND lease_owner = $6
RETURNING state
"#;

// ── fixture ───────────────────────────────────────────────────────────

fn date_of(at: OffsetDateTime) -> String {
    let date = at.date();
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

/// A file database at v0.10.4's schema.
async fn v0104_pool() -> (std::path::PathBuf, SqlitePool) {
    let dir = std::env::temp_dir().join(format!(
        "rss-ai-news-settle-upgrade-{}-{}",
        std::process::id(),
        OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let pool = build_sqlite_pool(&dir.join("test.sqlite"), 4, 5_000)
        .await
        .unwrap();
    let mut migrator = sqlx::migrate!("../../migrations/sqlite");
    migrator.migrations = Cow::Owned(
        migrator
            .iter()
            .filter(|migration| migration.version <= 7)
            .cloned()
            .collect(),
    );
    migrator.run(&pool).await.unwrap();
    (dir, pool)
}

async fn rule(pool: &SqlitePool, kind: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO rule_versions (kind, version_tag, description, payload_sha256, status) \
         VALUES (?, ?, 'upgrade', ?, 'superseded') RETURNING id",
    )
    .bind(kind)
    .bind(format!("upgrade-{kind}"))
    .bind(format!("sha-upgrade-{kind}"))
    .fetch_one(pool)
    .await
    .unwrap()
}

/// v0.10.4 claim of `id` in `state`.
async fn claim(pool: &SqlitePool, id: i64, state: &str, at: OffsetDateTime) {
    let claimed: Vec<i64> = sqlx::query_scalar(V0104_CLAIM_PUBLISH_SQLITE_SQL)
        .bind("v0104-worker")
        .bind(at + Duration::minutes(5))
        .bind(at)
        .bind(state)
        .bind(at)
        .bind(4_i64)
        .bind(1_i64)
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(claimed, vec![id], "{state}");
}

async fn advance(
    pool: &SqlitePool,
    sql: &'static str,
    id: i64,
    from: &str,
    to: &str,
    at: OffsetDateTime,
) {
    let affected = sqlx::query(sql)
        .bind(to)
        .bind(at)
        .bind(Some("/data/reports/ai.md"))
        .bind(None::<String>)
        .bind(None::<String>)
        .bind(at)
        .bind(id)
        .bind("v0104-worker")
        .bind(from)
        .execute(pool)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(affected, 1, "{from} -> {to}");
}

/// Yesterday's remote-mode record of category `ai`, its snapshot holding
/// `article`, driven by v0.10.4 to `failed` / `remote_timeout`. Returns the
/// record id and its report date.
async fn v0104_timed_out_record(
    pool: &SqlitePool,
    render: i64,
    policy: i64,
    article: (i64, i64),
) -> (i64, String) {
    let now = OffsetDateTime::now_utc();
    let report_date = date_of(now - Duration::days(1));
    let id: i64 = sqlx::query_scalar(V0104_CREATE_IF_NEW_SQL)
        .bind(format!("ai-{report_date}-v{render}"))
        .bind("ai")
        .bind(&report_date)
        .bind("UTC")
        .bind(render)
        .bind(policy)
        .bind("owner/repo:main")
        .fetch_one(pool)
        .await
        .unwrap();
    claim(pool, id, "pending", now).await;
    let frozen = sqlx::query(V0104_FREEZE_PUBLISH_RECORD_SQL)
        .bind(now)
        .bind(now)
        .bind(id)
        .bind("v0104-worker")
        .execute(pool)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(frozen, 1);
    let (article_id, ai_id) = article;
    sqlx::query_scalar::<_, i64>(V0104_INSERT_PUBLISH_ITEM_SQL)
        .bind(id)
        .bind(1_i64)
        .bind(article_id)
        .bind(ai_id)
        .bind("Yesterday")
        .bind("summary")
        .bind("[\"ai\"]")
        .bind(90_i32)
        .bind("https://example.com/yesterday")
        .bind("Source")
        .fetch_one(pool)
        .await
        .unwrap();
    claim(pool, id, "snapshot_frozen", now).await;
    advance(
        pool,
        V0104_ADVANCE_RENDERED_SQL,
        id,
        "snapshot_frozen",
        "rendered",
        now,
    )
    .await;
    claim(pool, id, "rendered", now).await;
    advance(
        pool,
        V0104_ADVANCE_LOCAL_SQL,
        id,
        "rendered",
        "stored_local",
        now,
    )
    .await;
    claim(pool, id, "stored_local", now).await;
    let state: String = sqlx::query_scalar(V0104_RELEASE_PUBLISH_RETRYABLE_FAILURE_SQL)
        .bind(4_i64)
        .bind("github request timed out")
        .bind("remote_timeout")
        .bind(now)
        .bind(id)
        .bind("v0104-worker")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(state, "failed", "v0.10.4 exhausted its shared budget");
    (id, report_date)
}

fn github(server: &MockServer) -> Arc<dyn PublishTarget> {
    Arc::new(
        GitHubTarget::with_base_uri(
            GitHubTargetConfig {
                token: rss_ai_news_domain::SecretString::from("upgrade-token"),
                owner: "owner".to_string(),
                repo: "repo".to_string(),
                branch: "main".to_string(),
                path_prefix: "reports".to_string(),
                commit_message_prefix: "auto: publish".to_string(),
            },
            &server.uri(),
        )
        .unwrap(),
    )
}

/// One upgrade story: `report_there` says whether yesterday's report file
/// exists at HEAD. Returns (yesterday's record state, kind, its article's
/// state, whether today's snapshot holds that article, today's snapshot).
async fn upgrade_story(report_there: bool) -> (String, Option<String>, String, bool, Vec<i64>) {
    let (_dir, pool) = v0104_pool().await;
    let render = rule(&pool, "render").await;
    let policy = rule(&pool, "selection_policy").await;
    let yesterday_article =
        seed_ai_succeeded_article(&pool, "ai", "upgrade-old", "Old", "body", "summary", 90, 1)
            .await;
    let (old, old_date) = v0104_timed_out_record(&pool, render, policy, yesterday_article).await;

    // The upgrade.
    run_migrations(&StoragePool::Sqlite(pool.clone()))
        .await
        .unwrap();
    let kind: Option<String> =
        sqlx::query_scalar("SELECT last_error_kind FROM publish_records WHERE id = ?")
            .bind(old)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        kind.as_deref(),
        Some("remote_write_unverified"),
        "failed-unknown"
    );

    // GitHub: HEAD, and yesterday's report at its path there (or not).
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "head" }
        })))
        .mount(&server)
        .await;
    let compact = old_date.replace('-', "");
    let old_path = format!(
        "/repos/owner/repo/contents/reports/AI/{}/{compact}.md",
        &compact[..4]
    );
    let answer = if report_there {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({ "sha": "old-bytes" }))
    } else {
        ResponseTemplate::new(404).set_body_json(serde_json::json!({ "message": "Not Found" }))
    };
    Mock::given(method("GET"))
        .and(path(old_path))
        .and(query_param("ref", "head"))
        .respond_with(answer)
        .expect(1)
        .mount(&server)
        .await;

    // The next publish run: today's record, a fresh article, the freeze.
    let today_article =
        seed_ai_succeeded_article(&pool, "ai", "upgrade-new", "New", "body", "summary", 90, 1)
            .await;
    let mut app = app_config(RetentionPolicy::Always, 1);
    app.retry.publish_max_attempts = 3;
    let flow = PublishFlow::new(Arc::new(publish_deps(
        pool.clone(),
        Arc::new(app),
        Arc::new(LocalFsTarget::new(std::env::temp_dir())),
        Some(github(&server)),
    )));
    let PublishInitOutcome::Created {
        publish_record_id: today,
    } = flow
        .init(PublishInitOptions {
            category_key: "ai".to_string(),
            report_date: date_of(OffsetDateTime::now_utc()),
            target_timezone: "UTC".to_string(),
            render_version: render,
            selection_policy_version: policy,
            remote_target: Some("owner/repo:main".to_string()),
        })
        .await
        .unwrap()
    else {
        panic!("today's record is new");
    };
    let frozen = flow
        .freeze_record(
            today,
            PublishFreezeOptions {
                category_key: "ai".to_string(),
                max_items: NonZeroU32::new(50).unwrap(),
                min_importance_score: rss_ai_news_domain::Score0To100::try_new(0).unwrap(),
                include_unscored: true,
                ai_enabled: true,
                candidate_window_hours: 48,
                excerpt_max_chars: 240,
                path_template: None,
            },
        )
        .await;
    assert_eq!(frozen.status, PublishFreezeStatus::Frozen);
    server.verify().await;

    let (state, kind): (String, Option<String>) =
        sqlx::query_as("SELECT state, last_error_kind FROM publish_records WHERE id = ?")
            .bind(old)
            .fetch_one(&pool)
            .await
            .unwrap();
    let article_state: String = sqlx::query_scalar("SELECT state FROM articles WHERE id = ?")
        .bind(yesterday_article.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    let snapshot: Vec<i64> = sqlx::query_scalar(
        "SELECT article_id FROM publish_items WHERE publish_record_id = ? ORDER BY article_id",
    )
    .bind(today)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(snapshot.contains(&today_article.0), "today's own article");
    let holds_old = snapshot.contains(&yesterday_article.0);
    (state, kind, article_state, holds_old, snapshot)
}

/// Yesterday's report is at HEAD: settled as found; its article is
/// published and does not appear in today's report.
#[tokio::test]
async fn upgraded_timed_out_record_whose_report_exists_is_settled_found() {
    let (state, kind, article_state, holds_old, snapshot) = upgrade_story(true).await;
    assert_eq!((state.as_str(), kind), ("published_remote", None));
    assert_eq!(article_state, "published");
    assert!(!holds_old, "{snapshot:?}");
}

/// Yesterday's report is absent: settled as absent; its article appears in
/// today's report.
#[tokio::test]
async fn upgraded_timed_out_record_whose_report_is_absent_releases_its_articles() {
    let (state, kind, article_state, holds_old, snapshot) = upgrade_story(false).await;
    assert_eq!(
        (state.as_str(), kind.as_deref()),
        ("failed", Some("remote_write_absent"))
    );
    assert_eq!(article_state, "ready_for_publish");
    assert!(holds_old, "{snapshot:?}");
}
