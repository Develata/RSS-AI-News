use super::*;
use crate::{args::Cli, output::OutputFormat};
use clap::Parser;
use rss_ai_news_observability::InMemoryMetrics;
use std::{fs, sync::Arc};

#[tokio::test]
async fn empty_publish_and_publish_all_count_each_completed_category_once() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path();
    fs::create_dir(config.join("categories")).unwrap();
    fs::write(
        config.join("app.toml"),
        include_str!("../../../../configs/app.toml.example"),
    )
    .unwrap();
    fs::write(
        config.join("categories/ai.toml"),
        r#"schema_version = "1"
[category]
key = "ai"
display_name = "AI"
priority = 1
[[sources]]
key = "fixture"
display_name = "Fixture"
feed_url = "https://example.test/feed"
feed_kind = "rss"
priority = 1
enabled = true
"#,
    )
    .unwrap();
    let db = config.join("fixture.db");
    let metrics = Arc::new(InMemoryMetrics::default());
    let labels = &[("category", "ai"), ("status", "skipped")];
    let invocation = |command| {
        Cli::try_parse_from([
            "rss-ai-news",
            "--config-dir",
            config.to_str().unwrap(),
            "--db-path",
            db.to_str().unwrap(),
            command,
            "--local-only",
            "--date",
            "2026-01-23",
        ])
        .unwrap()
    };
    for (index, command) in ["publish", "publish-all"].into_iter().enumerate() {
        let exit = dispatch_checked(
            invocation(command),
            &mut OutputWriter::new(OutputFormat::Json),
            Some(metrics.clone()),
        )
        .await
        .unwrap();
        assert_eq!(exit.as_i32(), 0);
        assert_eq!(
            metrics.counter_total("rss_publish_total", labels),
            index as u64 + 1
        );
        assert_eq!(
            metrics.counter_total("rss_publish_total", &[("category", "ai"), ("status", "ok")]),
            0
        );
    }
    // The same run can later encounter a terminal record. Its failed stage
    // is visible in both the command's exit code and the registry.
    let pool =
        sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&db))
            .await
            .unwrap();
    let changed = sqlx::query("UPDATE publish_records SET state='failed' WHERE category_key='ai'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    pool.close().await;
    let exit = dispatch_checked(
        invocation("publish-all"),
        &mut OutputWriter::new(OutputFormat::Json),
        Some(metrics.clone()),
    )
    .await
    .unwrap();
    assert_eq!(exit.as_i32(), 1);
    assert_eq!(
        metrics.counter_total(
            "rss_publish_total",
            &[("category", "ai"), ("status", "failed")]
        ),
        1
    );
    assert_eq!(metrics.counter_total("rss_publish_total", labels), 2);
}
