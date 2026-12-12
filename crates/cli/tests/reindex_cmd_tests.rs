use std::fs;

use clap::Parser;
use rss_ai_news_cli::{
    args::{Cli, Command},
    commands::{
        backfill::{self, BackfillCommandSummary},
        reindex::{self, ReindexMode},
    },
};
use rss_ai_news_storage::{StoragePool, build_sqlite_pool, run_migrations};
use tempfile::TempDir;

#[tokio::test]
async fn reindex_dry_run_preserves_config_and_all_database_tables() {
    let (_temp, cli) = fixture();
    let pool = build_sqlite_pool(cli.db_path.as_ref().unwrap(), 1, 5_000)
        .await
        .unwrap();
    run_migrations(&StoragePool::Sqlite(pool.clone()))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO rule_versions (kind, version_tag, description, payload_sha256) \
         VALUES ('config', 'previous', 'previous config', 'previous-sha')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before: i64 = sqlx::query_scalar("PRAGMA data_version")
        .fetch_one(&pool)
        .await
        .unwrap();
    let Command::Reindex(args) = &cli.command else {
        unreachable!()
    };

    let summary = reindex::run(&cli, args).await.unwrap();

    assert_eq!(summary.mode, ReindexMode::DryRun);
    assert_eq!(summary.per_target.len(), 3);
    let after: i64 = sqlx::query_scalar("PRAGMA data_version")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        before, after,
        "dry-run must not commit any database changes"
    );
    let active: String = sqlx::query_scalar(
        "SELECT payload_sha256 FROM rule_versions WHERE kind = 'config' AND status = 'active'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, "previous-sha");
    pool.close().await;
}

#[tokio::test]
async fn reindex_dry_run_does_not_create_missing_database() {
    let (_temp, cli) = fixture();
    let Command::Reindex(args) = &cli.command else {
        unreachable!()
    };
    assert!(reindex::run(&cli, args).await.is_err());
    assert!(!cli.db_path.as_ref().unwrap().exists());
}

#[tokio::test]
async fn reindex_dry_run_does_not_apply_pending_migrations() {
    let (_temp, cli) = fixture();
    let pool = build_sqlite_pool(cli.db_path.as_ref().unwrap(), 1, 5_000)
        .await
        .unwrap();
    let Command::Reindex(args) = &cli.command else {
        unreachable!()
    };
    assert!(reindex::run(&cli, args).await.is_err());
    let table_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(table_count, 0, "dry-run must not migrate an empty database");
    pool.close().await;
}

#[tokio::test]
async fn global_dry_run_does_not_create_database_for_reindex() {
    let (_temp, mut cli) = fixture();
    cli.dry_run = true;
    let Command::Reindex(args) = &mut cli.command else {
        unreachable!()
    };
    args.dry_run = false;
    let Command::Reindex(args) = &cli.command else {
        unreachable!()
    };
    assert!(reindex::run(&cli, args).await.is_err());
    assert!(!cli.db_path.as_ref().unwrap().exists());
}

#[tokio::test]
async fn reindex_abort_with_dry_run_is_rejected_before_opening_storage() {
    let (_temp, mut cli) = fixture();
    let Command::Reindex(args) = &mut cli.command else {
        unreachable!()
    };
    args.target = None;
    args.abort = Some("1".to_owned());
    let Command::Reindex(args) = &cli.command else {
        unreachable!()
    };
    let error = reindex::run(&cli, args).await.unwrap_err();
    assert_eq!(error.exit_code(), rss_ai_news_cli::ExitCode::UserError);
    assert!(
        error
            .to_string()
            .contains("cannot be combined with --dry-run")
    );
    assert!(!cli.db_path.as_ref().unwrap().exists());
}

#[tokio::test]
async fn reindex_category_filter_cannot_archive_unselected_categories() {
    let (_temp, mut cli) = fixture();
    let pool = build_sqlite_pool(cli.db_path.as_ref().unwrap(), 1, 5_000)
        .await
        .unwrap();
    run_migrations(&StoragePool::Sqlite(pool.clone()))
        .await
        .unwrap();
    sqlx::query("INSERT INTO rule_versions(kind, version_tag, description, payload_sha256) VALUES('config', 'seed', 'seed', 'seed')")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO feed_sources(category_key, source_key, display_name, feed_url, feed_kind, config_version) VALUES('other', 'fixture', 'Other', 'https://example.test/other.xml', 'rss', 1)")
        .execute(&pool).await.unwrap();
    fs::write(
        cli.config_dir.join("categories/other.toml"),
        fs::read_to_string(cli.config_dir.join("categories/test.toml"))
            .unwrap()
            .replace("key = \"test\"", "key = \"other\""),
    )
    .unwrap();
    cli.category = Some("test".into());
    let Command::Reindex(args) = &mut cli.command else {
        unreachable!()
    };
    args.target = Some(rss_ai_news_cli::args::ReindexTarget::Categories);
    args.dry_run = false;
    let args = args.clone();
    let result = reindex::run(&cli, &args).await;
    let state: String =
        sqlx::query_scalar("SELECT status FROM feed_sources WHERE category_key = 'other'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        state, "active",
        "a category filter must never archive unrelated sources"
    );
    let error = result.expect_err("reindex upgrades global rules and must reject category filters");
    assert_eq!(error.exit_code().as_i32(), 2);
    assert!(error.display_user().contains("--category"));
    pool.close().await;
}

