//! `backfill --target extract` through the real CLI (DR-S7b): `--category`
//! restricts the reset to that category's entries, an unknown category is
//! refused, and without `--category` every category is covered.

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
        fs::write(
            config_dir.join(format!("categories/{key}.toml")),
            category(key),
        )
        .unwrap();
    }
    temp
}

fn cli(temp: &TempDir, global: &[&str]) -> Cli {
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
    argv.extend_from_slice(&["backfill", "--target", "extract"]);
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
