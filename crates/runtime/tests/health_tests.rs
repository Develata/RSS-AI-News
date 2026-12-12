use std::num::NonZeroU32;
use std::sync::Arc;

use rss_ai_news_config::{
    AiConfig, AiRateLimitConfig, AppConfig, ArtifactConfig, CategoryConfig, DatabaseConfig,
    DatabaseDriver, DedupConfig, DoctorConfig, EnvConfig, ExtractorConfig, HttpConfig, LeaseConfig,
    LoadedConfig, ObservabilityConfig, PublishConfig, RetentionPolicy, RetryConfig, RuntimeConfig,
};
use rss_ai_news_domain::Score0To100;
use rss_ai_news_observability::health::{CheckOutcome, HealthCheck};
use rss_ai_news_runtime::doctor::health::{
    config_check::ConfigCheck, db_check::DatabaseConnectivityCheck, disk_check::DiskSpaceCheck,
    github_check::GitHubPingCheck, migration_check::MigrationVersionCheck,
    openai_check::OpenAiPingCheck, pending_backlog_check::PendingBacklogCheck,
    silent_source_check::SilentSourceCheck, stuck_reindex_check::StuckReindexCheck,
};
use rss_ai_news_storage::StoragePool;
use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};
use tempfile::TempDir;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[tokio::test]
async fn config_check_reports_ok() {
    let check = ConfigCheck::new(Arc::new(loaded_config()));
    assert!(matches!(check.run().await, CheckOutcome::Ok(_)));
}

#[tokio::test]
async fn database_check_reports_ok() {
    let pool = memory_pool().await;
    // W11-P4-C2：health check 入口接 StoragePool
    let check = DatabaseConnectivityCheck::new(StoragePool::Sqlite(pool));
    assert!(matches!(check.run().await, CheckOutcome::Ok(_)));
}

#[tokio::test]
async fn database_check_reports_fail_for_closed_pool() {
    let pool = memory_pool().await;
    pool.close().await;
    let check = DatabaseConnectivityCheck::new(StoragePool::Sqlite(pool));
    assert!(matches!(check.run().await, CheckOutcome::Fail(_)));
}

#[tokio::test]
async fn migration_check_reports_ok_when_migration_table_has_version() {
    let pool = memory_pool().await;
    rss_ai_news_storage::run_migrations(&StoragePool::Sqlite(pool.clone()))
        .await
        .expect("apply migrations");

    let check = MigrationVersionCheck::new(StoragePool::Sqlite(pool));
    assert!(matches!(check.run().await, CheckOutcome::Ok(_)));
}

#[tokio::test]
async fn openai_check_reports_ok_for_chat_completion_shape() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}}]
        })))
        .mount(&server)
        .await;

    let check = OpenAiPingCheck::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        Some(server.uri()),
        Some("sk-test".into()),
        "gpt-test".to_string(),
        true,
    );
    assert!(matches!(check.run().await, CheckOutcome::Ok(_)));
}

/// The probe carries the configured `reasoning_effort`, so an endpoint that
/// rejects the field fails `doctor` the way it would fail `ai-run`.
#[tokio::test]
async fn openai_check_sends_reasoning_effort_only_when_configured() {
    use rss_ai_news_domain::dto::ai::ReasoningEffort;

    let server = MockServer::start().await;
    // Accepts requests without the field, rejects any that carry it.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({"reasoning_effort": "low"}),
        ))
        .respond_with(ResponseTemplate::new(400))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}}]
        })))
        .with_priority(2)
        .mount(&server)
        .await;

    let check = |effort| {
        OpenAiPingCheck::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            Some(server.uri()),
            Some("sk-test".into()),
            "gpt-test".to_string(),
            true,
        )
        .with_reasoning_effort(effort)
    };
    assert!(matches!(check(None).run().await, CheckOutcome::Ok(_)));
    assert!(matches!(
        check(Some(ReasoningEffort::Low)).run().await,
        CheckOutcome::Fail(_)
    ));

    let requests = server.received_requests().await.expect("recorded requests");
    let bodies: Vec<serde_json::Value> = requests
        .iter()
        .map(|request| serde_json::from_slice(&request.body).expect("json body"))
        .collect();
    assert!(bodies[0].get("reasoning_effort").is_none());
    assert_eq!(bodies[1]["reasoning_effort"], "low");
}

