//! Command-level counterexamples for multi-category commands (`publish`,
//! `publish-all`, `ai-run`): record isolation across categories and failure
//! propagation into the summary / exit code.

use std::{fs, path::Path};

use clap::Parser;

use rss_ai_news_cli::{
    args::{
        AiRunArgs, Cli, Command, LogFormat, OutputFormat, PublishArgs, PublishAuditArgs,
        PublishOneArgs, RebuildReportArgs, RunArgs,
    },
    commands::{
        ai_run,
        publish::{self, StageVerdict},
        publish_all, publish_audit, publish_maintenance, rebuild_report, run,
    },
    error::CliError,
    exit_code::ExitCode,
    output::CommandSummary,
};
use rss_ai_news_storage::{StoragePool, build_sqlite_pool, run_migrations};
use serde_json::json;
use tempfile::TempDir;
use time::{Duration, OffsetDateTime};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const REPORT_DATE: &str = "2026-05-18";

#[tokio::test]
async fn publish_category_never_claims_another_categorys_pending_record() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    let foreign_id = insert_pending_record(&pool, "math").await;
    pool.close().await;

    let cli = cli_for(temp.path(), "ai");
    let summary = publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");

    assert_eq!(summary.category, "ai");
    assert_ne!(summary.publish_record_id, foreign_id);

    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    let (category, state, attempts, lease_owner) = sqlx::query_as::<
        _,
        (String, String, i64, Option<String>),
    >(
        "SELECT category_key, state, attempt_count, lease_owner FROM publish_records WHERE id = ?",
    )
    .bind(foreign_id)
    .fetch_one(&pool)
    .await
    .expect("foreign record");
    assert_eq!(category, "math");
    assert_eq!(state, "pending", "foreign record must stay untouched");
    assert_eq!(attempts, 0, "foreign record must not be claimed");
    assert_eq!(lease_owner, None);
}

#[tokio::test]
async fn publish_store_local_failure_is_reported_as_failure() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    // A regular file where the output directory's parent should be: every
    // write below it fails with ENOTDIR, independent of uid/permissions.
    let blocker = temp.path().join("blocker");
    fs::write(&blocker, b"not a directory").expect("blocker file");
    write_config(temp.path(), &db_path, &blocker.join("out"));
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "ai").await;
    pool.close().await;

    let mut cli = cli_for(temp.path(), "ai");
    cli.command = Command::Publish(PublishOneArgs {
        shared: PublishArgs {
            date: None,
            local_only: true,
            force: false,
        },
        from_record: None,
        resume_record: None,
    });
    let summary = publish::run(&cli, publish_args(&cli))
        .await
        .expect("stage failures are reported through the summary");

    let store = summary
        .stages
        .iter()
        .find(|stage| stage.stage == "store_local")
        .expect("store_local stage ran");
    assert_eq!(store.verdict, StageVerdict::Failed, "{store:?}");
    assert_eq!(summary.exit_code(), ExitCode::RuntimeError);
    assert_eq!(summary.status(), "fail");
    assert_eq!(summary.errors()[0].kind, "publish_store_local");
}

#[tokio::test]
async fn publish_all_records_a_category_conflict_and_keeps_other_categories() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "ai").await;
    pool.close().await;

    let mut cli = cli_for(temp.path(), "ai");
    cli.category = None;
    cli.command = Command::PublishAll(PublishArgs {
        date: None,
        local_only: true,
        force: false,
    });
    let args = match &cli.command {
        Command::PublishAll(args) => args,
        _ => unreachable!(),
    };

    // First run: ai publishes; math has no candidates and stays pending.
    let first = publish_all::run(&cli, args).await.expect("first run");
    assert_eq!(first.exit_code(), ExitCode::Success, "{first:?}");

    // Make math's record for today terminal (e.g. retry budget exhausted).
    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    sqlx::query("UPDATE publish_records SET state = 'failed' WHERE category_key = 'math'")
        .execute(&pool)
        .await
        .expect("mark math failed");
    pool.close().await;

    // Second run: math's terminal record is a conflict. It must be reported
    // for math only, not abort the whole command.
    let second = publish_all::run(&cli, args)
        .await
        .expect("category conflicts are reported through the summary");
    assert_eq!(second.categories.len(), 2, "{second:?}");
    let math = second
        .categories
        .iter()
        .find(|category| category.category == "math")
        .expect("math summary");
    assert!(
        math.stages
            .iter()
            .any(|stage| stage.stage == "conflict" && stage.verdict == StageVerdict::Failed)
    );
    assert!(
        second
            .categories
            .iter()
            .any(|category| category.category == "ai")
    );
    assert_eq!(second.exit_code(), ExitCode::RuntimeError);
}

/// `{YYYY}/{MM}/{DD}.md` vs `{YYYY}/{DD}/{MM}.md` passes the sample-date
/// validate check but collides whenever month == day. publish-all renders the
/// real paths for the run's date and refuses before any DB or file write.
#[tokio::test]
async fn publish_all_refuses_categories_whose_paths_collide_on_the_report_date() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    let output_dir = temp.path().join("output");
    write_config(temp.path(), &db_path, &output_dir);
    for (key, template) in [
        ("ai", "{YYYY}/{MM}/{DD}.md"),
        ("math", "{YYYY}/{DD}/{MM}.md"),
    ] {
        rewrite(
            &temp.path().join("categories").join(format!("{key}.toml")),
            |text| {
                text.replace(
                    "\n[[sources]]",
                    &format!(
                        "\n[category.publish_override]\npath_template = \"{template}\"\n\n[[sources]]"
                    ),
                )
            },
        );
    }
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "ai").await;
    pool.close().await;

    let mut cli = cli_for(temp.path(), "ai");
    cli.category = None;
    cli.command = Command::PublishAll(PublishArgs {
        date: Some("2026-11-11".to_string()),
        local_only: true,
        force: false,
    });
    let args = match &cli.command {
        Command::PublishAll(args) => args,
        _ => unreachable!(),
    };

    let error = publish_all::run(&cli, args)
        .await
        .expect_err("colliding report paths must abort publish-all");

    let message = error.to_string();
    assert!(message.contains("2026/11/11.md"), "{message}");
    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    let records: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM publish_records")
        .fetch_one(&pool)
        .await
        .expect("count records");
    assert_eq!(records, 0, "no publish record may be created");
    let render_rules: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM rule_versions WHERE kind = 'render'")
            .fetch_one(&pool)
            .await
            .expect("count rules");
    assert_eq!(render_rules, 0, "no rule version may be seeded");
    pool.close().await;
    assert!(
        !output_dir.join("2026").exists(),
        "no report may be written"
    );

    // Same config on a date where the paths differ publishes normally.
    cli.command = Command::PublishAll(PublishArgs {
        date: Some("2026-11-12".to_string()),
        local_only: true,
        force: false,
    });
    let args = match &cli.command {
        Command::PublishAll(args) => args,
        _ => unreachable!(),
    };
    let summary = publish_all::run(&cli, args).await.expect("distinct paths");
    assert_eq!(summary.exit_code(), ExitCode::Success, "{summary:?}");
}

/// R1-P-S7: the real-date collision check runs before storage is opened, so
/// a refused publish-all neither creates/migrates a database nor rotates the
/// active config row.
#[tokio::test]
async fn publish_all_collision_check_runs_before_any_database_write() {
    for existing_db in [false, true] {
        let temp = TempDir::new().expect("temp dir");
        let db_path = temp.path().join("rss.sqlite");
        write_config(temp.path(), &db_path, &temp.path().join("output"));
        for (key, template) in [
            ("ai", "{YYYY}/{MM}/{DD}.md"),
            ("math", "{YYYY}/{DD}/{MM}.md"),
        ] {
            rewrite(
                &temp.path().join("categories").join(format!("{key}.toml")),
                |text| {
                    text.replace(
                        "\n[[sources]]",
                        &format!(
                            "\n[category.publish_override]\npath_template = \"{template}\"\n\n[[sources]]"
                        ),
                    )
                },
            );
        }
        let rules_before = if existing_db {
            let pool = migrated_pool(&db_path).await;
            // An active config row from another config version.
            let older = insert_rule(&pool, "config", "older").await;
            sqlx::query("UPDATE rule_versions SET status = 'active' WHERE id = ?")
                .bind(older)
                .execute(&pool)
                .await
                .unwrap();
            let rows: Vec<(i64, String)> =
                sqlx::query_as("SELECT id, status FROM rule_versions ORDER BY id")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            pool.close().await;
            Some(rows)
        } else {
            None
        };

        let mut cli = cli_for(temp.path(), "ai");
        cli.category = None;
        cli.command = Command::PublishAll(PublishArgs {
            date: Some("2026-11-11".to_string()),
            local_only: true,
            force: false,
        });
        let args = match &cli.command {
            Command::PublishAll(args) => args,
            _ => unreachable!(),
        };
        publish_all::run(&cli, args)
            .await
            .expect_err("colliding report paths must abort publish-all");

        match rules_before {
            None => assert!(
                !db_path.exists(),
                "a refused publish-all must not create the database"
            ),
            Some(before) => {
                let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
                let after: Vec<(i64, String)> =
                    sqlx::query_as("SELECT id, status FROM rule_versions ORDER BY id")
                        .fetch_all(&pool)
                        .await
                        .unwrap();
                pool.close().await;
                assert_eq!(
                    after, before,
                    "no rule version (config included) may change"
                );
            }
        }
    }
}

/// `--force` on a fresh database: each invocation gets its own render
/// version (two forces within one second must not collapse into one), and the
/// force trace rows are never `active`, so a later normal publish still uses
/// the default render rule instead of a force version.
#[tokio::test]
async fn publish_force_creates_unique_non_active_render_versions_on_a_fresh_db() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    migrated_pool(&db_path).await.close().await;

    let mut cli = cli_for(temp.path(), "ai");
    cli.command = Command::Publish(PublishOneArgs {
        shared: PublishArgs {
            date: Some(REPORT_DATE.to_string()),
            local_only: true,
            force: true,
        },
        from_record: None,
        resume_record: None,
    });
    let first = publish::run(&cli, publish_args(&cli))
        .await
        .expect("force 1");
    let second = publish::run(&cli, publish_args(&cli))
        .await
        .expect("force 2");
    assert_ne!(
        first.render_version, second.render_version,
        "each --force invocation needs its own render version"
    );
    assert_ne!(first.publish_record_id, second.publish_record_id);

    cli.command = Command::Publish(PublishOneArgs {
        shared: PublishArgs {
            date: Some(REPORT_DATE.to_string()),
            local_only: true,
            force: false,
        },
        from_record: None,
        resume_record: None,
    });
    let normal = publish::run(&cli, publish_args(&cli))
        .await
        .expect("normal");

    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, version_tag, status FROM rule_versions WHERE kind = 'render' ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .expect("render rules");
    pool.close().await;
    for forced in [first.render_version, second.render_version] {
        let (_, tag, status) = rows
            .iter()
            .find(|(id, _, _)| *id == forced)
            .expect("force row");
        assert!(tag.starts_with("force-"), "{tag}");
        assert_ne!(status, "active", "force trace row {tag} must not be active");
    }
    let (_, tag, status) = rows
        .iter()
        .find(|(id, _, _)| *id == normal.render_version)
        .expect("normal row");
    assert_eq!(tag, "default", "{rows:?}");
    assert_eq!(status, "active");
}

