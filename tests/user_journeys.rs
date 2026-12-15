//! Each invocation starts a fresh CLI process with the operator's files as its only shared state.
#[path = "user_journeys/backfill.rs"]
mod backfill;
#[path = "user_journeys/extract.rs"]
mod extract;
#[path = "user_journeys/ingest_dedup.rs"]
mod ingest_dedup;
#[path = "user_journeys/ingest_window.rs"]
mod ingest_window;
#[path = "user_journeys/metrics_bind.rs"]
mod metrics_bind;
#[path = "user_journeys/options.rs"]
mod options;
#[path = "user_journeys/resume_publish.rs"]
mod resume_publish;
#[path = "user_journeys/screening.rs"]
mod screening;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

const ARTICLE_TITLE: &str = "Acceptance article";
const SUMMARY: &str = "This summary came from the test provider.";

struct Site {
    root: TempDir,
    provider_url: String,
    database_url: Option<String>,
}

impl Site {
    fn new(provider_url: &str) -> Self {
        let root = TempDir::new().unwrap();
        let config = root.path().join("configs");
        fs::create_dir_all(config.join("categories")).unwrap();
        fs::create_dir(root.path().join("data")).unwrap();
        fs::write(
            config.join("app.toml"),
            include_str!("../configs/app.toml.example").replace(
                "retention_policy = \"on_failure\"",
                "retention_policy = \"always\"",
            ),
        )
        .unwrap();
        fs::write(
            config.join("categories/ai.toml"),
            format!(
                r#"schema_version = "1"
[category]
key = "ai"
display_name = "AI"
priority = 10

[[sources]]
key = "fixture"
display_name = "Fixture"
feed_url = "{provider_url}/feed"
feed_kind = "rss"
priority = 1
enabled = true
"#
            ),
        )
        .unwrap();
        Self {
            root,
            provider_url: provider_url.into(),
            database_url: None,
        }
    }

    /// Read the actual persisted states through the CLI, independently of the
    /// counters reported by the command that claimed the batch.
    fn entry_states(&self) -> Vec<String> {
        let export = self.json(
            "recent-entries",
            &[
                "-C",
                "ai",
                "recent-entries",
                "--discovered-after",
                "1970-01-01T00:00:00Z",
            ],
            0,
            false,
        );
        let mut states = export["summary"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["state"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        states.sort();
        states
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn use_postgres(&mut self, url: String) {
        let path = self.path().join("configs/app.toml");
        let app = fs::read_to_string(&path).unwrap();
        assert!(app.contains("driver = \"sqlite\""));
        fs::write(
            path,
            app.replacen("driver = \"sqlite\"", "driver = \"postgres\"", 1),
        )
        .unwrap();
        self.database_url = Some(url);
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rss-ai-news"));
        command.current_dir(self.path());
        // Never inherit a live database, provider, credential or proxy.
        for key in [
            "DATABASE_URL",
            "OPENAI_API_KEY",
            "MISSING_JEV",
            "GITHUB_TOKEN",
            "RSSHUB_BASE_URL",
            "RSSHUB_ACCESS_KEY",
            "ALL_PROXY",
            "all_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
        ] {
            command.env_remove(key);
        }
        command.env("OPENAI_BASE_URL", &self.provider_url);
        if let Some(url) = &self.database_url {
            command.env("DATABASE_URL", url);
        }
        command
    }

    fn json(&self, name: &str, args: &[&str], exit: i32, has_key: bool) -> Value {
        let mut command = self.command();
        if has_key {
            command.env("OPENAI_API_KEY", "fixture-key");
        }
        let output = command
            .args(["--output-format", "json"])
            .args(args)
            .output()
            .unwrap();
        assert_exit(&output, exit, args);
        let envelope: Value = serde_json::from_slice(&output.stdout)
            .expect("stdout must be exactly one JSON document");
        assert_eq!(envelope["command"], name, "{envelope}");
        if exit == 0 {
            assert_eq!(envelope["status"], "success", "{envelope}");
            assert_eq!(envelope["errors"], json!([]), "{envelope}");
        } else {
            assert_eq!(envelope["status"], "error", "{envelope}");
            assert!(envelope["summary"].is_null(), "{envelope}");
            assert!(
                envelope["errors"].as_array().is_some_and(|e| !e.is_empty()),
                "{envelope}"
            );
        }
        envelope
    }
}

async fn postgres_site_database() -> (
    testcontainers_modules::testcontainers::ContainerAsync<
        testcontainers_modules::postgres::Postgres,
    >,
    String,
) {
    use testcontainers_modules::{
        postgres::Postgres,
        testcontainers::{ImageExt, runners::AsyncRunner},
    };
    let database = Postgres::default()
        .with_tag("16-alpine")
        .start()
        .await
        .unwrap();
    let host = database.get_host().await.unwrap();
    let port = database.get_host_port_ipv4(5432).await.unwrap();
    (
        database,
        format!("postgres://postgres:postgres@{host}:{port}/postgres"),
    )
}

fn run_publication<'a>(receipt: &'a Value, category: &str) -> &'a Value {
    receipt["summary"]["publish"]["categories"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["category"] == category))
        .unwrap_or_else(|| panic!("missing publish result for {category}: {receipt}"))
}