#[tokio::test]
async fn openai_check_reports_fail_for_unauthorized() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    let check = OpenAiPingCheck::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        Some(server.uri()),
        Some("sk-test".into()),
        "gpt-test".to_string(),
        true,
    );
    assert!(matches!(check.run().await, CheckOutcome::Fail(_)));
}

#[tokio::test]
async fn github_check_reports_warn_without_token() {
    let check = GitHubPingCheck::new(reqwest::Client::builder().no_proxy().build().unwrap(), None);
    assert!(matches!(check.run().await, CheckOutcome::Warn(_)));
}

#[tokio::test]
async fn disk_check_reports_ok_for_tempdir() {
    let temp = TempDir::new().expect("temp dir");
    let check = DiskSpaceCheck::new(temp.path().to_path_buf(), 1);
    assert!(matches!(check.run().await, CheckOutcome::Ok(_)));
}

#[tokio::test]
async fn disk_check_reports_fail_when_minimum_is_impossible() {
    let temp = TempDir::new().expect("temp dir");
    let check = DiskSpaceCheck::new(temp.path().to_path_buf(), u64::MAX);
    assert!(matches!(check.run().await, CheckOutcome::Fail(_)));
}

// ── 3am liveness checks ────────────────────────────────────────
// 用最小表 + 固定远古/远未来时间戳（年份前缀主导 RFC3339 字典序比较），
// 与本文件既有 minimal-table 风格一致，免迁移/外键铺设。