/// B12: without --date the report date is today in the effective target
/// timezone, and an unknown zone is a config error before any write.
#[tokio::test]
async fn publish_default_date_uses_the_effective_timezone_and_rejects_unknown_zones() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    migrated_pool(&db_path).await.close().await;

    let mut cli = cli_for(temp.path(), "ai");
    cli.timezone = Some("Mars/Olympus_Mons".to_string());
    cli.command = Command::Publish(PublishOneArgs {
        shared: PublishArgs {
            date: None,
            local_only: true,
            force: false,
        },
        from_record: None,
        resume_record: None,
    });
    let error = publish::run(&cli, publish_args(&cli))
        .await
        .expect_err("unknown zone");
    assert_eq!(error.exit_code(), ExitCode::ConfigError, "{error}");
    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    let records: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM publish_records")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(records, 0, "nothing may be written for an unknown zone");
    pool.close().await;

    for zone in ["Pacific/Kiritimati", "Pacific/Pago_Pago"] {
        cli.timezone = Some(zone.to_string());
        let expected = rss_ai_news_runtime::flows::publish::default_report_date(
            OffsetDateTime::now_utc(),
            zone,
        )
        .unwrap();
        let summary = publish::run(&cli, publish_args(&cli))
            .await
            .expect("publish");
        // +14:00 and -11:00 are on different calendar days for most of each
        // UTC day; a UTC default would make both equal to the UTC date.
        assert_eq!(summary.date, expected, "{zone}");
    }
}

#[tokio::test]
async fn ai_run_without_category_runs_every_category_and_reports_each_failure() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config_with(temp.path(), &db_path, &temp.path().join("output"), true);

    let mut cli = cli_for(temp.path(), "ai");
    cli.category = None;
    cli.command = Command::AiRun(AiRunArgs::default());
    let args = match &cli.command {
        Command::AiRun(args) => args,
        _ => unreachable!(),
    };
    // Previously: Err("category is required when multiple ... categories"),
    // so `run` never processed AI with more than one category.
    let summary = ai_run::run(&cli, args)
        .await
        .expect("multi-category ai-run reports per-category failures");

    let failed = summary
        .category_failures
        .iter()
        .map(|failure| failure.category.as_str())
        .collect::<Vec<_>>();
    assert_eq!(failed, ["ai", "math"], "{summary:?}");
    // Missing credentials are a config error for each category.
    assert_eq!(summary.exit_code(), ExitCode::ConfigError);
    assert_eq!(summary.errors().len(), 2);
}

#[tokio::test]
async fn single_category_ai_run_reports_missing_credentials_before_touching_storage() {
    let temp = TempDir::new().expect("temp dir");
    // An unopenable database path: reaching storage would fail with exit 1.
    let blocker = temp.path().join("blocker");
    fs::write(&blocker, b"not a directory").expect("blocker file");
    write_config_with(
        temp.path(),
        &blocker.join("rss.sqlite"),
        &temp.path().join("output"),
        true,
    );

    let mut cli = cli_for(temp.path(), "ai");
    cli.command = Command::AiRun(AiRunArgs::default());
    let args = match &cli.command {
        Command::AiRun(args) => args,
        _ => unreachable!(),
    };
    let error = ai_run::run(&cli, args)
        .await
        .expect_err("missing credentials");
    assert_eq!(error.exit_code(), ExitCode::ConfigError, "{error:?}");
}

#[tokio::test]
async fn run_with_missing_ai_credentials_still_ingests_and_publishes() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config_with(temp.path(), &db_path, &temp.path().join("output"), true);

    let mut cli = cli_for(temp.path(), "ai");
    cli.category = None;
    cli.command = Command::Run(RunArgs::default());
    let args = match &cli.command {
        Command::Run(args) => args,
        _ => unreachable!(),
    };
    // Previously config::load's global credential gate exited 78 before any
    // stage ran. Now only the AI stage fails, per category.
    let summary = run::run(&cli, args)
        .await
        .expect("run reports stage failures");

    assert!(summary.ingest.is_some(), "ingest ran");
    assert!(summary.publish.is_some(), "publish ran");
    assert!(
        summary
            .stage_failures
            .iter()
            .any(|failure| failure.stage == "ai-run"),
        "{:?}",
        summary.stage_failures
    );
    assert_eq!(summary.exit_code(), ExitCode::ConfigError);
}

#[tokio::test]
async fn ai_run_processes_the_healthy_category_when_another_lacks_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "{\"summary\":\"ok\",\"tags\":[],\"importance_score\":80,\"keep_decision\":true}"
                },
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        // Exactly one article of the healthy category is analysed.
        .expect(1)
        .mount(&server)
        .await;

    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config_with(temp.path(), &db_path, &temp.path().join("output"), true);
    let categories = temp.path().join("categories");
    // `ai` (processed first) fails only for its missing key: its endpoint is
    // valid. `math` (processed after the failure) is healthy: a mock endpoint
    // and PATH as the key variable — any always-set variable works since the
    // mock ignores the key, and it avoids mutating the process environment
    // (set_var is unsound while other test threads may read it).
    rewrite(&categories.join("ai.toml"), |toml| {
        toml.replace(
            "api_key_env = \"RSS_AI_NEWS_TEST_UNSET_KEY\"",
            "api_key_env = \"RSS_AI_NEWS_TEST_UNSET_KEY\"\nbase_url = \"https://ai.invalid.test/v1\"",
        )
    });
    rewrite(&categories.join("math.toml"), |toml| {
        toml.replace(
            "api_key_env = \"RSS_AI_NEWS_TEST_UNSET_KEY\"",
            &format!("api_key_env = \"PATH\"\nbase_url = \"{}\"", server.uri()),
        )
    });
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "math").await;
    pool.close().await;

    let mut cli = cli_for(temp.path(), "ai");
    cli.category = None;
    cli.command = Command::AiRun(AiRunArgs {
        batch_size: 5,
        ..AiRunArgs::default()
    });
    let args = match &cli.command {
        Command::AiRun(args) => args,
        _ => unreachable!(),
    };
    let summary = ai_run::run(&cli, args)
        .await
        .expect("ai-run reports per category");

    assert_eq!(summary.categories, ["math"], "{summary:?}");
    assert_eq!(summary.category_failures.len(), 1, "{summary:?}");
    let failure = &summary.category_failures[0];
    assert_eq!(failure.category, "ai");
    assert!(
        failure.message.contains("RSS_AI_NEWS_TEST_UNSET_KEY"),
        "fails for the missing key, not the endpoint: {}",
        failure.message
    );
    assert_eq!(summary.process_succeeded, 1, "{summary:?}");
    assert_eq!(summary.exit_code(), ExitCode::ConfigError);

    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    let succeeded: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM article_ai_results WHERE state = 'succeeded'")
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(succeeded, 1, "the healthy category's result is persisted");
}

#[tokio::test]
async fn ai_run_without_category_prompt_sends_article_title_and_body() {
    // A category without `prompt_template` falls back to the built-in default
    // prompt, which must carry the article; the old default sent neither.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "{\"summary\":\"ok\",\"tags\":[],\"importance_score\":80,\"keep_decision\":true}"
                },
                "finish_reason": "stop"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config_with(temp.path(), &db_path, &temp.path().join("output"), true);
    rewrite(&temp.path().join("categories/math.toml"), |toml| {
        toml.replace(
            "api_key_env = \"RSS_AI_NEWS_TEST_UNSET_KEY\"",
            &format!("api_key_env = \"PATH\"\nbase_url = \"{}\"", server.uri()),
        )
    });
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "math").await;
    pool.close().await;

    let mut cli = cli_for(temp.path(), "math");
    cli.command = Command::AiRun(AiRunArgs {
        batch_size: 5,
        ..AiRunArgs::default()
    });
    let args = match &cli.command {
        Command::AiRun(args) => args,
        _ => unreachable!(),
    };
    let summary = ai_run::run(&cli, args).await.expect("ai-run");
    assert_eq!(summary.process_succeeded, 1, "{summary:?}");

    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).expect("json body");
    let prompt = body["messages"][1]["content"]
        .as_str()
        .expect("user message");
    assert!(
        prompt.contains("Title"),
        "title missing from prompt: {prompt}"
    );
    assert!(
        prompt.contains("body"),
        "body missing from prompt: {prompt}"
    );
    assert!(prompt.contains("keep_decision"), "{prompt}");
    // The config-side placeholder list must match what `render_prompt` replaces.
    for name in rss_ai_news_config::effective::AI_PROMPT_PLACEHOLDERS {
        assert!(
            !prompt.contains(&format!("{{{name}}}")),
            "placeholder {name} left unrendered: {prompt}"
        );
    }
    assert!(prompt.contains("math"), "category key missing: {prompt}");
}

/// Runs `ai-run` for `math` against a mock endpoint with `[ai]
/// reasoning_effort = "low"` and the given extra `ai_override` line, and
/// returns the request body the endpoint received.
async fn ai_run_request_body(category_override: &str) -> serde_json::Value {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "{\"summary\":\"ok\",\"tags\":[],\"importance_score\":80,\"keep_decision\":true}"
                },
                "finish_reason": "stop"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config_with(temp.path(), &db_path, &temp.path().join("output"), true);
    rewrite(&temp.path().join("app.toml"), |toml| {
        toml.replacen(
            "temperature = 0.0",
            "temperature = 0.0\nreasoning_effort = \"low\"",
            1,
        )
    });
    rewrite(&temp.path().join("categories/math.toml"), |toml| {
        toml.replace(
            "api_key_env = \"RSS_AI_NEWS_TEST_UNSET_KEY\"",
            &format!(
                "api_key_env = \"PATH\"\nbase_url = \"{}\"\n{category_override}",
                server.uri()
            ),
        )
    });
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "math").await;
    pool.close().await;

    let mut cli = cli_for(temp.path(), "math");
    cli.command = Command::AiRun(AiRunArgs {
        batch_size: 5,
        ..AiRunArgs::default()
    });
    let args = match &cli.command {
        Command::AiRun(args) => args,
        _ => unreachable!(),
    };
    let summary = ai_run::run(&cli, args).await.expect("ai-run");
    assert_eq!(summary.process_succeeded, 1, "{summary:?}");

    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 1);
    serde_json::from_slice(&requests[0].body).expect("json body")
}