fn assert_exit(output: &Output, exit: i32, args: &[&str]) {
    assert_eq!(
        output.status.code(),
        Some(exit),
        "{args:?}\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn operator_flags_keep_the_migration_receipt_separate_from_logs() {
    let site = Site::new("http://127.0.0.1:1");
    fs::rename(site.path().join("configs"), site.path().join("selected")).unwrap();
    for level in ["debug", "error"] {
        let file = format!("data/{level}.db");
        let log = format!("logs/{level}.log");
        let args = [
            "-c",
            "selected",
            "--db-path",
            &file,
            "-o",
            "json",
            "--metrics-bind",
            "bad-address",
            "--log-level",
            level,
            "--log-format",
            "json",
            "--log-file",
            &log,
            "migrate",
            "run",
        ];
        let output = site
            .command()
            .env_remove("RUST_LOG")
            .args(args)
            .output()
            .unwrap();
        assert_exit(&output, 0, &args);
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["command"], "migrate");
        assert_eq!(receipt["status"], "success");
        assert!(
            !receipt["summary"]["applied_versions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(site.path().join(file).is_file());
        assert!(!site.path().join("data/rss-ai-news.db").exists());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("--metrics-bind") && stderr.contains("bad-address"),
            "{stderr}"
        );

        let prefix = format!("{level}.log.");
        // Rotation may cross midnight within one invocation.
        let files: Vec<_> = fs::read_dir(site.path().join("logs"))
            .unwrap()
            .map(Result::unwrap)
            .filter(|file| file.file_name().to_string_lossy().starts_with(&prefix))
            .collect();
        assert!(!files.is_empty(), "missing rotated file for {level}");
        let mut saw_debug = false;
        for file in files {
            for line in fs::read_to_string(file.path()).unwrap().lines() {
                let event: Value = serde_json::from_str(line).expect("JSON log event");
                let logged = event["level"].as_str().unwrap();
                if level == "error" {
                    assert_eq!(logged, "ERROR");
                }
                saw_debug |= logged == "DEBUG";
            }
        }
        assert_eq!(saw_debug, level == "debug");
    }
}

#[test]
fn invalid_processing_limits_name_the_option_before_opening_storage() {
    let site = Site::new("http://127.0.0.1:1");
    for (command, flag, value) in [
        ("decision-run", "--window-hours", "8761"),
        ("decision-run", "--max-requests", "0"),
        ("ai-run", "--batch-size", "0"),
        ("run", "--ai-batch-size", "10001"),
    ] {
        let args = [command, flag, value];
        let output = site.command().args(args).output().unwrap();
        assert_exit(&output, 2, &args);
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(flag) && error.contains(value), "{error}");
        assert!(!site.path().join("data/rss-ai-news.db").exists());
    }
}