#[tokio::test]
async fn shallow_lease_checks_compare_sqlite_instants_across_offsets() {
    use rss_ai_news_runtime::doctor::health::lease_check::ExpiredLeaseCheck;
    use time::{Duration, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

    let pool = memory_pool().await;
    create_reindex_jobs_table(&pool).await;
    sqlx::query("CREATE TABLE article_ai_results (state TEXT, lease_expires_at TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO article_ai_results(state) VALUES ('running')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO reindex_jobs(state,created_at) VALUES ('running',CURRENT_TIMESTAMP)")
        .execute(&pool)
        .await
        .unwrap();
    let storage = StoragePool::Sqlite(pool.clone());
    let ai = ExpiredLeaseCheck::new(storage.clone());
    let reindex = StuckReindexCheck::new(storage, 3600);
    let now = OffsetDateTime::now_utc();
    for (delta, offset, expected) in [(1, -4, "ok"), (-1, 4, "warn")] {
        let deadline = (now + Duration::hours(delta))
            .to_offset(UtcOffset::from_hms(offset, 0, 0).unwrap())
            .format(&Rfc3339)
            .unwrap();
        sqlx::query("UPDATE article_ai_results SET lease_expires_at=?")
            .bind(&deadline)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE reindex_jobs SET lease_expires_at=?")
            .bind(&deadline)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(ai.run().await.status(), expected);
        assert_eq!(reindex.run().await.status(), expected);
    }
}

#[tokio::test]
async fn stuck_reindex_check_warns_on_expired_running_and_stale_pending() {
    let pool = memory_pool().await;
    create_reindex_jobs_table(&pool).await;
    sqlx::query(
        "INSERT INTO reindex_jobs (state, lease_expires_at, created_at) VALUES ('running', '2000-01-01T00:00:00Z', '2000-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .expect("seed running");
    sqlx::query(
        "INSERT INTO reindex_jobs (state, lease_expires_at, created_at) VALUES ('pending', NULL, '2000-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .expect("seed pending");
    let check = StuckReindexCheck::new(StoragePool::Sqlite(pool), 3600);
    assert!(matches!(check.run().await, CheckOutcome::Warn(_)));
}

#[tokio::test]
async fn stuck_reindex_check_ok_when_lease_valid_and_pending_fresh() {
    let pool = memory_pool().await;
    create_reindex_jobs_table(&pool).await;
    sqlx::query(
        "INSERT INTO reindex_jobs (state, lease_expires_at, created_at) VALUES ('running', '2999-01-01T00:00:00Z', '2999-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .expect("seed running");
    sqlx::query(
        "INSERT INTO reindex_jobs (state, lease_expires_at, created_at) VALUES ('pending', NULL, '2999-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .expect("seed pending");
    let check = StuckReindexCheck::new(StoragePool::Sqlite(pool), 3600);
    assert!(matches!(check.run().await, CheckOutcome::Ok(_)));
}

#[tokio::test]
async fn silent_source_check_warns_on_stale_and_failing_active_sources() {
    let pool = memory_pool().await;
    create_feed_sources_table(&pool).await;
    sqlx::query(
        "INSERT INTO feed_sources (status, last_success_at, consecutive_failures) VALUES ('active', '2000-01-01T00:00:00Z', 0)",
    )
    .execute(&pool)
    .await
    .expect("seed stale");
    sqlx::query(
        "INSERT INTO feed_sources (status, last_success_at, consecutive_failures) VALUES ('active', NULL, 20)",
    )
    .execute(&pool)
    .await
    .expect("seed failing");
    let check = SilentSourceCheck::new(StoragePool::Sqlite(pool), 3600, 5);
    assert!(matches!(check.run().await, CheckOutcome::Warn(_)));
}

#[tokio::test]
async fn silent_source_check_ok_for_recent_active_and_ignores_paused() {
    let pool = memory_pool().await;
    create_feed_sources_table(&pool).await;
    // active 且最近成功 → 健康。
    sqlx::query(
        "INSERT INTO feed_sources (status, last_success_at, consecutive_failures) VALUES ('active', '2999-01-01T00:00:00Z', 0)",
    )
    .execute(&pool)
    .await
    .expect("seed recent");
    // paused 即使很久没成功 + 高失败计数也不计（仅看 active）。
    sqlx::query(
        "INSERT INTO feed_sources (status, last_success_at, consecutive_failures) VALUES ('paused', '2000-01-01T00:00:00Z', 99)",
    )
    .execute(&pool)
    .await
    .expect("seed paused");
    // 刚加入、尚未成功的 active source（created_at 新）不应误报——COALESCE 回落
    // 到 created_at，新创建时间不早于阈值。
    sqlx::query(
        "INSERT INTO feed_sources (status, last_success_at, consecutive_failures, created_at) VALUES ('active', NULL, 0, '2999-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .expect("seed fresh never-succeeded");
    let check = SilentSourceCheck::new(StoragePool::Sqlite(pool), 3600, 5);
    assert!(matches!(check.run().await, CheckOutcome::Ok(_)));
}

#[tokio::test]
async fn silent_source_check_warns_on_never_succeeded_old_active_source() {
    // codex P2 回归：从未成功（last_success_at NULL）+ 失败计数为 0 + 创建已久的
    // active source（建后调度/worker 停摆），必须按 created_at 计龄报静默——
    // 此前 `last_success_at IS NOT NULL` 谓词会漏掉这个核心 liveness 场景。
    let pool = memory_pool().await;
    create_feed_sources_table(&pool).await;
    sqlx::query(
        "INSERT INTO feed_sources (status, last_success_at, consecutive_failures, created_at) VALUES ('active', NULL, 0, '2000-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .expect("seed never-succeeded old");
    let check = SilentSourceCheck::new(StoragePool::Sqlite(pool), 3600, 5);
    assert!(matches!(check.run().await, CheckOutcome::Warn(_)));
}

#[tokio::test]
async fn pending_backlog_check_warns_when_ai_queue_exceeds_threshold() {
    let pool = memory_pool().await;
    create_backlog_tables(&pool).await;
    for _ in 0..3 {
        sqlx::query("INSERT INTO article_ai_results (state) VALUES ('pending')")
            .execute(&pool)
            .await
            .expect("seed pending ai");
    }
    let check = PendingBacklogCheck::new(StoragePool::Sqlite(pool), 3);
    assert!(matches!(check.run().await, CheckOutcome::Warn(_)));
}

#[tokio::test]
async fn pending_backlog_check_ok_below_threshold() {
    let pool = memory_pool().await;
    create_backlog_tables(&pool).await;
    sqlx::query("INSERT INTO feed_entries (state) VALUES ('pending_fetch')")
        .execute(&pool)
        .await
        .expect("seed fetch");
    sqlx::query("INSERT INTO article_ai_results (state) VALUES ('succeeded')")
        .execute(&pool)
        .await
        .expect("seed succeeded");
    let check = PendingBacklogCheck::new(StoragePool::Sqlite(pool), 100);
    assert!(matches!(check.run().await, CheckOutcome::Ok(_)));
}

async fn create_reindex_jobs_table(pool: &SqlitePool) {
    sqlx::query(
        "CREATE TABLE reindex_jobs (id INTEGER PRIMARY KEY, state TEXT NOT NULL, lease_expires_at TEXT, created_at TEXT NOT NULL)",
    )
    .execute(pool)
    .await
    .expect("create reindex_jobs");
}

async fn create_feed_sources_table(pool: &SqlitePool) {
    sqlx::query(
        "CREATE TABLE feed_sources (id INTEGER PRIMARY KEY, status TEXT NOT NULL, last_success_at TEXT, consecutive_failures INTEGER NOT NULL DEFAULT 0, created_at TEXT)",
    )
    .execute(pool)
    .await
    .expect("create feed_sources");
}

async fn create_backlog_tables(pool: &SqlitePool) {
    sqlx::query("CREATE TABLE feed_entries (id INTEGER PRIMARY KEY, state TEXT NOT NULL)")
        .execute(pool)
        .await
        .expect("create feed_entries");
    sqlx::query("CREATE TABLE article_ai_results (id INTEGER PRIMARY KEY, state TEXT NOT NULL)")
        .execute(pool)
        .await
        .expect("create article_ai_results");
}

async fn memory_pool() -> SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("memory sqlite pool")
}

fn loaded_config() -> LoadedConfig {
    LoadedConfig {
        env: EnvConfig::default(),
        app: app_config(),
        categories: Vec::<CategoryConfig>::new(),
        source_secrets: rss_ai_news_config::SourceSecrets::default(),
        config_sha256: "sha".to_string(),
        cli_overrides: Default::default(),
        decision: Default::default(),
    }
}

fn app_config() -> AppConfig {
    AppConfig {
        schema_version: "1".to_string(),
        database: DatabaseConfig {
            driver: DatabaseDriver::Sqlite,
            sqlite_path: "test.sqlite".into(),
            max_connections: 1,
            busy_timeout_ms: 1000,
        },
        http: HttpConfig {
            user_agent: "test".to_string(),
            timeout_seconds: 1,
            max_retries: 0,
            retry_backoff_base_ms: 1,
            concurrent_feeds: 1,
            concurrent_fetches: 1,
        },
        ai: AiConfig {
            enabled: false,
            model: "gpt-test".to_string(),
            fallback_models: Vec::new(),
            max_tokens: 1,
            temperature: 0.0,
            reasoning_effort: None,
            request_timeout_seconds: 1,
            max_input_chars: 1024,
            rate_limit: AiRateLimitConfig {
                requests_per_minute: 60,
                tokens_per_minute: 0,
            },
        },
        publish: PublishConfig {
            target_timezone: "Asia/Shanghai".to_string(),
            github_owner: String::new(),
            github_repo: String::new(),
            github_branch: "main".to_string(),
            github_path_prefix: "archive".to_string(),
            local_output_dir: "output".into(),
            template: rss_ai_news_config::PublishTemplateConfig::default(),
            include_unscored: false,
            max_items_per_report: NonZeroU32::new(30).expect("test default non-zero"),
            min_importance_score: Score0To100::try_new(30).expect("test default in range"),
            stale_snapshot_hours: None,
            candidate_window_days: 0,
            candidate_window_hours: 48,
        },
        dedup: DedupConfig {
            enable_link_dedup: true,
            enable_content_dedup: true,
            link_normalizer_version: "1".to_string(),
        },
        extractor: ExtractorConfig {
            strategy_order: vec!["summary_fallback".to_string()],
            max_body_bytes: 1024,
            feed_max_body_bytes: None,
            min_body_chars: 1,
        },
        lease: LeaseConfig {
            fetch_duration_seconds: 30,
            ai_duration_seconds: 30,
            publish_duration_seconds: 30,
            reclaim_interval_seconds: 30,
        },
        retry: RetryConfig {
            feed_entry_max_attempts: 1,
            ai_max_attempts: 1,
            publish_max_attempts: 1,
        },
        runtime: RuntimeConfig::default(),
        artifact: ArtifactConfig {
            retention_policy: RetentionPolicy::Off,
            sample_rate: 1.0,
            inline_threshold_bytes: 1024,
            file_storage_dir: "artifacts".into(),
            ttl_days: 30,
        },
        observability: ObservabilityConfig {
            log_level: "info".to_string(),
            log_format: "pretty".to_string(),
            log_file: String::new(),
            enable_metrics: false,
            metrics_bind: "127.0.0.1:9090".to_string(),
        },
        doctor: DoctorConfig::default(),
    }
}

#[tokio::test]
async fn migration_check_rejects_incomplete_history() {
    let pool = memory_pool().await;
    sqlx::query("CREATE TABLE _sqlx_migrations (version INTEGER PRIMARY KEY, checksum BLOB NOT NULL, success BOOLEAN NOT NULL)")
        .execute(&pool).await.expect("create migrations");
    sqlx::query("INSERT INTO _sqlx_migrations VALUES (1, X'00', 1)")
        .execute(&pool)
        .await
        .expect("seed incomplete history");
    let check = MigrationVersionCheck::new(StoragePool::Sqlite(pool));
    assert!(matches!(check.run().await, CheckOutcome::Fail(_)));
}

#[tokio::test]
async fn config_check_reports_missing_required_credentials() {
    let mut loaded = loaded_config();
    loaded.app.ai.enabled = true;
    let check = ConfigCheck::new(Arc::new(loaded));
    assert!(matches!(check.run().await, CheckOutcome::Fail(_)));
}

#[tokio::test]
async fn openai_check_rejects_oversized_success_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [], "padding": "x".repeat(65537)
        })))
        .mount(&server)
        .await;
    let check = OpenAiPingCheck::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        Some(server.uri()),
        Some("sk-test".into()),
        "test".into(),
        true,
    );
    let outcome = check.run().await;
    assert!(matches!(outcome, CheckOutcome::Fail(_)), "{outcome:?}");
    assert!(outcome.message().contains("65536"));
}

#[tokio::test]
async fn rsshub_check_does_not_expose_url_secrets_in_connection_errors() {
    // Port zero cannot host a listening service.
    let check = rss_ai_news_runtime::doctor::health::rsshub_check::RsshubPingCheck::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        Some("http://private-user:private-pass@127.0.0.1:0/?key=private-key".into()),
    );
    let outcome = check.run().await;
    assert!(matches!(outcome, CheckOutcome::Fail(_)));
    assert!(!outcome.message().contains("private-"), "{outcome:?}");
}

#[tokio::test]
async fn migration_check_rejects_checksum_drift() {
    let pool = memory_pool().await;
    rss_ai_news_storage::run_migrations(&StoragePool::Sqlite(pool.clone()))
        .await
        .expect("apply migrations");
    sqlx::query("UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = (SELECT MAX(version) FROM _sqlx_migrations)")
        .execute(&pool).await.expect("corrupt checksum");
    let check = MigrationVersionCheck::new(StoragePool::Sqlite(pool));
    let outcome = check.run().await;
    assert!(matches!(outcome, CheckOutcome::Fail(_)));
    assert!(outcome.message().contains("checksum mismatch"));
}