#[tokio::test]
async fn ai_run_sends_the_configured_reasoning_effort() {
    let inherited = ai_run_request_body("").await;
    assert_eq!(inherited["reasoning_effort"], json!("low"));

    let overridden = ai_run_request_body("reasoning_effort = \"high\"").await;
    assert_eq!(overridden["reasoning_effort"], json!("high"));

    let omitted = ai_run_request_body("reasoning_effort = \"omit\"").await;
    assert!(
        omitted.get("reasoning_effort").is_none(),
        "\"omit\" leaves the key out: {omitted}"
    );
}

fn rewrite(path: &Path, edit: impl FnOnce(String) -> String) {
    let content = fs::read_to_string(path).expect("read category");
    fs::write(path, edit(content)).expect("write category");
}

async fn seed_persisted_article(pool: &sqlx::SqlitePool, category: &str) {
    let config = insert_rule(pool, "config", category).await;
    let extractor = insert_rule(pool, "extractor", category).await;
    let source_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO feed_sources (category_key, source_key, display_name, feed_url, feed_kind, config_version) VALUES (?, 'seed', 'Seed', 'https://example.test/seed.xml', 'rss', ?) RETURNING id",
    )
    .bind(category)
    .bind(config)
    .fetch_one(pool)
    .await
    .expect("source");
    let published_at = OffsetDateTime::now_utc() - Duration::hours(1);
    let entry_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO feed_entries (source_id, feed_entry_uid, normalized_link, link_hash, title_raw, summary_raw, published_at, discovered_at, state, dedup_decision) VALUES (?, 'u', 'https://example.test/a', 'h', 'Title', 'Summary', ?, ?, 'persisted', 'fresh') RETURNING id",
    )
    .bind(source_id)
    .bind(published_at)
    .bind(published_at)
    .fetch_one(pool)
    .await
    .expect("entry");
    let article_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO articles (content_hash, canonical_link, title, body_text, extractor_strategy, extractor_version, content_quality, word_count, origin_feed_entry_id, state) VALUES ('c', 'https://example.test/a', 'Title', 'body', 'readability', ?, 'high', 1, ?, 'persisted') RETURNING id",
    )
    .bind(extractor)
    .bind(entry_id)
    .fetch_one(pool)
    .await
    .expect("article");
    sqlx::query("UPDATE feed_entries SET article_id = ? WHERE id = ?")
        .bind(article_id)
        .bind(entry_id)
        .execute(pool)
        .await
        .expect("link");
}

/// R7 L3: `publish-audit` lists the failed-unknown records — here with no
/// GitHub configured, so the missing evidence is named per record and the
/// listing still succeeds — `--found` without a destination is refused
/// (exit 1, nothing written), `--absent <ID>` rules the record out (exit 0,
/// `remote_write_absent`), and a record that is no longer failed-unknown, or
/// an unknown id, is refused.
#[tokio::test]
async fn publish_audit_lists_and_confirms_failed_unknown_records() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    let id = insert_pending_record(&pool, "ai").await;
    sqlx::query(
        "UPDATE publish_records SET state = 'failed', last_error_kind = 'remote_write_unverified', \
         last_error = 'quarantined at upgrade (was stored_local/none): ', \
         remote_target = 'o/r:main' WHERE id = ?",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let audit = |args: PublishAuditArgs| {
        let mut cli = cli_for(temp.path(), "ai");
        cli.command = Command::PublishAudit(args.clone());
        async move { publish_audit::run(&cli, &args).await.expect("audit runs") }
    };
    let kind = || {
        let db_path = db_path.clone();
        async move {
            let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
            let kind: Option<String> =
                sqlx::query_scalar("SELECT last_error_kind FROM publish_records WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            pool.close().await;
            kind
        }
    };

    let listed = audit(PublishAuditArgs::default()).await;
    assert_eq!(listed.exit_code(), ExitCode::Success);
    assert_eq!(listed.records.len(), 1);
    let record = &listed.records[0];
    assert_eq!((record.publish_record_id, record.kind), (id, "legacy"));
    assert!(
        record.evidence_errors[0].contains("no remote target"),
        "{:?}",
        record.evidence_errors
    );
    let json = serde_json::to_value(&listed).unwrap();
    assert_eq!(json["records"][0]["kind"], "legacy");

    let refused = audit(PublishAuditArgs {
        found: Some(id),
        ..Default::default()
    })
    .await;
    assert_eq!(refused.exit_code(), ExitCode::RuntimeError);
    assert_eq!(refused.errors()[0].kind, "publish_audit_refused");
    assert_eq!(kind().await.as_deref(), Some("remote_write_unverified"));

    let absent = audit(PublishAuditArgs {
        absent: Some(id),
        ..Default::default()
    })
    .await;
    assert_eq!(absent.exit_code(), ExitCode::Success);
    assert_eq!(absent.action.as_ref().unwrap().result, "confirmed");
    assert_eq!(kind().await.as_deref(), Some("remote_write_absent"));

    for id in [id, 999_999] {
        let again = audit(PublishAuditArgs {
            absent: Some(id),
            ..Default::default()
        })
        .await;
        assert_eq!(again.exit_code(), ExitCode::RuntimeError, "{id}");
    }
    assert!(audit(PublishAuditArgs::default()).await.records.is_empty());
}

/// A writer whose every write fails (stdout closed).
struct BrokenStdout;

impl std::io::Write for BrokenStdout {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "stdout closed",
        ))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "stdout closed",
        ))
    }
}

/// R8 P6: `--category` binds the confirmations (another category's record
/// is refused, exit 1, nothing written), and pretty output shows the
/// evidence before anything is recorded: when it cannot be written, the
/// confirmation aborts with nothing recorded; when it can, it precedes the
/// commit and the final summary does not repeat it. JSON output prints
/// nothing before its one document, which carries the evidence.
#[tokio::test]
async fn publish_audit_binds_the_category_and_shows_the_evidence_first() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    let id = insert_pending_record(&pool, "ai").await;
    sqlx::query(
        "UPDATE publish_records SET state = 'failed', last_error_kind = 'remote_write_unverified', \
         remote_target = 'o/r:main' WHERE id = ?",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let kind = || {
        let db_path = db_path.clone();
        async move {
            let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
            let kind: Option<String> =
                sqlx::query_scalar("SELECT last_error_kind FROM publish_records WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            pool.close().await;
            kind
        }
    };
    let absent = PublishAuditArgs {
        absent: Some(id),
        ..Default::default()
    };
    let cli = |category: &str, format: OutputFormat| {
        let mut cli = cli_for(temp.path(), category);
        cli.output_format = format;
        cli.command = Command::PublishAudit(absent.clone());
        cli
    };

    let other =
        publish_audit::run_with_writer(&cli("ml", OutputFormat::Pretty), &absent, &mut Vec::new())
            .await
            .expect("runs");
    assert_eq!(other.exit_code(), ExitCode::RuntimeError);
    assert_eq!(other.errors()[0].kind, "publish_audit_refused");
    assert!(
        other.errors()[0].message.contains("category ai, not ml"),
        "{:?}",
        other.errors()
    );
    assert_eq!(kind().await.as_deref(), Some("remote_write_unverified"));

    let broken = publish_audit::run_with_writer(
        &cli("ai", OutputFormat::Pretty),
        &absent,
        &mut BrokenStdout,
    )
    .await;
    assert!(matches!(broken, Err(CliError::Io(_))), "{broken:?}");
    assert_eq!(
        kind().await.as_deref(),
        Some("remote_write_unverified"),
        "nothing recorded without the evidence shown"
    );

    let mut shown = Vec::new();
    let confirmed =
        publish_audit::run_with_writer(&cli("ai", OutputFormat::Pretty), &absent, &mut shown)
            .await
            .expect("runs");
    assert_eq!(confirmed.exit_code(), ExitCode::Success);
    let shown = String::from_utf8(shown).unwrap();
    assert!(shown.contains(&format!("Record {id} [ai]")), "{shown}");
    assert!(shown.contains("about to record"), "{shown}");
    assert!(confirmed.evidence_printed);
    let mut summary = Vec::new();
    confirmed.render_pretty(&mut summary).unwrap();
    let summary = String::from_utf8(summary).unwrap();
    assert!(
        !summary.contains(&format!("Record {id} [ai]")),
        "not repeated: {summary}"
    );
    assert!(summary.contains("Confirmed absent"), "{summary}");
    assert_eq!(kind().await.as_deref(), Some("remote_write_absent"));

    // JSON: the same confirmation (the record made failed-unknown again)
    // prints nothing before its one document, which carries the evidence.
    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    sqlx::query(
        "UPDATE publish_records SET last_error_kind = 'remote_write_unverified' WHERE id = ?",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let mut json_out = Vec::new();
    let json =
        publish_audit::run_with_writer(&cli("ai", OutputFormat::Json), &absent, &mut json_out)
            .await
            .expect("runs");
    assert!(json_out.is_empty(), "nothing before the document");
    assert_eq!(json.exit_code(), ExitCode::Success);
    assert!(!json.evidence_printed);
    let document = serde_json::to_value(&json).unwrap();
    assert_eq!(document["records"][0]["publish_record_id"], id);
    assert!(
        document["records"][0]["current_path"].is_string(),
        "{document}"
    );
    assert_eq!(document["action"]["result"], "confirmed");
}

// ── R9 ────────────────────────────────────────────────────────────────

/// R9 Q6, review B6 = dry run #7, through the real CLI: a local publish
/// committed, then its rename did not happen (here: the state a crash
/// between the commit and the rename leaves, with an old file at P). A
/// later plain `publish` of the same date meets the terminal record and
/// skips every stage; it still completes the pending rename first.
#[tokio::test]
async fn a_same_day_plain_publish_completes_a_pending_local_rename() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "ai").await;
    pool.close().await;
    let cli = cli_for(temp.path(), "ai");
    let first = publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");
    assert_eq!(first.exit_code(), ExitCode::Success, "{first:?}");
    let local_path = first.local_path.clone().expect("local path");
    let committed = fs::read(&local_path).expect("report");
    let dir = fs::canonicalize(Path::new(&local_path).parent().unwrap()).unwrap();
    let temp_file = dir.join(format!(
        ".rss-ai-news.{}.0.0.0.tmp",
        rss_ai_news_publish::git_blob_sha(&committed)
    ));
    // The crash: the committed report still in its temp file, the old
    // report at P, the commit older than a lease.
    let crash = || async {
        fs::write(&temp_file, &committed).unwrap();
        fs::write(&local_path, b"old report").unwrap();
        let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
        sqlx::query(
            "UPDATE publish_records SET local_pending_rename = ?, local_stored_at = ? WHERE id = ?",
        )
        .bind(temp_file.to_string_lossy().into_owned())
        .bind(OffsetDateTime::now_utc() - Duration::hours(1))
        .bind(first.publish_record_id)
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    };
    let completed = || async {
        assert_eq!(
            fs::read(&local_path).unwrap(),
            committed,
            "renamed into place"
        );
        assert!(!temp_file.exists());
        let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
        let pending: Option<String> =
            sqlx::query_scalar("SELECT local_pending_rename FROM publish_records WHERE id = ?")
                .bind(first.publish_record_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pending, None);
        pool.close().await;
    };

    crash().await;
    let again = publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");
    assert_eq!(
        again.publish_record_id, first.publish_record_id,
        "same record"
    );
    completed().await;

    // `publish-all` of the same date likewise.
    crash().await;
    publish_all::run(&cli, &publish_args(&cli).shared)
        .await
        .expect("publish-all runs");
    completed().await;
}