#[test]
fn configuration_failure_then_correction_has_actionable_feedback() {
    // validate-config checks credentials without connecting to the endpoint.
    let site = Site::new("http://127.0.0.1:1");
    let db = site.path().join("data/rss-ai-news.db");
    let failure = site.json("validate-config", &["validate-config"], 78, false);
    assert!(
        failure["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("OPENAI_API_KEY"),
        "{failure}"
    );
    assert!(!db.exists());

    let refused = site.json(
        "run",
        &["--dry-run", "--log-file", "rejected.log", "run"],
        2,
        true,
    );
    assert_eq!(refused["errors"][0]["kind"], "dry_run_unsupported");
    for args in [
        [
            "--log-file",
            "rejected.log",
            "--dry-run",
            "reindex",
            "--abort",
            "1",
        ],
        [
            "--log-file",
            "rejected.log",
            "reindex",
            "--abort",
            "1",
            "--dry-run",
        ],
    ] {
        let refused = site.json("reindex", &args, 2, false);
        assert_eq!(refused["errors"][0]["kind"], "dry_run_unsupported");
        assert!(
            refused["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("--abort")
        );
    }
    assert!(!db.exists());
    assert!(fs::read_dir(site.path()).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("rejected.log")
    }));

    let fixed = site.json("validate-config", &["validate-config"], 0, true);
    assert_eq!(fixed["summary"]["source_count"], 1);
    assert_eq!(fixed["summary"]["category_count"], 1);
    assert!(!db.exists());
    let pending = site.json("migrate", &["migrate", "check"], 1, false);
    assert_eq!(
        pending["errors"][0]["kind"], "migrate_check_pending",
        "{pending}"
    );
    let migration = site.json("migrate", &["migrate", "run"], 0, false);
    let verified = site.json("migrate", &["migrate", "check"], 0, false);
    let versions = migration["summary"]["applied_versions"].as_array().unwrap();
    assert!(!versions.is_empty());
    assert_eq!(verified["summary"]["applied_versions"], json!(versions));
    assert_eq!(
        verified["summary"]["current_version"],
        *versions.last().unwrap()
    );
}