#[tokio::test]
async fn reindex_rejects_filtered_global_targets_before_opening_storage() {
    let (_temp, mut cli) = fixture();
    cli.category = Some("test".into());
    for target in [
        rss_ai_news_cli::args::ReindexTarget::LinkHash,
        rss_ai_news_cli::args::ReindexTarget::ContentHash,
        rss_ai_news_cli::args::ReindexTarget::All,
    ] {
        let Command::Reindex(args) = &mut cli.command else {
            unreachable!()
        };
        args.target = Some(target);
        let args = args.clone();
        let error = reindex::run(&cli, &args)
            .await
            .expect_err("global reindex cannot be filtered");
        assert_eq!(error.exit_code().as_i32(), 2);
        assert!(error.display_user().contains("--category"));
        assert!(!cli.db_path.as_ref().unwrap().exists());
    }
}

fn fixture() -> (TempDir, Cli) {
    let temp = TempDir::new().unwrap();
    let config_dir = temp.path().join("config");
    let db_path = temp.path().join("rss.sqlite");
    fs::create_dir_all(config_dir.join("categories")).unwrap();
    fs::write(
        config_dir.join("app.toml"),
        include_str!("../../../configs/app.toml.example")
            .replace("enabled = true", "enabled = false"),
    )
    .unwrap();
    fs::write(
        config_dir.join("categories/test.toml"),
        r#"
schema_version = "1"
[category]
key = "test"
display_name = "Test"
priority = 10
[[sources]]
key = "fixture"
display_name = "Fixture"
feed_url = "https://example.test/feed.xml"
feed_kind = "rss"
priority = 10
enabled = true
"#,
    )
    .unwrap();
    let cli = Cli::try_parse_from([
        "rss-ai-news",
        "--config-dir",
        config_dir.to_str().unwrap(),
        "--db-path",
        db_path.to_str().unwrap(),
        "reindex",
        "--target",
        "all",
        "--dry-run",
    ])
    .unwrap();
    (temp, cli)
}

const FIXTURE_CATEGORY: &str = r#"
schema_version = "1"
[category]
key = "test"
display_name = "Test"
priority = 10
[[sources]]
key = "fixture"
display_name = "Fixture"
feed_url = "https://example.test/feed.xml"
feed_kind = "rss"
priority = 10
enabled = true
"#;