/// R9 Q5 through the real CLI: the temp file of a committed store is gone
/// and P still holds an old report. The pending rename is kept and
/// `publish_local_file_missing` reported; `rebuild-report --publish-id <id>
/// --output <P>` (same configuration) writes the committed bytes, and the
/// next run's maintenance clears the mark.
#[tokio::test]
async fn a_missing_report_rebuilt_in_place_clears_its_pending_rename() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "ai").await;
    pool.close().await;
    let cli = cli_for(temp.path(), "ai");
    let first = publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");
    let local_path = first.local_path.clone().expect("local path");
    let committed = fs::read(&local_path).expect("report");
    let dir = fs::canonicalize(Path::new(&local_path).parent().unwrap()).unwrap();
    let gone = dir.join(format!(
        ".rss-ai-news.{}.0.0.0.tmp",
        rss_ai_news_publish::git_blob_sha(&committed)
    ));
    fs::write(&local_path, b"old report").unwrap();
    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    sqlx::query(
        "UPDATE publish_records SET local_pending_rename = ?, local_stored_at = ? WHERE id = ?",
    )
    .bind(gone.to_string_lossy().into_owned())
    .bind(OffsetDateTime::now_utc() - Duration::hours(1))
    .bind(first.publish_record_id)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let state = || async {
        let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
        let pending: Option<String> =
            sqlx::query_scalar("SELECT local_pending_rename FROM publish_records WHERE id = ?")
                .bind(first.publish_record_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let missing: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM run_events WHERE event_kind = 'publish_local_file_missing'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        (pending, missing)
    };

    publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");
    let (pending, missing) = state().await;
    assert!(pending.is_some(), "kept while the report is not in place");
    assert_eq!(missing, 1);
    assert_eq!(fs::read(&local_path).unwrap(), b"old report");

    let mut rebuild = cli_for(temp.path(), "ai");
    let args = RebuildReportArgs {
        publish_id: Some(first.publish_record_id),
        date: None,
        output: Some(Path::new(&local_path).to_path_buf()),
        to_registered_path: false,
    };
    rebuild.command = Command::RebuildReport(args.clone());
    rebuild_report::run(&rebuild, &args)
        .await
        .expect("rebuild-report runs");
    assert_eq!(fs::read(&local_path).unwrap(), committed, "same bytes");
    publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");

    assert_eq!(
        state().await,
        (None, 1),
        "mark cleared, nothing new missing"
    );
}

/// R10-3: a local publish committed, and the state a crash between its
/// commit and its rename leaves (the committed report in its temp file, an
/// older report at P, the commit older than a publish lease).
struct CrashedRename {
    _temp: TempDir,
    cli: Cli,
    db_path: std::path::PathBuf,
    publish_record_id: i64,
    local_path: String,
    committed: Vec<u8>,
    temp_file: std::path::PathBuf,
}

async fn crashed_rename(temp_kept: bool) -> CrashedRename {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "ai").await;
    pool.close().await;
    let mut cli = cli_for(temp.path(), "ai");
    let first = publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");
    let local_path = first.local_path.clone().expect("local path");
    let committed = fs::read(&local_path).expect("report");
    let dir = fs::canonicalize(Path::new(&local_path).parent().unwrap()).unwrap();
    let temp_file = dir.join(format!(
        ".rss-ai-news.{}.0.0.0.tmp",
        rss_ai_news_publish::git_blob_sha(&committed)
    ));
    if temp_kept {
        fs::write(&temp_file, &committed).unwrap();
    }
    fs::write(&local_path, b"old report").unwrap();
    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    sqlx::query(
        "UPDATE publish_records SET local_pending_rename = ?, local_stored_at = ? WHERE id = ?",
    )
    .bind(temp_file.to_string_lossy().into_owned())
    .bind(OffsetDateTime::now_utc() - Duration::hours(1))
    .bind(first.publish_record_id)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    cli.command = Command::PublishMaintenance;
    CrashedRename {
        _temp: temp,
        cli,
        db_path,
        publish_record_id: first.publish_record_id,
        local_path,
        committed,
        temp_file,
    }
}

async fn pending_rename_of(db_path: &Path, id: i64) -> Option<String> {
    let pool = build_sqlite_pool(db_path, 1, 5_000).await.expect("pool");
    let pending =
        sqlx::query_scalar("SELECT local_pending_rename FROM publish_records WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    pool.close().await;
    pending
}

/// R11-1: a local publish whose report path runs through the link
/// `output/AI -> v1` (inside the output root), then the state a crash
/// between its commit and its rename leaves; then the link is repointed to
/// `v2`, where an old report sits at the same name.
struct RepointedLink {
    crashed: CrashedRename,
    output: std::path::PathBuf,
    link: std::path::PathBuf,
    v1_report: std::path::PathBuf,
    v2_report: std::path::PathBuf,
}

#[cfg(unix)]
async fn repointed_link(temp_kept: bool) -> RepointedLink {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    let output = temp.path().join("output");
    write_config(temp.path(), &db_path, &output);
    fs::create_dir_all(output.join("v1")).unwrap();
    fs::create_dir_all(output.join("v2/2026")).unwrap();
    let link = output.join("AI");
    std::os::unix::fs::symlink("v1", &link).unwrap();
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "ai").await;
    pool.close().await;
    let mut cli = cli_for(temp.path(), "ai");
    let first = publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");
    let local_path = first.local_path.clone().expect("local path");
    let committed = fs::read(&local_path).expect("report");
    let file_name = Path::new(&local_path).file_name().unwrap().to_owned();
    let v1_dir = fs::canonicalize(output.join("v1/2026")).unwrap();
    let v1_report = v1_dir.join(&file_name);
    let v2_report = output.join("v2/2026").join(&file_name);
    let temp_file = v1_dir.join(format!(
        ".rss-ai-news.{}.0.0.0.tmp",
        rss_ai_news_publish::git_blob_sha(&committed)
    ));
    if temp_kept {
        fs::write(&temp_file, &committed).unwrap();
        fs::write(&v1_report, b"older report in v1").unwrap();
    }
    fs::write(&v2_report, b"old report in v2").unwrap();
    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    sqlx::query(
        "UPDATE publish_records SET local_pending_rename = ?, local_stored_at = ? WHERE id = ?",
    )
    .bind(temp_file.to_string_lossy().into_owned())
    .bind(OffsetDateTime::now_utc() - Duration::hours(1))
    .bind(first.publish_record_id)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("v2", &link).unwrap();
    cli.command = Command::PublishMaintenance;
    RepointedLink {
        crashed: CrashedRename {
            _temp: temp,
            cli,
            db_path,
            publish_record_id: first.publish_record_id,
            local_path,
            committed,
            temp_file,
        },
        output,
        link,
        v1_report,
        v2_report,
    }
}

/// R11-1, round 6 BLOCKER 1, on the real maintenance path: the report was
/// staged through `AI -> v1` and the rename was cut off; then `AI` was
/// repointed to `v2`. Renaming into the staging directory would put the
/// report where P no longer leads and clear the mark while P shows the old
/// report. `publish-maintenance` exits 1 naming both directories, keeps the
/// mark, leaves `v2`'s report and the temp file in `v1`; with the link back
/// on `v1` it completes the rename (exit 0).
#[cfg(unix)]
#[tokio::test]
async fn publish_maintenance_refuses_a_report_path_whose_link_was_repointed() {
    let case = repointed_link(true).await;
    let crashed = &case.crashed;

    let summary = publish_maintenance::run(&crashed.cli)
        .await
        .expect("publish-maintenance runs");

    assert_eq!(summary.exit_code(), ExitCode::RuntimeError, "{summary:?}");
    assert_eq!(summary.pending_renames_left.len(), 1);
    let left = &summary.pending_renames_left[0];
    assert_eq!(left.reason, "failed");
    let v1 = fs::canonicalize(case.output.join("v1/2026")).unwrap();
    let v2 = fs::canonicalize(case.output.join("v2/2026")).unwrap();
    for dir in [&v1, &v2] {
        assert!(
            left.detail.contains(&dir.display().to_string()),
            "{} in {}",
            dir.display(),
            left.detail
        );
    }
    assert!(
        pending_rename_of(&crashed.db_path, crashed.publish_record_id)
            .await
            .is_some()
    );
    assert_eq!(fs::read(&case.v2_report).unwrap(), b"old report in v2");
    assert!(crashed.temp_file.exists(), "the temp file stays in v1");

    // A link that leads nowhere: P's directory cannot be resolved.
    fs::remove_file(&case.link).unwrap();
    std::os::unix::fs::symlink("gone", &case.link).unwrap();
    let dangling = publish_maintenance::run(&crashed.cli)
        .await
        .expect("publish-maintenance runs");
    assert_eq!(dangling.exit_code(), ExitCode::RuntimeError);
    let detail = &dangling.pending_renames_left[0].detail;
    assert!(detail.contains("cannot be resolved"), "{detail}");
    assert!(detail.contains(&v1.display().to_string()), "{detail}");
    assert!(crashed.temp_file.exists());

    fs::remove_file(&case.link).unwrap();
    std::os::unix::fs::symlink("v1", &case.link).unwrap();
    let again = publish_maintenance::run(&crashed.cli)
        .await
        .expect("publish-maintenance runs");
    assert_eq!(again.exit_code(), ExitCode::Success, "{again:?}");
    assert_eq!(fs::read(&crashed.local_path).unwrap(), crashed.committed);
    assert_eq!(fs::read(&case.v1_report).unwrap(), crashed.committed);
}

/// R11-1, the temp-gone branch: the committed report already sits in `v1`
/// (the rename happened, clearing the mark did not), and `AI` now leads to
/// `v2`'s old report. Finding the committed bytes in the staging directory
/// is no proof that P holds them: exit 1, the mark kept; with the link back
/// on `v1`, exit 0.
#[cfg(unix)]
#[tokio::test]
async fn publish_maintenance_refuses_a_repointed_link_with_the_temp_gone() {
    let case = repointed_link(false).await;
    let crashed = &case.crashed;
    assert_eq!(fs::read(&case.v1_report).unwrap(), crashed.committed);

    let summary = publish_maintenance::run(&crashed.cli)
        .await
        .expect("publish-maintenance runs");

    assert_eq!(summary.exit_code(), ExitCode::RuntimeError, "{summary:?}");
    assert_eq!(summary.pending_renames_left[0].reason, "failed");
    assert!(
        pending_rename_of(&crashed.db_path, crashed.publish_record_id)
            .await
            .is_some()
    );
    assert_eq!(fs::read(&case.v2_report).unwrap(), b"old report in v2");

    fs::remove_file(&case.link).unwrap();
    std::os::unix::fs::symlink("v1", &case.link).unwrap();
    let again = publish_maintenance::run(&crashed.cli)
        .await
        .expect("publish-maintenance runs");
    assert_eq!(again.exit_code(), ExitCode::Success, "{again:?}");
    assert_eq!(
        pending_rename_of(&crashed.db_path, crashed.publish_record_id).await,
        None
    );
}

