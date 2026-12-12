use std::{fs, path::Path};

use serde_json::Value;
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};

use super::{Mock, MockServer, ResponseTemplate, Site, assert_exit, method, path};

const DATE: &str = "2026-01-23";

async fn database(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

fn run_publish(site: &Site, args: &[&str], exit: i32) -> Value {
    let output = site
        .command()
        .args(["-o", "json"])
        .args(args)
        .output()
        .unwrap();
    assert_exit(&output, exit, args);
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["command"], "publish", "{receipt}");
    receipt
}

fn replace_in_file(path: &Path, old: &str, new: &str) {
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains(old), "fixture is missing {old}");
    fs::write(path, text.replace(old, new)).unwrap();
}

/// A failed stage claim leaves the previous transaction durably committed and
/// no live lease. The next CLI process sees the same boundary as after a stop
/// between those stages, without depending on timing or changing product state.
async fn interrupt_after(pool: &SqlitePool, state: &str) {
    sqlx::query("CREATE TABLE IF NOT EXISTS fixture_stage_pause (state TEXT PRIMARY KEY)")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER IF NOT EXISTS pause_stage BEFORE UPDATE OF lease_owner ON publish_records
         WHEN NEW.lease_owner IS NOT NULL AND OLD.state IN (SELECT state FROM fixture_stage_pause)
         BEGIN SELECT RAISE(ABORT, 'fixture stage unavailable'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO fixture_stage_pause (state) VALUES (?)")
        .bind(state)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exact_resume_keeps_the_forced_snapshot_bytes_path_and_receipt() {
    let server = MockServer::start().await;
    let uri = server.uri();
    let site = Site::new(&uri);
    let app = site.path().join("configs/app.toml");
    let category = site.path().join("configs/categories/ai.toml");
    replace_in_file(&app, "[ai]\nenabled = true", "[ai]\nenabled = false");
    replace_in_file(&app, "include_unscored = false", "include_unscored = true");
    replace_in_file(&app, "# {title_md}", "# ORIGINAL {title_md}");
    let initial = site.json(
        "publish",
        &["-C", "ai", "publish", "--date", DATE, "--local-only"],
        0,
        false,
    );
    let ordinary_id = initial["summary"]["publish_record_id"].as_i64().unwrap();
    let db = database(&site.path().join("data/rss-ai-news.db")).await;
    for refused_id in [ordinary_id, 999_999] {
        let id_arg = refused_id.to_string();
        let refused = site.json(
            "publish",
            &["publish", "--resume-record", &id_arg],
            1,
            false,
        );
        assert_eq!(
            refused["errors"][0]["kind"], "publish_resume_refused",
            "{refused}"
        );
        assert!(
            refused["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains(&id_arg),
            "{refused}"
        );
    }
    let xml = format!(
        "<rss version=\"2.0\"><channel><title>Fixture</title><link>{uri}</link><description>News</description>
         <item><title>Original article</title><guid>frozen-item</guid><link>{uri}/item</link></item></channel></rss>"
    );
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(ResponseTemplate::new(200).set_body_string(xml))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/item"))
        .respond_with(ResponseTemplate::new(200).set_body_string(include_str!(
            "../../crates/extractor/tests/fixtures/simple_article.html"
        )))
        .expect(1)
        .mount(&server)
        .await;
    let ingest = site.json("ingest", &["ingest"], 0, false);
    assert_eq!(ingest["summary"]["articles_persisted"], 1);
    interrupt_after(&db, "snapshot_frozen").await;
    let failed = run_publish(
        &site,
        &[
            "-C",
            "ai",
            "publish",
            "--date",
            DATE,
            "--force",
            "--local-only",
        ],
        1,
    );
    assert_eq!(failed["status"], "fail", "{failed}");
    assert_eq!(failed["errors"][0]["kind"], "publish_render", "{failed}");
    let id = failed["summary"]["publish_record_id"].as_i64().unwrap();
    let render_version = failed["summary"]["render_version"].as_i64().unwrap();
    assert_ne!(id, ordinary_id);
    let id_arg = id.to_string();
    let resume = ["publish", "--resume-record", &id_arg];
    let versions_at_freeze: i64 =
        sqlx::query_scalar("SELECT count(*) FROM rule_versions WHERE kind='render'")
            .fetch_one(&db)
            .await
            .unwrap();

    replace_in_file(&app, "# ORIGINAL {title_md}", "# EDITED {title_md}");
    replace_in_file(
        &app,
        "{CATEGORY_KEY}/{YYYY}/{YYYYMMDD}.md",
        "changed/{CATEGORY_KEY}/{YYYYMMDD}.md",
    );
    replace_in_file(
        &category,
        "display_name = \"AI\"",
        "display_name = \"New category label\"",
    );
    sqlx::query("DELETE FROM fixture_stage_pause")
        .execute(&db)
        .await
        .unwrap();
    interrupt_after(&db, "rendered").await;
    let paused = run_publish(&site, &resume, 1);
    assert_eq!(paused["status"], "error", "{paused}");
    assert_eq!(
        paused["errors"][0]["kind"], "publish_resume_refused",
        "{paused}"
    );
    let reason = paused["errors"][0]["message"].as_str().unwrap();
    assert!(
        reason.contains("store_local") && reason.contains(&id_arg),
        "{paused}"
    );
    let (path, markdown): (String, Vec<u8>) = sqlx::query_as(
        "SELECT relative_path, markdown_content FROM publish_render_artifacts WHERE publish_record_id = ?"
    ).bind(id).fetch_one(&db).await.unwrap();
    let content = std::str::from_utf8(&markdown).unwrap();
    assert_eq!(path, "AI/2026/20260123.md");
    assert!(
        content.contains(r"# ORIGINAL AI 2026\-01\-23") && content.contains(&format!("{uri}/item")),
        "{content}"
    );
    assert!(!content.contains("EDITED") && !content.contains("New category label"));
    let report = site.path().join("output").join(&path);
    assert!(!report.exists());
    sqlx::query("DROP TRIGGER pause_stage")
        .execute(&db)
        .await
        .unwrap();

    // An upgraded database has the same frozen article rows but no artifact
    // for older records. Isolate this case so the survivor is also exercised.
    let legacy = site.path().join("data/legacy.db");
    let occupied = site.path().join("data/occupied.db");
    for copy in [&legacy, &occupied] {
        sqlx::query("VACUUM INTO ?")
            .bind(copy.to_str().unwrap())
            .execute(&db)
            .await
            .unwrap();
    }
    let legacy_db = database(&legacy).await;
    let migrations = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/sqlite");
    sqlx::migrate::Migrator::new(migrations)
        .await
        .unwrap()
        .undo(&legacy_db, 11)
        .await
        .unwrap();
    let absent: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_master WHERE name='publish_render_artifacts'",
    )
    .fetch_one(&legacy_db)
    .await
    .unwrap();
    assert_eq!(absent, 0);
    let upgrade = site.json(
        "migrate",
        &["--db-path", legacy.to_str().unwrap(), "migrate", "run"],
        0,
        false,
    );
    assert!(
        upgrade["summary"]["applied_versions"]
            .as_array()
            .unwrap()
            .contains(&Value::from(12))
    );
    let old_evidence: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM publish_render_artifacts WHERE publish_record_id=?",
    )
    .bind(id)
    .fetch_one(&legacy_db)
    .await
    .unwrap();
    assert_eq!(
        old_evidence, 0,
        "the migration may not invent missing inputs"
    );
    let snapshot = |db: SqlitePool| async move {
        sqlx::query_as::<_, (String, i64, i64, String, i64, i64)>(
            "SELECT pr.state, pr.attempt_count, pr.stage_attempt_count, a.state,
                    (SELECT count(*) FROM publish_records), (SELECT count(*) FROM rule_versions WHERE kind='render')
             FROM publish_records pr JOIN publish_items pi ON pi.publish_record_id=pr.id
             JOIN articles a ON a.id=pi.article_id WHERE pr.id=?"
        ).bind(id).fetch_one(&db).await.unwrap()
    };
    let before = snapshot(legacy_db.clone()).await;
    let refused = site.json(
        "publish",
        &[
            "--db-path",
            legacy.to_str().unwrap(),
            "publish",
            "--resume-record",
            &id_arg,
        ],
        1,
        false,
    );
    assert_eq!(
        refused["errors"][0]["kind"], "publish_resume_refused",
        "{refused}"
    );
    assert!(
        refused["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains(&id_arg),
        "{refused}"
    );
    assert_eq!(snapshot(legacy_db.clone()).await, before);
    assert!(!report.exists());
    let sibling_before: (String, i64) =
        sqlx::query_as("SELECT state, attempt_count FROM publish_records WHERE id=?")
            .bind(ordinary_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(sibling_before.0, "pending");

    let archived_file = site.path().join("already-delivered.md");
    let mut delivered_row = None;
    for attempt in 1..=2 {
        if attempt == 2 {
            fs::rename(&report, &archived_file).unwrap();
        }
        let completed = site.json("publish", &resume, 0, false);
        let summary = &completed["summary"];
        assert_eq!(summary["publish_record_id"], id);
        assert_eq!(summary["render_version"], render_version);
        assert_eq!(summary["date"], DATE);
        assert_eq!(summary["items"], 1, "{completed}");
        assert!(summary["commit_sha"].is_null() && summary["remote_target"].is_null());
        assert_eq!(
            site.path().join(summary["local_path"].as_str().unwrap()),
            report
        );
        let current_row = snapshot(db.clone()).await;
        if let Some(prior) = &delivered_row {
            assert_eq!(&current_row, prior);
            assert!(
                !report.exists(),
                "a terminal receipt must not rewrite a missing file"
            );
            assert_eq!(fs::read(&archived_file).unwrap(), content.as_bytes());
        } else {
            assert_eq!(fs::read(&report).unwrap(), content.as_bytes());
            let rebuild = ["rebuild-report", "--publish-id", &id_arg];
            let preview = site.command().args(rebuild).output().unwrap();
            assert_exit(&preview, 0, &rebuild);
            assert_eq!(preview.stdout, fs::read(&report).unwrap());
        }
        delivered_row = Some(current_row);
        assert!(!site.path().join("output/changed/AI/20260123.md").exists());
    }
    let after = snapshot(db.clone()).await;
    assert_eq!(after.0, "published_local");
    assert_eq!(after.3, "published");
    assert_eq!(after.4, before.4);
    assert_eq!(after.5, versions_at_freeze);
    let sibling_after: (String, i64) =
        sqlx::query_as("SELECT state, attempt_count FROM publish_records WHERE id=?")
            .bind(ordinary_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(sibling_after, sibling_before);
    let registered: String =
        sqlx::query_scalar("SELECT local_path FROM publish_records WHERE id=?")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    check_newer_local_holder(&site, &occupied, &registered, id).await;
    check_incomplete_terminal_receipts(&site, &db, id, &registered).await;
    server.verify().await;
}

async fn check_incomplete_terminal_receipts(site: &Site, db: &SqlitePool, id: i64, path: &str) {
    let installed = site.path().join(path);
    let bytes = fs::read(&installed).unwrap();
    let id_arg = id.to_string();
    for state in ["published_local", "published_remote"] {
        if state == "published_local" {
            sqlx::query("UPDATE publish_records SET local_path=NULL WHERE id=?")
                .bind(id)
                .execute(db)
                .await
                .unwrap();
        } else {
            sqlx::query("UPDATE publish_records SET state='published_remote', local_path=?,
                        remote_published_at=CURRENT_TIMESTAMP, remote_target='github://owner/repo/main/ai.md',
                        commit_sha=NULL WHERE id=?")
                .bind(path).bind(id).execute(db).await.unwrap();
        }
        let recorded = || async {
            sqlx::query_as::<_, (String, Option<String>, Option<String>, i64)>(
                "SELECT state, local_path, commit_sha, attempt_count FROM publish_records WHERE id=?"
            ).bind(id).fetch_one(db).await.unwrap()
        };
        let before = recorded().await;
        let refused = site.json(
            "publish",
            &["publish", "--resume-record", &id_arg],
            1,
            false,
        );
        assert_eq!(
            refused["errors"][0]["kind"], "publish_resume_refused",
            "{refused}"
        );
        let reason = refused["errors"][0]["message"].as_str().unwrap();
        assert!(
            reason.contains(state) && reason.contains(&id_arg),
            "{refused}"
        );
        assert_eq!(recorded().await, before);
        assert_eq!(fs::read(&installed).unwrap(), bytes);
    }
}

/// The occupied database was copied before the old local write. A later run
/// has durably registered another report and installed it at that same path.
async fn check_newer_local_holder(site: &Site, copy: &Path, registered: &str, id: i64) {
    let db = database(copy).await;
    let holder: i64 = sqlx::query_scalar(
        "INSERT INTO publish_records (id, idempotency_key, category_key, report_date, target_timezone,
            render_version, selection_policy_version, state, local_path, local_stored_at)
         SELECT 8100199, 'newer-installed-file', category_key, report_date, target_timezone,
            render_version, selection_policy_version, 'published_local', ?, CURRENT_TIMESTAMP
         FROM publish_records WHERE id=? RETURNING id"
    ).bind(registered).bind(id).fetch_one(&db).await.unwrap();
    let installed = site.path().join(registered);
    let newer_bytes = b"# Newer report already delivered
";
    fs::write(&installed, newer_bytes).unwrap();
    let state = || async {
        sqlx::query_as::<_, (String, i64, i64, String)>(
            "SELECT pr.state, pr.attempt_count, pr.stage_attempt_count, a.state
             FROM publish_records pr JOIN publish_items pi ON pi.publish_record_id=pr.id
             JOIN articles a ON a.id=pi.article_id WHERE pr.id=?",
        )
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let before = state().await;
    assert_eq!(before.0, "rendered");
    for _ in 0..2 {
        let refused = site.json(
            "publish",
            &[
                "--db-path",
                copy.to_str().unwrap(),
                "publish",
                "--resume-record",
                &id.to_string(),
            ],
            1,
            false,
        );
        assert_eq!(
            refused["errors"][0]["kind"], "publish_resume_refused",
            "{refused}"
        );
        assert!(
            refused["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains(&holder.to_string()),
            "{refused}"
        );
        assert_eq!(state().await, before);
        assert_eq!(fs::read(&installed).unwrap(), newer_bytes);
    }
}

#[test]
fn exact_resume_rejects_conflicting_options_before_opening_storage() {
    let site = Site::new("http://127.0.0.1:1");
    for args in [
        vec!["publish", "--resume-record", "9", "--date", DATE],
        vec!["publish", "--resume-record", "9", "--force"],
        vec!["publish", "--resume-record", "9", "--local-only"],
        vec!["publish", "--resume-record", "9", "--from-record", "9"],
        vec!["--category", "ai", "publish", "--resume-record", "9"],
        vec!["--timezone", "UTC", "publish", "--resume-record", "9"],
    ] {
        let result = site.command().args(&args).output().unwrap();
        assert_exit(&result, 2, &args);
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("--resume-record"),
            "{result:?}"
        );
        assert!(!site.path().join("data/rss-ai-news.db").exists());
    }
}