/// A `categories` job of rule `sha` that crashed mid-run (lease expired).
async fn crashed_categories_job(pool: &sqlx::SqlitePool, sha: &str) -> i64 {
    let rule: i64 = sqlx::query_scalar(
        "INSERT INTO rule_versions (kind, version_tag, description, payload_sha256, status) \
         VALUES ('reindex', 'reindex-categories-crashed', 'crashed', ?, 'pending') RETURNING id",
    )
    .bind(sha)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query_scalar(
        "INSERT INTO reindex_jobs (target, rule_version_id, state, lease_owner, \
            lease_expires_at, attempt_count, started_at) \
         VALUES ('categories', ?, 'running', 'crashed', '2000-01-01T00:00:00Z', 1, \
                 '2000-01-01T00:00:00Z') RETURNING id",
    )
    .bind(rule)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn categories_cli(temp: &TempDir) -> Cli {
    let config_dir = temp.path().join("config");
    Cli::try_parse_from([
        "rss-ai-news",
        "--config-dir",
        config_dir.to_str().unwrap(),
        "--db-path",
        temp.path().join("rss.sqlite").to_str().unwrap(),
        "reindex",
        "--target",
        "categories",
    ])
    .unwrap()
}

/// R2-S17: the CLI's rule identity follows the configuration. A job crashed
/// under the same config resumes; one started under another config (or the
/// old bare-target identity) is refused instead of finishing with mixed rules.
#[tokio::test]
async fn categories_reindex_resumes_only_under_the_same_rule_fingerprint() {
    use rss_ai_news_cli::commands::reindex::reindex_rule_fingerprint;
    use rss_ai_news_domain::state::ReindexTarget;

    let same: rss_ai_news_config::CategoryConfig = toml::from_str(FIXTURE_CATEGORY).unwrap();
    let mut moved = same.clone();
    moved.sources[0].feed_url = "https://example.test/moved.xml".to_string();
    for (sha, resumes) in [
        (
            reindex_rule_fingerprint(ReindexTarget::Categories, &[same]),
            true,
        ),
        (
            reindex_rule_fingerprint(ReindexTarget::Categories, &[moved]),
            false,
        ),
    ] {
        let (temp, _) = fixture();
        let cli = categories_cli(&temp);
        let pool = build_sqlite_pool(cli.db_path.as_ref().unwrap(), 1, 5_000)
            .await
            .unwrap();
        run_migrations(&StoragePool::Sqlite(pool.clone()))
            .await
            .unwrap();
        let crashed = crashed_categories_job(&pool, &sha).await;
        let Command::Reindex(args) = &cli.command else {
            unreachable!()
        };

        let result = reindex::run(&cli, args).await;

        if resumes {
            let summary = result.expect("same rule resumes");
            assert_eq!(summary.per_target[0].reindex_job_id, crashed);
        } else {
            assert!(
                result.is_err(),
                "a changed config must not resume the old job"
            );
            let state: String = sqlx::query_scalar("SELECT state FROM reindex_jobs WHERE id = ?")
                .bind(crashed)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(
                state, "pending",
                "the old job is left for `reindex --abort`"
            );
        }
        pool.close().await;
    }
}
/// R3E-S17: `dedup.link_normalizer_version` selects nothing (one built-in
/// normalizer), so changing only it must not change the `link_hash` rule
/// identity: a job crashed under `"1"` resumes under `"2"`.
#[tokio::test]
async fn link_hash_reindex_resumes_when_only_the_reserved_normalizer_version_changes() {
    use rss_ai_news_cli::commands::reindex::reindex_rule_fingerprint;
    use rss_ai_news_domain::state::ReindexTarget;

    let (temp, _) = fixture();
    let config_dir = temp.path().join("config");
    let app = fs::read_to_string(config_dir.join("app.toml")).unwrap();
    assert!(app.contains("link_normalizer_version = \"1\""));
    fs::write(
        config_dir.join("app.toml"),
        app.replace(
            "link_normalizer_version = \"1\"",
            "link_normalizer_version = \"2\"",
        ),
    )
    .unwrap();
    let cli = Cli::try_parse_from([
        "rss-ai-news",
        "--config-dir",
        config_dir.to_str().unwrap(),
        "--db-path",
        temp.path().join("rss.sqlite").to_str().unwrap(),
        "reindex",
        "--target",
        "link_hash",
    ])
    .unwrap();
    let pool = build_sqlite_pool(cli.db_path.as_ref().unwrap(), 1, 5_000)
        .await
        .unwrap();
    run_migrations(&StoragePool::Sqlite(pool.clone()))
        .await
        .unwrap();
    // Crashed under `link_normalizer_version = "1"`: the identity carries the
    // algorithm version only.
    let sha = reindex_rule_fingerprint(ReindexTarget::LinkHash, &[]);
    let rule: i64 = sqlx::query_scalar(
        "INSERT INTO rule_versions (kind, version_tag, description, payload_sha256, status) \
         VALUES ('reindex', 'reindex-link_hash-crashed', 'crashed', ?, 'pending') RETURNING id",
    )
    .bind(&sha)
    .fetch_one(&pool)
    .await
    .unwrap();
    let crashed: i64 = sqlx::query_scalar(
        "INSERT INTO reindex_jobs (target, rule_version_id, state, lease_owner, \
            lease_expires_at, attempt_count, started_at) \
         VALUES ('link_hash', ?, 'running', 'crashed', '2000-01-01T00:00:00Z', 1, \
                 '2000-01-01T00:00:00Z') RETURNING id",
    )
    .bind(rule)
    .fetch_one(&pool)
    .await
    .unwrap();
    let Command::Reindex(args) = &cli.command else {
        unreachable!()
    };

    let summary = reindex::run(&cli, args)
        .await
        .expect("an unchanged algorithm resumes");

    assert_eq!(summary.per_target[0].reindex_job_id, crashed);
    pool.close().await;
}

// ── DR-S3: the reindex exclusion covers every write entry ─────────────
// Versions come from the embedded migrator (never hard-coded), so a later
// migration does not invalidate these tests.

fn embedded_up_versions() -> Vec<i64> {
    sqlx::migrate!("../../migrations/sqlite")
        .iter()
        .filter(|migration| migration.migration_type.is_up_migration())
        .map(|migration| migration.version)
        .collect()
}

async fn applied_versions(pool: &sqlx::SqlitePool) -> Vec<i64> {
    sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
        .fetch_all(pool)
        .await
        .unwrap()
}

fn cli_with(temp: &TempDir, command: &[&str]) -> Cli {
    let config_dir = temp.path().join("config");
    let db_path = temp.path().join("rss.sqlite");
    let mut argv = vec![
        "rss-ai-news",
        "--config-dir",
        config_dir.to_str().unwrap(),
        "--db-path",
        db_path.to_str().unwrap(),
    ];
    argv.extend_from_slice(command);
    Cli::try_parse_from(argv).unwrap()
}

async fn run_backfill_extract(
    temp: &TempDir,
) -> Result<BackfillCommandSummary, rss_ai_news_cli::error::CliError> {
    let cli = cli_with(temp, &["backfill", "--target", "extract"]);
    let Command::Backfill(args) = &cli.command else {
        unreachable!()
    };
    backfill::run(&cli, args).await
}

/// A write command (`backfill`, through `open_write_storage` like `run`)
/// must not apply pending migrations while a reindex job is active, the
/// same rule as `migrate run`; `reindex --abort` — the remedy the error
/// names — still works and does not migrate; afterwards the write command
/// migrates.
#[tokio::test]
async fn pending_migrations_wait_for_an_active_reindex_job_and_abort_unblocks_them() {
    use rss_ai_news_cli::error::CliError;

    let (temp, _) = fixture();
    let ups = embedded_up_versions();
    let latest = *ups.last().unwrap();
    let pool = build_sqlite_pool(&temp.path().join("rss.sqlite"), 1, 5_000)
        .await
        .unwrap();
    sqlx::migrate!("../../migrations/sqlite")
        .run_to(ups[ups.len() - 2], &pool)
        .await
        .unwrap();
    let job = crashed_categories_job(&pool, "dr-s3").await;

    let error = run_backfill_extract(&temp)
        .await
        .expect_err("an active reindex job blocks the pending migration");
    match &error {
        CliError::PendingMigrationsBlockedByRunningReindex { pending, job_ids } => {
            assert_eq!(pending, &vec![latest]);
            assert_eq!(job_ids, &vec![job]);
        }
        other => panic!("expected PendingMigrationsBlockedByRunningReindex, got {other:?}"),
    }
    assert_eq!(
        error.error_kind(),
        "pending_migrations_blocked_by_running_reindex"
    );
    assert!(matches!(
        error.exit_code(),
        rss_ai_news_cli::exit_code::ExitCode::RuntimeError
    ));
    assert!(error.display_user().contains("reindex --abort"));
    assert_eq!(
        applied_versions(&pool).await,
        ups[..ups.len() - 1].to_vec(),
        "the refused writer left the schema as it was"
    );

    let job_text = job.to_string();
    let abort = cli_with(&temp, &["reindex", "--abort", &job_text]);
    let Command::Reindex(args) = &abort.command else {
        unreachable!()
    };
    reindex::run(&abort, args)
        .await
        .expect("reindex --abort is not blocked by the pending migration");
    let state: String = sqlx::query_scalar("SELECT state FROM reindex_jobs WHERE id = ?")
        .bind(job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "aborted");
    assert_eq!(
        applied_versions(&pool).await,
        ups[..ups.len() - 1].to_vec(),
        "abort does not migrate"
    );

    run_backfill_extract(&temp)
        .await
        .expect("with the job aborted the writer migrates");
    assert_eq!(applied_versions(&pool).await, ups);
    pool.close().await;
}

/// The gate applies only when migrations are pending: with the schema
/// current, an active reindex job does not stop ordinary writers.
#[tokio::test]
async fn an_active_reindex_job_does_not_block_writers_when_nothing_is_pending() {
    let (temp, _) = fixture();
    let pool = build_sqlite_pool(&temp.path().join("rss.sqlite"), 1, 5_000)
        .await
        .unwrap();
    run_migrations(&StoragePool::Sqlite(pool.clone()))
        .await
        .unwrap();
    let job = crashed_categories_job(&pool, "dr-s3-current").await;

    run_backfill_extract(&temp)
        .await
        .expect("nothing pending → no gate");
    let state: String = sqlx::query_scalar("SELECT state FROM reindex_jobs WHERE id = ?")
        .bind(job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "running");
    pool.close().await;
}