/// R11-3 (F4 c, round 6 PARTIAL): `--found <ID> --path <another canonical
/// path>` on a record with candidates is refused before anything is read;
/// the record it shows was never looked up, so its candidate status is
/// unknown — pretty and JSON — not "no" / `not_seen`.
#[tokio::test]
async fn a_refusal_before_any_read_shows_the_candidates_as_unknown() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    let id = insert_pending_record(&pool, "ai").await;
    sqlx::query(
        "UPDATE publish_records SET state = 'failed', last_error_kind = 'remote_write_unverified', \
         remote_target = 'o/r:main', unverified_write_path = 'archive/AI/2026/20260518.md', \
         unverified_write_blob_shas = '5bd1e5c0a5e6b0f6d7f3c1aa7c84b25f7e5ef1c2' WHERE id = ?",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let args = PublishAuditArgs {
        found: Some(id),
        path: Some("archive/AI/2026/copy.md".to_string()),
        ..PublishAuditArgs::default()
    };
    let mut cli = cli_for(temp.path(), "ai");
    cli.command = Command::PublishAudit(args.clone());

    let refused = publish_audit::run(&cli, &args).await.expect("audit runs");

    assert_eq!(refused.exit_code(), ExitCode::RuntimeError);
    let record = serde_json::to_value(&refused.records[0]).unwrap();
    assert_eq!(record["candidate_status"], "unknown", "{record}");
    assert_eq!(record["candidate_unknown"], true);
    let mut pretty = Vec::new();
    refused.render_pretty(&mut pretty).unwrap();
    let pretty = String::from_utf8(pretty).unwrap();
    assert!(pretty.contains("candidate seen: unknown"), "{pretty}");
    assert!(!pretty.contains("candidate seen: no"), "{pretty}");
}

/// R11-4 (round 6 PARTIAL R10-3): the final inventory lists EVERY record
/// with a pending rename. A record without a `local_path`, one whose
/// `local_stored_at` cannot be read, and one stored at the end of year 9999
/// (past R10-3's `9999-12-31T00:00` bound) each keep `publish-maintenance`
/// at exit 1.
#[tokio::test]
async fn publish_maintenance_lists_every_pending_rename() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    let first = insert_pending_record(&pool, "ai").await;
    let mut ids = Vec::new();
    for (n, local_path, stored_at) in [
        (0, "NULL", "'2026-01-01T00:00:00Z'"),
        (1, "'/out/garbled.md'", "'not a time'"),
        (2, "'/out/far.md'", "'9999-12-31T12:00:00Z'"),
    ] {
        let id = match n {
            0 => first,
            _ => sqlx::query_scalar::<_, i64>(
                "INSERT INTO publish_records (idempotency_key, category_key, report_date, \
                 target_timezone, render_version, selection_policy_version, state) \
                 SELECT 'listed-' || ?, category_key, report_date, target_timezone, \
                 render_version, selection_policy_version, 'pending' FROM publish_records \
                 WHERE id = ? RETURNING id",
            )
            .bind(n)
            .bind(first)
            .fetch_one(&pool)
            .await
            .unwrap(),
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE publish_records SET state = 'published_local', local_path = {local_path}, \
             local_pending_rename = '/out/.rss-ai-news.x.0.0.0.tmp', local_stored_at = {stored_at} \
             WHERE id = ?"
        )))
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        ids.push(id);
    }
    pool.close().await;
    let mut cli = cli_for(temp.path(), "ai");
    cli.command = Command::PublishMaintenance;

    let summary = publish_maintenance::run(&cli)
        .await
        .expect("publish-maintenance runs");

    assert_eq!(summary.exit_code(), ExitCode::RuntimeError, "{summary:?}");
    let listed = summary
        .pending_renames_left
        .iter()
        .map(|left| (left.publish_record_id, left.reason))
        .collect::<Vec<_>>();
    assert_eq!(
        listed,
        vec![
            (ids[0], "failed"),
            (ids[1], "failed"),
            (ids[2], "within_lease")
        ],
        "{summary:?}"
    );
    assert!(
        summary.pending_renames_left[0]
            .detail
            .contains("local_path"),
        "{summary:?}"
    );
    assert!(
        summary.pending_renames_left[1]
            .detail
            .contains("local_stored_at"),
        "{summary:?}"
    );
}

/// R21-1 (W1, Y1): keys `123` and `'123'` (which sqlite3's interactive mode
/// displays alike), one record each on the same date. `publish --from-record
/// <the 123 record> --force` force-publishes `123` only: a new `123` record;
/// the `'123'` record and its report directory untouched; the summary names
/// what it used, escaped. Without `--force`, `--from-record <the '123'
/// record>` is the plain same-day `publish` of `'123'`: that record again.
#[tokio::test]
async fn publish_from_record_publishes_the_records_own_category_and_date() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    set_category_key(temp.path(), "ai", "123");
    set_category_key(temp.path(), "math", "'123'");
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "123").await;
    pool.close().await;
    let plain = cli_for(temp.path(), "123");
    let digits = publish::run(&plain, publish_args(&plain))
        .await
        .expect("publish 123");
    let plain = cli_for(temp.path(), "'123'");
    let quoted = publish::run(&plain, publish_args(&plain))
        .await
        .expect("publish '123'");
    let quoted_before = records_of(&db_path, "'123'").await;
    assert_eq!(quoted_before.len(), 1);

    let cli = from_record_cli(temp.path(), digits.publish_record_id, true);
    let forced = publish::run(&cli, publish_args(&cli))
        .await
        .expect("--from-record runs");

    assert_eq!(
        (
            forced.category.as_str(),
            forced.date.as_str(),
            forced.forced
        ),
        ("123", REPORT_DATE, true)
    );
    assert_eq!(forced.from_record, Some(digits.publish_record_id));
    assert_ne!(forced.publish_record_id, digits.publish_record_id);
    assert_eq!(
        records_of(&db_path, "123").await.len(),
        2,
        "one forced record"
    );
    assert_eq!(records_of(&db_path, "'123'").await, quoted_before);
    assert!(!temp.path().join("output").join("'123'").exists());
    let mut pretty = Vec::new();
    forced.render_pretty(&mut pretty).unwrap();
    let pretty = String::from_utf8(pretty).unwrap();
    assert!(
        pretty.contains(&format!(
            "  Record:   from publish record {}: category \"123\", date \"{REPORT_DATE}\"\n",
            digits.publish_record_id
        )),
        "{pretty}"
    );
    let json = serde_json::to_value(&forced).unwrap();
    assert_eq!(
        (&json["category"], &json["from_record"]),
        (&json!("123"), &json!(digits.publish_record_id))
    );

    let cli = from_record_cli(temp.path(), quoted.publish_record_id, false);
    let again = publish::run(&cli, publish_args(&cli))
        .await
        .expect("--from-record runs");

    assert_eq!(
        (again.category.as_str(), again.publish_record_id),
        ("'123'", quoted.publish_record_id)
    );
    assert_eq!(records_of(&db_path, "123").await.len(), 2);
    assert_eq!(records_of(&db_path, "'123'").await.len(), 1);
    let mut pretty = Vec::new();
    again.render_pretty(&mut pretty).unwrap();
    assert!(
        String::from_utf8(pretty)
            .unwrap()
            .contains("category \"'123'\""),
        "escaped"
    );
}

/// R21-1: `--from-record --force` of an unknown record, of one whose
/// category the configuration does not hold, or of one whose date is not
/// `YYYY-MM-DD` is refused (exit 1) before the maintenance and the `--force`
/// trace: no record, rule version or event is added and the report is
/// unchanged. One category is configured, so falling back to the only one
/// would show; the unconfigured keys are `math` and `ai` followed by a NUL
/// (an old database can hold it, a display truncates it to `ai`), shown
/// escaped, as is the bad date (with a newline).
#[tokio::test]
async fn publish_from_record_refuses_an_unknown_record_or_an_unconfigured_category() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    fs::remove_file(temp.path().join("categories").join("math.toml")).unwrap();
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "ai").await;
    pool.close().await;
    let cli = cli_for(temp.path(), "ai");
    let first = publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");
    let local_path = first.local_path.clone().expect("local path");
    let report = fs::read(&local_path).unwrap();
    let math = insert_record_like(&db_path, first.publish_record_id, "math", None).await;
    let nul = insert_record_like(&db_path, first.publish_record_id, "ai\u{0}", None).await;
    let bad_date = insert_record_like(
        &db_path,
        first.publish_record_id,
        "ai",
        Some("2026-05-18\n"),
    )
    .await;
    let counts = table_counts(&db_path).await;
    let unknown = nul + 1000;

    for (id, kind, message) in [
        (
            unknown,
            "publish_record_not_found",
            format!("publish record not found: id:{unknown}"),
        ),
        (
            math,
            "runtime",
            format!(
                "config: publish record {math} has category \"math\", which the loaded \
                 configuration does not hold; nothing was published (stop and hand off)"
            ),
        ),
        (
            nul,
            "runtime",
            format!(
                "config: publish record {nul} has category \"ai\\0\", which the loaded \
                 configuration does not hold; nothing was published (stop and hand off)"
            ),
        ),
        (
            bad_date,
            "runtime",
            "config: invalid date \"2026-05-18\\n\"; expected YYYY-MM-DD".to_string(),
        ),
    ] {
        let cli = from_record_cli(temp.path(), id, true);
        let error = publish::run(&cli, publish_args(&cli))
            .await
            .expect_err("refused");

        assert_eq!(
            (error.error_kind(), error.exit_code()),
            (kind, ExitCode::RuntimeError),
            "{error}"
        );
        assert_eq!(error.display_user(), message);
        assert_eq!(table_counts(&db_path).await, counts, "{message}");
    }
    assert_eq!(fs::read(&local_path).unwrap(), report);
}

