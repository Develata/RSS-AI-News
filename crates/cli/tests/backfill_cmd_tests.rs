//! `backfill` through the real CLI.
//!
//! - DR-S7b: `--target extract` with `--category` resets only that
//!   category's entries, an unknown category is refused, and without
//!   `--category` every category is covered.
//! - DR-S6b: `--target ai --repair-publish-skipped` repairs with the
//!   category's *effective* threshold (`cat_a` overrides it to 90; the global
//!   one is 30) and inserts no task.
//! - DR-R8-2: `--repair-publish-skipped` without `--target ai` and
//!   `--include-legacy-discovered` without `--target extract` exit 2 before
//!   the configuration is loaded or the database opened.

use std::fs;

use clap::Parser;
use rss_ai_news_cli::{
    args::{Cli, Command},
    commands::backfill,
};
use rss_ai_news_storage::{StoragePool, build_sqlite_pool, run_migrations};
use tempfile::TempDir;

fn category(key: &str) -> String {
    format!(
        r#"
schema_version = "1"
[category]
key = "{key}"
display_name = "{key}"
priority = 10
[[sources]]
key = "src-{key}"
display_name = "Source {key}"
feed_url = "https://example.test/{key}.xml"
feed_kind = "rss"
priority = 10
enabled = true
"#
    )
}

fn fixture() -> TempDir {
    let temp = TempDir::new().unwrap();
    let config_dir = temp.path().join("config");
    fs::create_dir_all(config_dir.join("categories")).unwrap();
    fs::write(
        config_dir.join("app.toml"),
        include_str!("../../../configs/app.toml.example")
            .replace("enabled = true", "enabled = false"),
    )
    .unwrap();
    for key in ["cat_a", "cat_b"] {
        let mut toml = category(key);
        if key == "cat_a" {
            toml.push_str("\n[category.publish_override]\nmin_importance_score = 90\n");
        }
        fs::write(config_dir.join(format!("categories/{key}.toml")), toml).unwrap();
    }
    temp
}

fn cli(temp: &TempDir, global: &[&str]) -> Cli {
    cli_for(temp, global, &["backfill", "--target", "extract"])
}

fn cli_for(temp: &TempDir, global: &[&str], command: &[&str]) -> Cli {
    let config_dir = temp.path().join("config");
    let db_path = temp.path().join("rss.sqlite");
    let mut argv = vec![
        "rss-ai-news",
        "--config-dir",
        config_dir.to_str().unwrap(),
        "--db-path",
        db_path.to_str().unwrap(),
    ];
    argv.extend_from_slice(global);
    argv.extend_from_slice(command);
    Cli::try_parse_from(argv).unwrap()
}

/// One failed entry per category.
async fn seed(temp: &TempDir) -> sqlx::SqlitePool {
    let pool = build_sqlite_pool(&temp.path().join("rss.sqlite"), 1, 5_000)
        .await
        .unwrap();
    run_migrations(&StoragePool::Sqlite(pool.clone()))
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status) \
         VALUES (9001, 'config', 'bf-cat', 'c', 'bf-cat-sha', 'superseded'); \
         INSERT INTO feed_sources (id, category_key, source_key, display_name, feed_url, feed_kind, config_version) \
         VALUES (9101, 'cat_a', 'src-cat_a', 'A', 'https://example.test/cat_a.xml', 'rss', 9001), \
                (9102, 'cat_b', 'src-cat_b', 'B', 'https://example.test/cat_b.xml', 'rss', 9001); \
         INSERT INTO feed_entries (id, source_id, feed_entry_uid, normalized_link, link_hash, title_raw, \
                                   discovered_at, state, dedup_decision, attempt_count) \
         VALUES (9201, 9101, 'a', 'https://example.test/a', 'lh-a', 't', '2026-01-01T00:00:00Z', 'failed', 'fresh', 5), \
                (9202, 9102, 'b', 'https://example.test/b', 'lh-b', 't', '2026-01-01T00:00:00Z', 'failed', 'fresh', 5);",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool
}