#[test]
fn an_invalid_backfill_category_leaves_storage_unopened() {
    let site = Site::new("http://127.0.0.1:1");
    let category = site.path().join("configs/categories/ai.toml");
    fs::write(
        category.with_file_name("second.toml"),
        fs::read_to_string(&category)
            .unwrap()
            .replace("key = \"ai\"", "key = \"second\""),
    )
    .unwrap();
    for (args, hint) in [
        (vec!["backfill", "--target", "ai"], "category is required"),
        (
            vec!["--category", "unknown", "backfill", "--target", "extract"],
            "unknown",
        ),
    ] {
        let output = site.command().args(&args).output().unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(hint),
            "{output:?}"
        );
        assert!(
            !site.path().join("data/rss-ai-news.db").exists(),
            "{args:?} opened storage before rejecting its scope"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_to_report_and_snapshot_recovery() {
    let server = MockServer::start().await;
    let base = server.uri();
    let site = Site::new(&base);
    let feed = format!(
        r#"<rss version="2.0"><channel><title>Fixture</title><link>{base}</link>
        <description>Acceptance feed</description><item><guid>test-entry</guid>
        <title>{ARTICLE_TITLE}</title><link>{base}/article</link><description>Source summary</description>
        </item></channel></rss>"#
    );
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/article"))
        .respond_with(ResponseTemplate::new(200).set_body_string(include_str!(
            "../crates/extractor/tests/fixtures/simple_article.html"
        )))
        .expect(1)
        .mount(&server)
        .await;
    let answer =
        json!({"keep_decision":true,"summary":SUMMARY,"tags":["fixture"],"importance_score":88});
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("Authorization", "Bearer fixture-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices":[{"message":{"content":answer.to_string()}}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let run_args = [
        "run",
        "--ai-batch-size",
        "1",
        "--publish-date",
        "2026-01-23",
    ];
    let first = site.json("run", &run_args, 0, true);
    let stages = &first["summary"];
    assert_eq!(stages["ingest"]["entries_inserted"], 1, "{first}");
    assert_eq!(stages["ingest"]["articles_persisted"], 1, "{first}");
    assert_eq!(stages["ai_run"]["process_succeeded"], 1, "{first}");
    let publication = &stages["publish"]["categories"][0];
    assert_eq!(publication["items"], 1, "{first}");
    assert_eq!(stages["publish"]["date"], "2026-01-23", "{first}");
    let id = publication["publish_record_id"]
        .as_i64()
        .unwrap()
        .to_string();
    let file = site
        .path()
        .join(publication["local_path"].as_str().unwrap());
    let markdown = fs::read_to_string(&file).unwrap();
    assert!(
        markdown.contains(SUMMARY) && markdown.contains(&format!("{base}/article")),
        "{markdown}"
    );

    let export = site.json(
        "recent-entries",
        &[
            "--category",
            "ai",
            "recent-entries",
            "--discovered-after",
            "1970-01-01T00:00:00Z",
        ],
        0,
        false,
    );
    let entries = export["summary"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["title"], ARTICLE_TITLE);
    assert_eq!(entries[0]["url"], format!("{base}/article"));
    assert_eq!(
        export["summary"]["source_health"][0]["consecutive_failures"],
        0
    );

    check_archived_inputs(&site, &base, &entries[0], &file, &markdown);

    let repeated = site.json("run", &run_args, 0, true);
    assert_eq!(
        repeated["summary"]["ingest"]["entries_inserted"], 0,
        "{repeated}"
    );
    assert_eq!(
        repeated["summary"]["ai_run"]["process_claimed"], 0,
        "{repeated}"
    );
    assert_eq!(
        repeated["summary"]["publish"]["categories"][0]["publish_record_id"],
        publication["publish_record_id"]
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), markdown);

    fs::remove_file(&file).unwrap();
    let preview_args = ["rebuild-report", "--publish-id", &id];
    let pretty = site.command().args(preview_args).output().unwrap();
    assert_exit(&pretty, 0, &preview_args);
    assert_eq!(pretty.stdout, markdown.as_bytes());
    assert!(!file.exists(), "preview must not restore the report");
    let copied = site.json(
        "rebuild-report",
        &[
            "-C",
            "ai",
            "rebuild-report",
            "--date",
            "2026-01-23",
            "--output",
            "copy.md",
        ],
        0,
        false,
    );
    assert_eq!(copied["summary"]["items"], 1);
    assert_eq!(
        fs::read(site.path().join("copy.md")).unwrap(),
        markdown.as_bytes()
    );
    assert!(
        !file.exists(),
        "export to a different path must leave the original missing"
    );
    let repaired = site.json(
        "rebuild-report",
        &[
            "rebuild-report",
            "--publish-id",
            &id,
            "--to-registered-path",
        ],
        0,
        false,
    );
    assert_eq!(repaired["summary"]["items"], 1);
    assert_eq!(repaired["summary"]["markdown_bytes"], markdown.len());
    assert_eq!(fs::read(&file).unwrap(), markdown.as_bytes());
    server.verify().await;
}

fn check_archived_inputs(site: &Site, base: &str, entry: &Value, file: &Path, markdown: &str) {
    // Fresh database, one source and one AI result: both have business key
    // "1". The three artifact kinds have independent key spaces.
    let db = site.path().join("data/rss-ai-news.db");
    let database_before = fs::read(&db).unwrap();
    let replay = |kind: &str, key: &str| {
        site.json(
            "replay",
            &["replay", "--kind", kind, "--key", key, "--diff"],
            0,
            false,
        )
    };
    let feed = replay("feed", "1");
    assert_eq!(feed["summary"]["kind"], "feed_payload");
    let parsed = &feed["summary"]["parsed"];
    assert_eq!(parsed["entry_count"], 1);
    assert_eq!(parsed["entries"][0]["title"], ARTICLE_TITLE);
    assert_eq!(parsed["entries"][0]["link"], format!("{base}/article"));

    let ai = replay("ai", "1");
    assert_eq!(ai["summary"]["kind"], "ai_raw_response");
    let parsed = &ai["summary"]["parsed"];
    assert_eq!(parsed["keep_decision"], true);
    assert_eq!(parsed["summary"], SUMMARY);
    assert_eq!(parsed["importance_score"], 88);
    for (envelope, kind) in [(&feed, "feed"), (&ai, "ai")] {
        assert_eq!(envelope["summary"]["diff"]["supported"], false);
        let reason = envelope["summary"]["diff"]["reason"].as_str().unwrap();
        assert!(
            reason.contains(kind) && reason.contains("not implemented"),
            "{reason}"
        );
    }

    let html = replay("html", &entry["id"].as_i64().unwrap().to_string());
    assert_eq!(
        html["summary"]["parsed"]["base_uri"],
        format!("{base}/article")
    );
    assert_eq!(html["summary"]["diff"]["found"], true);
    assert_eq!(html["summary"]["diff"]["content_hash_match"], true);

    let missing = site.json(
        "replay",
        &["replay", "--kind", "ai", "--key", "absent"],
        1,
        false,
    );
    assert_eq!(missing["errors"][0]["kind"], "replay_artifact_not_found");
    assert!(
        missing["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("absent")
    );
    assert_eq!(fs::read_to_string(file).unwrap(), markdown);
    assert!(
        fs::read(db).unwrap() == database_before,
        "replay changed the database file"
    );
}