/// R21-1: a refused `--from-record` runs no maintenance: a crash left a
/// committed report in its temp file and an old report at P, the commit
/// older than a lease, which any publish's maintenance would rename into
/// place. `--from-record <unknown> --force` is refused and leaves both, and
/// the mark, as they were.
#[tokio::test]
async fn publish_from_record_refused_runs_no_maintenance() {
    let crashed = crashed_rename(true).await;
    let cli = from_record_cli(
        &crashed.cli.config_dir,
        crashed.publish_record_id + 1000,
        true,
    );

    let error = publish::run(&cli, publish_args(&cli))
        .await
        .expect_err("refused");

    assert_eq!(error.error_kind(), "publish_record_not_found", "{error}");
    assert_eq!(fs::read(&crashed.local_path).unwrap(), b"old report");
    assert_eq!(fs::read(&crashed.temp_file).unwrap(), crashed.committed);
    assert!(
        pending_rename_of(&crashed.db_path, crashed.publish_record_id)
            .await
            .is_some(),
        "mark kept"
    );
}

/// R21-1: `--from-record` with `--category` or `--date` is refused (exit 2)
/// before the configuration is loaded (there is none here). clap refuses
/// `--date` too; the top-level `--category` only the command sees.
#[tokio::test]
async fn publish_from_record_refuses_a_given_category_or_date() {
    let temp = TempDir::new().expect("temp dir");
    let absent = temp.path().join("absent");
    let mut with_category = from_record_cli(&absent, 1, true);
    with_category.category = Some("ai".to_string());
    let mut with_date = from_record_cli(&absent, 1, true);
    if let Command::Publish(args) = &mut with_date.command {
        args.shared.date = Some(REPORT_DATE.to_string());
    }

    for (cli, flag) in [(with_category, "--category"), (with_date, "--date")] {
        let error = publish::run(&cli, publish_args(&cli))
            .await
            .expect_err("refused");

        assert_eq!(
            (error.error_kind(), error.exit_code()),
            ("publish_from_record_conflict", ExitCode::UserError)
        );
        assert_eq!(
            error.display_user(),
            format!(
                "publish --from-record takes the category and the date from the record; \
                 remove {flag}; nothing was run"
            )
        );
    }
    assert!(!absent.exists());
}

/// R22-2: `--category` with `publish --from-record` is refused before
/// logging starts: with `--log-file <dir>/x.log` the directory is not
/// created, and the exit code is 2. The configuration directory does not
/// exist either, so nothing else ran.
#[tokio::test]
async fn publish_from_record_conflict_is_refused_before_the_log_file() {
    let temp = TempDir::new().expect("temp dir");
    let logs = temp.path().join("logs");
    let log_file = logs.join("x.log");
    let cli = Cli::try_parse_from([
        "rss-ai-news",
        "--config-dir",
        temp.path().join("absent").to_str().unwrap(),
        "--log-file",
        log_file.to_str().unwrap(),
        "--category",
        "ai",
        "publish",
        "--from-record",
        "1",
    ])
    .expect("parse");

    let exit = rss_ai_news_cli::run_with(cli).await;

    assert_eq!(exit, ExitCode::UserError);
    assert!(!logs.exists(), "the log directory was created");
}

/// R21-2 (W1, Y3): `rebuild-report --publish-id <ID> --to-registered-path`
/// writes the report at exactly the path the record registered, read from
/// the record: one holding `"`, `'`, `$`, `\`, spaces and `é` gets the
/// committed bytes through the atomic replace (the old file there is
/// replaced), and nothing else appears in its directory.
#[cfg(unix)]
#[tokio::test]
async fn rebuild_report_to_the_registered_path_writes_exactly_there() {
    let case = rebuildable().await;
    let dir = case.temp.path().join("registered");
    fs::create_dir(&dir).unwrap();
    let registered = dir.join("r \"d\" 'q' $HOME \\b é.md");
    fs::write(&registered, b"old bytes").unwrap();
    set_local_path(&case, Some(registered.to_str().unwrap())).await;
    let (cli, args) = registered_cli(&case);

    let summary = rebuild_report::run(&cli, &args)
        .await
        .expect("rebuild-report runs");

    assert_eq!(fs::read(&registered).unwrap(), case.committed);
    assert_eq!(summary.output_path.as_deref(), registered.to_str());
    assert_eq!(summary.markdown, None);
    let names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![registered.file_name().unwrap().to_os_string()]);
}

/// R21-2: `--to-registered-path` for a record that registered no path (or an
/// empty one), or a path with a control character (registered before T2), is
/// refused (exit 1, stop and hand off, the path escaped) and writes nothing.
#[cfg(unix)]
#[tokio::test]
async fn rebuild_report_to_the_registered_path_refuses_what_it_cannot_write() {
    let case = rebuildable().await;
    let id = case.publish_record_id;
    let tab = case.temp.path().join("a\tb.md");
    let tab_shown = format!("{:?}", tab.to_str().unwrap());

    let no_path = format!(
        "rebuild-report --to-registered-path: publish record {id} has no registered report \
         path; nothing was written (stop and hand off)"
    );
    for (local_path, message) in [
        (None, no_path.clone()),
        (Some(""), no_path.clone()),
        (
            Some(tab.to_str().unwrap()),
            format!(
                "rebuild-report --to-registered-path: the registered report path of publish \
                 record {id}, {tab_shown}, contains a control character (registered before \
                 such paths were rejected); nothing was written (stop and hand off)"
            ),
        ),
    ] {
        set_local_path(&case, local_path).await;
        let (cli, args) = registered_cli(&case);

        let error = rebuild_report::run(&cli, &args).await.expect_err("refused");

        assert_eq!(
            (error.error_kind(), error.exit_code()),
            ("rebuild_registered_path_unusable", ExitCode::RuntimeError)
        );
        assert_eq!(error.display_user(), message);
        assert!(!tab.exists());
    }
}

/// R21-2 follow-up: a symbolic link at the registered path is refused as for
/// `--output` (exit 1, `rebuild_output_not_a_regular_file`), and the message
/// names the flag the operator gave, `--to-registered-path`. Nothing is
/// written: the link and its target are unchanged and no other file appears.
#[cfg(unix)]
#[tokio::test]
async fn rebuild_report_to_a_registered_symlink_is_refused_naming_the_flag() {
    let case = rebuildable().await;
    let dir = case.temp.path().join("registered");
    fs::create_dir(&dir).unwrap();
    let q = dir.join("q.md");
    fs::write(&q, b"q stays").unwrap();
    let p = dir.join("p.md");
    std::os::unix::fs::symlink(&q, &p).unwrap();
    set_local_path(&case, Some(p.to_str().unwrap())).await;
    let (cli, args) = registered_cli(&case);

    let error = rebuild_report::run(&cli, &args).await.expect_err("refused");

    assert_eq!(
        (error.error_kind(), error.exit_code()),
        ("rebuild_output_not_a_regular_file", ExitCode::RuntimeError)
    );
    assert_eq!(
        error.display_user(),
        format!(
            "rebuild-report --to-registered-path {}: it is a symlink, not a regular file; \
             nothing was written and it was not opened (inspect it; replace or remove it only \
             deliberately, then run again)",
            p.display()
        )
    );
    assert_eq!(fs::read(&q).unwrap(), b"q stays");
    assert!(fs::symlink_metadata(&p).unwrap().file_type().is_symlink());
    let mut names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, vec!["p.md", "q.md"]);
}

/// R11-5: a published local record, and the `rebuild-report --publish-id
/// <id> --output <path>` invocation for it.
struct Rebuildable {
    temp: TempDir,
    publish_record_id: i64,
    committed: Vec<u8>,
}

async fn rebuildable() -> Rebuildable {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "ai").await;
    pool.close().await;
    let cli = cli_for(temp.path(), "ai");
    let first = publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");
    let committed = fs::read(first.local_path.as_deref().expect("local path")).unwrap();
    Rebuildable {
        temp,
        publish_record_id: first.publish_record_id,
        committed,
    }
}

/// R21-1: `publish --from-record <id>` (local only), as parsed: no
/// `--category`, no `--date`.
fn from_record_cli(config_dir: &Path, id: i64, force: bool) -> Cli {
    let mut argv = vec!["rss-ai-news".to_string(), "--config-dir".to_string()];
    argv.push(config_dir.to_string_lossy().into_owned());
    argv.extend(["publish", "--local-only", "--from-record"].map(String::from));
    argv.push(id.to_string());
    if force {
        argv.push("--force".to_string());
    }
    let mut cli = Cli::try_parse_from(argv).expect("parse");
    cli.output_format = OutputFormat::Json;
    cli
}

/// R21-1: the category key in `categories/<file>.toml` (the file name stays).
fn set_category_key(root: &Path, file: &str, key: &str) {
    let path = root.join("categories").join(format!("{file}.toml"));
    let toml = fs::read_to_string(&path).unwrap();
    let old = format!("key = \"{file}\"\n");
    assert_eq!(toml.matches(&old).count(), 1, "{toml}");
    fs::write(&path, toml.replace(&old, &format!("key = \"{key}\"\n"))).unwrap();
}

/// R21-1: the publish records of `category`, as (id, state, render version,
/// updated at).
async fn records_of(db_path: &Path, category: &str) -> Vec<(i64, String, i64, String)> {
    let pool = build_sqlite_pool(db_path, 1, 5_000).await.expect("pool");
    let rows = sqlx::query_as(
        "SELECT id, state, render_version, CAST(updated_at AS TEXT) FROM publish_records \
         WHERE category_key = ? ORDER BY id",
    )
    .bind(category)
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    rows
}

/// R21-1: a pending record of `category` on the rule versions and (unless
/// `report_date` is given) the date of record `like`.
async fn insert_record_like(
    db_path: &Path,
    like: i64,
    category: &str,
    report_date: Option<&str>,
) -> i64 {
    let pool = build_sqlite_pool(db_path, 1, 5_000).await.expect("pool");
    let id = sqlx::query_scalar(
        "INSERT INTO publish_records (idempotency_key, category_key, report_date, \
         target_timezone, render_version, selection_policy_version, state) \
         SELECT ?, ?, COALESCE(?, report_date), target_timezone, render_version, \
         selection_policy_version, 'pending' FROM publish_records WHERE id = ? RETURNING id",
    )
    .bind(format!("like-{like}-{category}-{report_date:?}"))
    .bind(category)
    .bind(report_date)
    .bind(like)
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    id
}

/// R21-1: the rows of `publish_records`, `rule_versions` and `run_events`.
async fn table_counts(db_path: &Path) -> (i64, i64, i64) {
    let pool = build_sqlite_pool(db_path, 1, 5_000).await.expect("pool");
    let counts = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM publish_records), (SELECT COUNT(*) FROM rule_versions), \
         (SELECT COUNT(*) FROM run_events)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    counts
}