async fn states(pool: &sqlx::SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT state FROM feed_entries ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn run(
    cli: &Cli,
) -> Result<backfill::BackfillCommandSummary, rss_ai_news_cli::error::CliError> {
    let Command::Backfill(args) = &cli.command else {
        unreachable!()
    };
    backfill::run(cli, args).await
}

#[tokio::test]
async fn extract_backfill_with_a_category_resets_only_that_category() {
    let temp = fixture();
    let pool = seed(&temp).await;

    let summary = run(&cli(&temp, &["--category", "cat_a"])).await.unwrap();
    assert_eq!(
        (summary.feed_entries_examined, summary.feed_entries_reset),
        (1, 1)
    );
    assert_eq!(states(&pool).await, vec!["pending_fetch", "failed"]);

    let error = run(&cli(&temp, &["--category", "no-such-category"]))
        .await
        .expect_err("an unconfigured category is refused");
    assert!(error.to_string().contains("no-such-category"), "{error}");
    assert_eq!(states(&pool).await, vec!["pending_fetch", "failed"]);
    pool.close().await;
}

#[tokio::test]
async fn extract_backfill_without_a_category_covers_every_category() {
    let temp = fixture();
    let pool = seed(&temp).await;

    let summary = run(&cli(&temp, &[])).await.unwrap();
    assert_eq!(
        (summary.feed_entries_examined, summary.feed_entries_reset),
        (2, 2)
    );
    assert_eq!(states(&pool).await, vec!["pending_fetch", "pending_fetch"]);
    pool.close().await;
}

/// One `publish_skipped` article per category, each with a filtering result
/// and a kept result scoring 80.
async fn seed_publish_skipped(pool: &sqlx::SqlitePool) {
    sqlx::raw_sql(
        "INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status) \
         VALUES (9002, 'extractor', 'bf-ext', 'e', 'bf-ext-sha', 'superseded'), \
                (9003, 'prompt', 'bf-prompt', 'p', 'bf-prompt-sha', 'superseded'), \
                (9004, 'ai_output_schema', 'bf-schema', 's', 'bf-schema-sha', 'superseded'); \
         INSERT INTO feed_entries (id, source_id, feed_entry_uid, normalized_link, link_hash, title_raw, \
                                   discovered_at, state, dedup_decision) \
         VALUES (9203, 9101, 'a-art', 'https://example.test/a-art', 'lh-a-art', 't', '2026-01-01T00:00:00Z', 'persisted', 'fresh'), \
                (9204, 9102, 'b-art', 'https://example.test/b-art', 'lh-b-art', 't', '2026-01-01T00:00:00Z', 'persisted', 'fresh'); \
         INSERT INTO articles (id, content_hash, canonical_link, title, body_text, extractor_strategy, \
                               extractor_version, content_quality, origin_feed_entry_id, state) \
         VALUES (9301, 'bf-a', 'https://example.test/a-art', 't', 'b', 'readability', 9002, 'high', 9203, 'publish_skipped'), \
                (9302, 'bf-b', 'https://example.test/b-art', 't', 'b', 'readability', 9002, 'high', 9204, 'publish_skipped'); \
         INSERT INTO article_ai_results (article_id, prompt_version, output_schema_version, model_id, \
                                         state, keep_decision, importance_score) \
         VALUES (9301, 9003, 9004, 'original', 'filtered', 0, NULL), \
                (9301, 9003, 9004, 'backfill', 'succeeded', 1, 80), \
                (9302, 9003, 9004, 'original', 'filtered', 0, NULL), \
                (9302, 9003, 9004, 'backfill', 'succeeded', 1, 80);",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn article_state(pool: &sqlx::SqlitePool, id: i64) -> String {
    sqlx::query_scalar("SELECT state FROM articles WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn count(pool: &sqlx::SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn repair_publish_skipped_uses_the_categorys_effective_threshold_and_inserts_no_task() {
    let temp = fixture();
    let pool = seed(&temp).await;
    seed_publish_skipped(&pool).await;
    let results_before = count(&pool, "SELECT COUNT(*) FROM article_ai_results").await;
    let prompts_before = count(
        &pool,
        "SELECT COUNT(*) FROM rule_versions WHERE kind = 'prompt'",
    )
    .await;
    let repair = ["backfill", "--target", "ai", "--repair-publish-skipped"];

    // cat_a: effective threshold 90 > 80 → ai_done, not ready_for_publish.
    let summary = run(&cli_for(&temp, &["--category", "cat_a"], &repair))
        .await
        .unwrap();
    let repaired = summary.publish_skipped_repair.expect("repair summary");
    assert_eq!(
        (
            repaired.category.as_str(),
            repaired.min_importance_score,
            repaired.examined,
            repaired.to_ready_for_publish,
            repaired.to_ai_done
        ),
        ("cat_a", 90, 1, 0, 1)
    );
    assert_eq!(summary.ai_tasks_inserted, 0);
    assert_eq!(article_state(&pool, 9301).await, "ai_done");
    assert_eq!(
        article_state(&pool, 9302).await,
        "publish_skipped",
        "cat_b untouched"
    );

    // cat_b: global threshold 30 <= 80 → ready_for_publish.
    let summary = run(&cli_for(&temp, &["--category", "cat_b"], &repair))
        .await
        .unwrap();
    assert_eq!(
        summary
            .publish_skipped_repair
            .map(|r| (r.min_importance_score, r.to_ready_for_publish)),
        Some((30, 1))
    );
    assert_eq!(article_state(&pool, 9302).await, "ready_for_publish");

    // Repair only: no AI task, no new prompt version.
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM article_ai_results").await,
        results_before
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM rule_versions WHERE kind = 'prompt'"
        )
        .await,
        prompts_before
    );
    pool.close().await;
}

// ── DR-R8-2: target-specific flags ────────────────────────────────────

#[tokio::test]
async fn a_flag_of_the_other_target_exits_2_before_opening_the_database() {
    for command in [
        &[
            "backfill",
            "--target",
            "extract",
            "--repair-publish-skipped",
        ][..],
        &["backfill", "--target", "ai", "--include-legacy-discovered"][..],
    ] {
        let temp = fixture();
        let db_path = temp.path().join("rss.sqlite");
        let error = run(&cli_for(&temp, &[], command))
            .await
            .expect_err("a flag of the other target must be refused");
        assert_eq!(
            error.error_kind(),
            "backfill_flag_requires_target",
            "{command:?}"
        );
        assert_eq!(error.exit_code().as_i32(), 2, "{command:?}");
        assert_eq!(error.command_name(), "backfill");
        assert!(
            error.display_user().contains("nothing was run"),
            "{}",
            error.display_user()
        );
        // Not even created: the database was never opened (opening a write
        // pool creates and migrates the file).
        assert!(!db_path.exists(), "{command:?} opened the database");

        // Before the configuration too: an unreadable config dir is not
        // reached (that would be exit 78).
        let mut argv = vec!["rss-ai-news", "--config-dir", "/nonexistent/rss-ai-news"];
        argv.extend_from_slice(command);
        let missing = Cli::try_parse_from(argv).unwrap();
        let error = run(&missing).await.expect_err("still refused");
        assert_eq!(
            error.error_kind(),
            "backfill_flag_requires_target",
            "{command:?}"
        );
    }
}

#[tokio::test]
async fn each_flag_with_its_own_target_is_accepted() {
    for command in [
        &["backfill", "--target", "ai", "--repair-publish-skipped"][..],
        &[
            "backfill",
            "--target",
            "extract",
            "--include-legacy-discovered",
        ][..],
    ] {
        let Command::Backfill(args) = cli_for(&fixture(), &[], command).command else {
            unreachable!()
        };
        backfill::validate_target_flags(&args).expect("matching target");
    }
}