/// R21-2: the registered report path of the rebuildable record.
async fn set_local_path(case: &Rebuildable, local_path: Option<&str>) {
    let pool = build_sqlite_pool(&case.temp.path().join("rss.sqlite"), 1, 5_000)
        .await
        .expect("pool");
    sqlx::query("UPDATE publish_records SET local_path = ? WHERE id = ?")
        .bind(local_path)
        .bind(case.publish_record_id)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

/// R21-2: `rebuild-report --publish-id <id> --to-registered-path`, as parsed.
fn registered_cli(case: &Rebuildable) -> (Cli, RebuildReportArgs) {
    let id = case.publish_record_id.to_string();
    let mut cli = Cli::try_parse_from([
        "rss-ai-news",
        "rebuild-report",
        "--publish-id",
        &id,
        "--to-registered-path",
    ])
    .expect("parse");
    cli.config_dir = case.temp.path().to_path_buf();
    cli.output_format = OutputFormat::Json;
    let Command::RebuildReport(args) = cli.command.clone() else {
        unreachable!()
    };
    (cli, args)
}

fn rebuild_cli(case: &Rebuildable, output: &Path) -> (Cli, RebuildReportArgs) {
    let args = RebuildReportArgs {
        publish_id: Some(case.publish_record_id),
        date: None,
        output: Some(output.to_path_buf()),
        to_registered_path: false,
    };
    let mut cli = cli_for(case.temp.path(), "ai");
    cli.command = Command::RebuildReport(args.clone());
    (cli, args)
}

/// R11-5, round 6 dry-run BLOCKER 2: `--output P` where P is a symlink to
/// Q. Writing would go through the link into Q. Refused (exit 1), nothing
/// written: Q unchanged, P still the link.
#[cfg(unix)]
#[tokio::test]
async fn rebuild_report_refuses_an_output_that_is_a_symlink() {
    let case = rebuildable().await;
    let q = case.temp.path().join("q.md");
    fs::write(&q, b"q stays").unwrap();
    let p = case.temp.path().join("p.md");
    std::os::unix::fs::symlink(&q, &p).unwrap();
    let (cli, args) = rebuild_cli(&case, &p);

    let refused = rebuild_report::run(&cli, &args).await;

    let error = refused.expect_err("refused");
    assert_eq!(error.exit_code(), ExitCode::RuntimeError, "{error}");
    assert!(error.display_user().contains("symlink"), "{error}");
    assert!(
        error
            .display_user()
            .starts_with(&format!("rebuild-report --output {}: ", p.display())),
        "{error}"
    );
    assert_eq!(fs::read(&q).unwrap(), b"q stays");
    assert!(fs::symlink_metadata(&p).unwrap().file_type().is_symlink());
}

/// Opens the FIFO at `path` for reading on another thread when dropped, so a
/// writer blocked on it (the behaviour under test failing) can finish.
struct FifoReaderOnDrop(std::path::PathBuf);

impl Drop for FifoReaderOnDrop {
    fn drop(&mut self) {
        let path = self.0.clone();
        std::thread::spawn(move || drop(fs::File::open(path)));
    }
}

/// R11-5: `--output P` where P is a FIFO nobody reads. Opening it to write
/// would wait for a reader forever. Refused within the test's time limit,
/// P never opened.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebuild_report_refuses_an_output_that_is_a_fifo() {
    let case = rebuildable().await;
    let p = case.temp.path().join("fifo.md");
    let made = std::process::Command::new("mkfifo")
        .arg(&p)
        .status()
        .unwrap();
    assert!(made.success());
    let _reader = FifoReaderOnDrop(p.clone());
    let (cli, args) = rebuild_cli(&case, &p);

    let run = tokio::spawn(async move {
        rebuild_report::run(&cli, &args)
            .await
            .map_err(|error| (error.exit_code(), error.display_user()))
    });
    let refused = tokio::time::timeout(std::time::Duration::from_secs(10), run).await;

    let refused = refused.expect("rebuild-report waited on the FIFO").unwrap();
    let (code, message) = refused.expect_err("refused");
    assert_eq!(code, ExitCode::RuntimeError, "{message}");
    assert!(message.contains("FIFO"), "{message}");
}

/// R11-5: `--output P` over a regular 0640 file: replaced atomically — a new
/// file renamed over P (a hard link to the old P keeps the old bytes),
/// with P's mode (0640) and the rebuilt bytes; no temp file left.
#[cfg(unix)]
#[tokio::test]
async fn rebuild_report_replaces_a_regular_output_atomically_keeping_its_mode() {
    use std::os::unix::fs::PermissionsExt;
    let case = rebuildable().await;
    let dir = case.temp.path().join("out");
    fs::create_dir(&dir).unwrap();
    let p = dir.join("p.md");
    fs::write(&p, b"old bytes").unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
    let old = dir.join("old-link.md");
    fs::hard_link(&p, &old).unwrap();
    let (cli, args) = rebuild_cli(&case, &p);

    rebuild_report::run(&cli, &args)
        .await
        .expect("rebuild-report runs");

    assert_eq!(fs::read(&p).unwrap(), case.committed);
    assert_eq!(
        fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(
        fs::read(&old).unwrap(),
        b"old bytes",
        "a new file, renamed over P"
    );
    let left: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left.len(), 2, "{left:?}");
}

/// R12-2 (round 7, both reports' PARTIAL): an old record on P whose
/// `local_stored_at` is NULL (only a manual edit can leave that) and whose
/// temp file can still be renamed, and a newer local publish on P whose
/// bytes are at P. A NULL commit time is not "due": the work pass must not
/// rename the old temp over the newer report. `publish-maintenance` exits 1
/// listing the old record `failed`, P keeps the newer bytes, the old mark
/// stays.
#[tokio::test]
async fn publish_maintenance_does_not_rename_a_store_without_a_commit_time() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "ai").await;
    pool.close().await;
    let mut cli = cli_for(temp.path(), "ai");
    let newer = publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");
    let local_path = newer.local_path.clone().expect("local path");
    let newer_bytes = fs::read(&local_path).expect("report");
    let dir = fs::canonicalize(Path::new(&local_path).parent().unwrap()).unwrap();
    let old_temp = dir.join(format!(
        ".rss-ai-news.{}.0.0.0.tmp",
        rss_ai_news_publish::git_blob_sha(b"old report")
    ));
    fs::write(&old_temp, b"old report").unwrap();
    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    let old: i64 = sqlx::query_scalar(
        "INSERT INTO publish_records (idempotency_key, category_key, report_date, \
         target_timezone, render_version, selection_policy_version, state, local_path, \
         local_pending_rename, local_stored_at) \
         SELECT 'manual-old', category_key, report_date, target_timezone, render_version, \
         selection_policy_version, 'published_local', local_path, ?, NULL \
         FROM publish_records WHERE id = ? RETURNING id",
    )
    .bind(old_temp.to_string_lossy().into_owned())
    .bind(newer.publish_record_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    cli.command = Command::PublishMaintenance;

    let summary = publish_maintenance::run(&cli)
        .await
        .expect("publish-maintenance runs");

    assert_eq!(
        fs::read(&local_path).unwrap(),
        newer_bytes,
        "P keeps the newer bytes"
    );
    assert_eq!(summary.exit_code(), ExitCode::RuntimeError, "{summary:?}");
    assert_eq!(
        summary
            .pending_renames_left
            .iter()
            .map(|left| (left.publish_record_id, left.reason))
            .collect::<Vec<_>>(),
        vec![(old, "failed")]
    );
    assert!(
        summary.pending_renames_left[0]
            .detail
            .contains("local_stored_at is missing or unreadable"),
        "{summary:?}"
    );
    assert!(
        pending_rename_of(&db_path, old).await.is_some(),
        "mark kept"
    );
    assert!(old_temp.exists());
}

/// R10-3 (F2) through the real CLI: `publish-maintenance` completes a
/// rename the crash left (after one lease): exit 0, P holds the committed
/// bytes, and P keeps the mode of the file it replaced (0644).
#[cfg(unix)]
#[tokio::test]
async fn publish_maintenance_completes_a_rename_keeping_the_replaced_mode() {
    use std::os::unix::fs::PermissionsExt;
    let crashed = crashed_rename(true).await;
    fs::set_permissions(&crashed.local_path, fs::Permissions::from_mode(0o644)).unwrap();

    let summary = publish_maintenance::run(&crashed.cli)
        .await
        .expect("publish-maintenance runs");

    assert_eq!(summary.exit_code(), ExitCode::Success, "{summary:?}");
    assert!(summary.pending_renames_left.is_empty());
    assert_eq!(fs::read(&crashed.local_path).unwrap(), crashed.committed);
    assert_eq!(
        fs::metadata(&crashed.local_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    assert!(!crashed.temp_file.exists());
    assert_eq!(
        pending_rename_of(&crashed.db_path, crashed.publish_record_id).await,
        None
    );
}

/// R10-3 (F2) through the real CLI: the temp file is gone and P still holds
/// the old report. `publish-maintenance` exits 1, keeps the mark, and names
/// the record, P, the reason and the `rebuild-report` command.
#[tokio::test]
async fn publish_maintenance_exits_1_while_a_report_is_not_in_place() {
    let crashed = crashed_rename(false).await;

    let summary = publish_maintenance::run(&crashed.cli)
        .await
        .expect("publish-maintenance runs");

    assert_eq!(summary.exit_code(), ExitCode::RuntimeError, "{summary:?}");
    assert_eq!(summary.pending_renames_left.len(), 1);
    let left = &summary.pending_renames_left[0];
    assert_eq!(left.publish_record_id, crashed.publish_record_id);
    assert_eq!(
        left.local_path.as_deref(),
        Some(crashed.local_path.as_str())
    );
    assert_eq!(left.reason, "report_missing");
    let hint = left.hint.clone().expect("hint");
    assert_eq!(
        hint,
        format!(
            "rss-ai-news rebuild-report --publish-id {} --to-registered-path",
            crashed.publish_record_id
        )
    );
    let mut pretty = Vec::new();
    summary.render_pretty(&mut pretty).unwrap();
    let pretty = String::from_utf8(pretty).unwrap();
    assert!(
        pretty.contains(&format!(
            "record {} {} (report_missing)",
            crashed.publish_record_id, crashed.local_path
        )),
        "{pretty}"
    );
    assert_eq!(fs::read(&crashed.local_path).unwrap(), b"old report");
    assert!(
        pending_rename_of(&crashed.db_path, crashed.publish_record_id)
            .await
            .is_some(),
        "mark kept"
    );

    // R21-3 (W1, Y3): the hint, run word for word as printed (nothing to
    // unquote), writes the committed report at P; the next pass clears the
    // mark.
    let mut rebuild = Cli::try_parse_from(hint.split_whitespace()).expect("the hint parses");
    rebuild.config_dir = crashed.cli.config_dir.clone();
    let Command::RebuildReport(args) = rebuild.command.clone() else {
        panic!("{hint}")
    };
    rebuild_report::run(&rebuild, &args)
        .await
        .expect("the hint runs");
    assert_eq!(fs::read(&crashed.local_path).unwrap(), crashed.committed);
    let summary = publish_maintenance::run(&crashed.cli)
        .await
        .expect("publish-maintenance runs");
    assert_eq!(summary.exit_code(), ExitCode::Success, "{summary:?}");
    assert_eq!(
        pending_rename_of(&crashed.db_path, crashed.publish_record_id).await,
        None
    );
}

/// R10-3: a store committed less than one publish lease ago is left to its
/// own run: listed `within_lease` (exit 1), untouched.
#[tokio::test]
async fn publish_maintenance_lists_a_store_within_its_lease() {
    let crashed = crashed_rename(true).await;
    let pool = build_sqlite_pool(&crashed.db_path, 1, 5_000)
        .await
        .expect("pool");
    sqlx::query("UPDATE publish_records SET local_stored_at = ? WHERE id = ?")
        .bind(OffsetDateTime::now_utc())
        .bind(crashed.publish_record_id)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let summary = publish_maintenance::run(&crashed.cli)
        .await
        .expect("publish-maintenance runs");

    assert_eq!(summary.exit_code(), ExitCode::RuntimeError);
    assert_eq!(
        summary
            .pending_renames_left
            .iter()
            .map(|left| (left.publish_record_id, left.reason))
            .collect::<Vec<_>>(),
        vec![(crashed.publish_record_id, "within_lease")]
    );
    assert!(crashed.temp_file.exists(), "untouched");
}

/// R9 Q10 (b): the `publish-audit` listing opens storage read-only: no
/// migration, no config rotation (a listing writes nothing).
#[tokio::test]
async fn publish_audit_listing_writes_nothing() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    let configs = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM rule_versions WHERE kind = 'config'")
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let before = configs().await;
    let mut cli = cli_for(temp.path(), "ai");
    let args = PublishAuditArgs::default();
    cli.command = Command::PublishAudit(args.clone());

    let listed = publish_audit::run(&cli, &args).await.expect("lists");

    assert_eq!(listed.exit_code(), ExitCode::Success);
    assert_eq!(configs().await, before, "no config rotation");
    pool.close().await;
}

/// R9 Q12 (b), dry run 3 #1 through the real CLI: a quarantined record of
/// today holds article X; `publish-audit --absent` releases it, the plain
/// `publish` of the day meets the failed record, and `publish --date D
/// --force` (the production rule-version path: a new pending render) puts
/// X into the new report.
#[tokio::test]
async fn audit_absent_then_forced_publish_puts_the_released_article_in_the_new_report() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("rss.sqlite");
    write_config(temp.path(), &db_path, &temp.path().join("output"));
    let pool = migrated_pool(&db_path).await;
    seed_persisted_article(&pool, "ai").await;
    pool.close().await;
    let cli = cli_for(temp.path(), "ai");
    let first = publish::run(&cli, publish_args(&cli))
        .await
        .expect("publish runs");
    assert_eq!(first.items, 1);
    // The upgrade quarantined it: a legacy failed-unknown record whose
    // article is still ready.
    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    let article: i64 =
        sqlx::query_scalar("SELECT article_id FROM publish_items WHERE publish_record_id = ?")
            .bind(first.publish_record_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "UPDATE publish_records SET state = 'failed', last_error_kind = 'remote_write_unverified', \
         remote_target = 'o/r:main', local_stored_at = ? WHERE id = ?",
    )
    .bind(OffsetDateTime::now_utc())
    .bind(first.publish_record_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE articles SET state = 'ready_for_publish' WHERE id = ?")
        .bind(article)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let absent = PublishAuditArgs {
        absent: Some(first.publish_record_id),
        ..Default::default()
    };
    let mut audit_cli = cli_for(temp.path(), "ai");
    audit_cli.command = Command::PublishAudit(absent.clone());
    let confirmed = publish_audit::run(&audit_cli, &absent)
        .await
        .expect("audit");
    assert_eq!(confirmed.exit_code(), ExitCode::Success, "{confirmed:?}");
    let plain = publish::run(&cli, publish_args(&cli)).await;
    assert!(
        format!("{plain:?}").contains("PublishConflict"),
        "the plain publish meets the failed record: {plain:?}"
    );

    let mut force_cli = cli_for(temp.path(), "ai");
    force_cli.command = Command::Publish(PublishOneArgs {
        shared: PublishArgs {
            date: Some(REPORT_DATE.to_string()),
            local_only: true,
            force: true,
        },
        from_record: None,
        resume_record: None,
    });
    let forced = publish::run(&force_cli, publish_args(&force_cli))
        .await
        .expect("forced publish runs");

    assert_eq!(forced.exit_code(), ExitCode::Success, "{forced:?}");
    assert_ne!(forced.publish_record_id, first.publish_record_id);
    let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
    let in_report: Vec<i64> =
        sqlx::query_scalar("SELECT article_id FROM publish_items WHERE publish_record_id = ?")
            .bind(forced.publish_record_id)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        in_report,
        vec![article],
        "the released article is in the new report"
    );
    let render_status: String = sqlx::query_scalar(
        "SELECT status FROM rule_versions WHERE id = (SELECT render_version FROM publish_records WHERE id = ?)",
    )
    .bind(forced.publish_record_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(render_status, "pending", "the production --force render");
    let report = fs::read_to_string(forced.local_path.unwrap()).unwrap();
    assert!(report.contains("Title"), "{report}");
}
async fn migrated_pool(db_path: &Path) -> sqlx::SqlitePool {
    let pool = build_sqlite_pool(db_path, 1, 5_000).await.expect("pool");
    run_migrations(&StoragePool::Sqlite(pool.clone()))
        .await
        .expect("migrations");
    pool
}

async fn insert_pending_record(pool: &sqlx::SqlitePool, category: &str) -> i64 {
    let render = insert_rule(pool, "render", category).await;
    let selection = insert_rule(pool, "selection_policy", category).await;
    sqlx::query_scalar::<_, i64>(
        "INSERT INTO publish_records (idempotency_key, category_key, report_date, target_timezone, render_version, selection_policy_version, state) VALUES (?, ?, ?, 'Asia/Shanghai', ?, ?, 'pending') RETURNING id",
    )
    .bind(format!("foreign-{category}"))
    .bind(category)
    .bind(REPORT_DATE)
    .bind(render)
    .bind(selection)
    .fetch_one(pool)
    .await
    .expect("insert publish record")
}

async fn insert_rule(pool: &sqlx::SqlitePool, kind: &str, suffix: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "INSERT INTO rule_versions (kind, version_tag, description, payload_sha256) VALUES (?, ?, 'test', ?) RETURNING id",
    )
    .bind(kind)
    .bind(format!("{kind}-{suffix}"))
    .bind(format!("sha-{kind}-{suffix}"))
    .fetch_one(pool)
    .await
    .expect("rule")
}

fn cli_for(config_dir: &Path, category: &str) -> Cli {
    Cli {
        config_dir: config_dir.to_path_buf(),
        db_path: None,
        log_level: "info".to_string(),
        log_format: LogFormat::Pretty,
        log_file: String::new(),
        metrics_bind: String::new(),
        output_format: OutputFormat::Json,
        dry_run: false,
        category: Some(category.to_string()),
        timezone: None,
        command: Command::Publish(PublishOneArgs {
            shared: PublishArgs {
                date: Some(REPORT_DATE.to_string()),
                local_only: true,
                force: false,
            },
            from_record: None,
            resume_record: None,
        }),
    }
}

fn publish_args(cli: &Cli) -> &PublishOneArgs {
    match &cli.command {
        Command::Publish(args) => args,
        _ => panic!("expected publish command"),
    }
}

fn write_config(root: &Path, db_path: &Path, output_dir: &Path) {
    write_config_with(root, db_path, output_dir, false);
}

/// `ai_enabled = true` also points every category at an API-key env var that
/// is never set, so credential resolution fails per category without network.
fn write_config_with(root: &Path, db_path: &Path, output_dir: &Path, ai_enabled: bool) {
    fs::create_dir_all(root.join("categories")).expect("create categories");
    let db_path = db_path.to_string_lossy().replace('\\', "/");
    let output_dir = output_dir.to_string_lossy().replace('\\', "/");
    let artifact_dir = root.join("artifacts").to_string_lossy().replace('\\', "/");

    fs::write(
        root.join("app.toml"),
        format!(
            r#"
schema_version = "1"

[database]
driver = "sqlite"
sqlite_path = "{db_path}"
max_connections = 1
busy_timeout_ms = 5000

[http]
user_agent = "test"
timeout_seconds = 1
max_retries = 0
retry_backoff_base_ms = 1
concurrent_feeds = 1
concurrent_fetches = 1

[ai]
enabled = {ai_enabled}
model = "test-model"
max_tokens = 1024
temperature = 0.0
request_timeout_seconds = 1
max_input_chars = 1024

[ai.rate_limit]
requests_per_minute = 60
tokens_per_minute = 0

[publish]
target_timezone = "Asia/Shanghai"
github_owner = ""
github_repo = ""
github_branch = "main"
github_path_prefix = "archive"
local_output_dir = "{output_dir}"
include_unscored = true
max_items_per_report = 30
min_importance_score = 0

[publish.template]
path_template = "{{CATEGORY_KEY}}/{{YYYY}}/{{YYYYMMDD}}.md"
frontmatter_template = "---\ntitle: {{date}}\ndate: {{date}}\nexcerpt: {{excerpt_yaml}}\n---\n"
report_template = "{{frontmatter}}\n# {{title_md}}\n{{excerpt_block}}\n{{items}}"
item_template = '''
## {{item_title_md}}{{score_badge}}

- **Source:** `{{source_code}}` | [link]({{url_md}})

{{summary_blockquote}}

'''

[dedup]
enable_link_dedup = true
enable_content_dedup = true
link_normalizer_version = "1"

[extractor]
strategy_order = ["summary_fallback"]
max_body_bytes = 1048576
min_body_chars = 1

[lease]
fetch_duration_seconds = 600
ai_duration_seconds = 30
publish_duration_seconds = 30
reclaim_interval_seconds = 30

[retry]
feed_entry_max_attempts = 1
ai_max_attempts = 1
publish_max_attempts = 3

[artifact]
retention_policy = "off"
sample_rate = 1.0
inline_threshold_bytes = 65536
file_storage_dir = "{artifact_dir}"
ttl_days = 30

[observability]
log_level = "info"
log_format = "pretty"
log_file = ""
enable_metrics = false
metrics_bind = "127.0.0.1:9090"
"#
        ),
    )
    .expect("write app");

    let ai_override = if ai_enabled {
        "\n[category.ai_override]\napi_key_env = \"RSS_AI_NEWS_TEST_UNSET_KEY\"\n"
    } else {
        ""
    };
    for (key, name, priority) in [("ai", "AI", 10), ("math", "Math", 20)] {
        fs::write(
            root.join("categories").join(format!("{key}.toml")),
            format!(
                r#"
schema_version = "1"

[category]
key = "{key}"
display_name = "{name}"
priority = {priority}
{ai_override}
[[sources]]
key = "{key}-mock"
display_name = "Mock {name}"
feed_url = "https://example.test/{key}.xml"
feed_kind = "rss"
priority = 10
enabled = true
"#
            ),
        )
        .expect("write category");
    }
}
