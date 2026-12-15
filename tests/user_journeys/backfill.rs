//! Real CLI processes. Check row identities as well as counts: exchanging two
//! articles across midnight can leave every counter correct.
use super::Site;
use sqlx::{AnyPool, ConnectOptions, sqlite::SqliteConnectOptions};

pub(super) async fn fixture(url: Option<String>) -> (Site, AnyPool) {
    let mut site = Site::new("http://127.0.0.1:1");
    if let Some(url) = url {
        site.use_postgres(url);
    }
    site.json("migrate", &["migrate", "run"], 0, false);
    sqlx::any::install_default_drivers();
    let sqlite = SqliteConnectOptions::new()
        .filename(site.path().join("data/rss-ai-news.db"))
        .to_url_lossy();
    let db = AnyPool::connect(site.database_url.as_deref().unwrap_or(sqlite.as_str()))
        .await
        .unwrap();
    sqlx::raw_sql("
        INSERT INTO rule_versions (id,kind,version_tag,description,payload_sha256,status)
        VALUES (101,'config','fixture','cfg','cfg','superseded'),
               (102,'extractor','fixture','ex','ex','superseded');
        INSERT INTO feed_sources (id,category_key,source_key,display_name,feed_url,feed_kind,config_version)
        VALUES (1,'ai','fixture','Test','https://example.test/feed','rss',101),
               (2,'other','second','Other','https://example.test/other','rss',101);
    ").execute(&db).await.unwrap();
    (site, db)
}

async fn ids(db: &AnyPool, sql: &'static str) -> Vec<i64> {
    sqlx::query_scalar(sql).fetch_all(db).await.unwrap()
}

#[tokio::test]
async fn extract_failure_rolls_back_both_resets_before_restart() {
    check_rollback(None).await;
}

#[tokio::test]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_extract_failure_rolls_back_both_resets_before_restart() {
    let (_container, url) = super::postgres_site_database().await;
    check_rollback(Some(url)).await;
}

async fn check_rollback(url: Option<String>) {
    let (site, db) = fixture(url).await;
    // The failed entry is processed first. A constraint violation is only
    // possible when recovering the legacy row in the second UPDATE.
    sqlx::raw_sql(
        "
        INSERT INTO feed_entries (id,source_id,feed_entry_uid,normalized_link,link_hash,title_raw,
                                  discovered_at,state,attempt_count,last_error,next_attempt_at)
        VALUES (1,1,'failed','u1','h1','one','2026-10-01','failed',5,'failed once','2026-11-01'),
               (2,1,'legacy','u2','h2','same','2026-10-01','discovered',3,'legacy','2026-11-01'),
               (3,2,'guard','u3','h3','same','2026-10-01','pending_fetch',1,NULL,NULL);
        CREATE UNIQUE INDEX fixture_guard ON feed_entries(title_raw) WHERE state='pending_fetch';
    ",
    )
    .execute(&db)
    .await
    .unwrap();
    let args = [
        "-C",
        "ai",
        "backfill",
        "--target",
        "extract",
        "--include-legacy-discovered",
    ];
    let failed = site.json("backfill", &args, 1, false);
    assert_eq!(failed["errors"][0]["kind"], "runtime", "{failed}");
    assert!(
        failed["errors"][0]["message"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("unique"),
        "{failed}"
    );
    let intact = ids(
        &db,
        "SELECT id FROM feed_entries WHERE next_attempt_at IS NOT NULL AND
        ((state='failed' AND attempt_count=5 AND last_error='failed once') OR
         (state='discovered' AND attempt_count=3 AND last_error='legacy')) ORDER BY id",
    )
    .await;
    assert_eq!(intact, [1, 2], "error left a partial reset: {failed}");
    sqlx::query("DROP INDEX fixture_guard")
        .execute(&db)
        .await
        .unwrap();
    for reset in [2, 0] {
        let receipt = site.json("backfill", &args, 0, false);
        let summary = &receipt["summary"];
        assert_eq!(summary["feed_entries_examined"], 2);
        assert_eq!(summary["feed_entries_reset"], reset);
        assert_eq!(summary["feed_entries_discovered_reset"], reset / 2);
        assert_eq!(summary["feed_entries_discovered_skipped"], 0);
        assert_eq!(
            ids(
                &db,
                "SELECT id FROM feed_entries WHERE state='pending_fetch'
            AND attempt_count=0 AND last_error IS NULL AND next_attempt_at IS NULL ORDER BY id"
            )
            .await,
            [1, 2]
        );
        assert_eq!(
            ids(&db, "SELECT id FROM feed_entries WHERE attempt_count=1").await,
            [3]
        );
    }
}

#[tokio::test]
async fn backfill_uses_the_same_utc_day_for_extract_ai_and_repair() {
    check_window(None).await;
}

#[tokio::test]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_backfill_uses_the_same_utc_day_for_extract_ai_and_repair() {
    let (_container, url) = super::postgres_site_database().await;
    check_window(Some(url)).await;
}

async fn check_window(url: Option<String>) {
    let (site, db) = fixture(url).await;
    sqlx::raw_sql(
        "
        INSERT INTO feed_entries (id,source_id,feed_entry_uid,normalized_link,link_hash,title_raw,
                                  discovered_at,state,created_at)
        VALUES (1,1,'1','u1','h1','t','2026-08-01','failed','2026-09-01T00:00:00+08:00'),
               (2,1,'2','u2','h2','t','2026-08-01','failed','2026-09-02T07:59:59.999999+08:00'),
               (3,1,'3','u3','h3','t','2026-08-01','discovered','2026-08-31T19:00:00-05:00'),
               (4,1,'4','u4','h4','t','2026-08-01','discovered','2026-09-01T19:00:00-05:00'),
               (5,2,'5','u5','h5','t','2026-08-01','failed','2026-09-01T12:00:00Z');
    ",
    )
    .execute(&db)
    .await
    .unwrap();
    let invoke = |target, extra: &[&str]| {
        let mut args = vec![
            "-C",
            "ai",
            "backfill",
            "--target",
            target,
            "--date-from",
            "2026-09-01",
            "--date-to",
            "2026-09-01",
        ];
        args.extend_from_slice(extra);
        site.json("backfill", &args, 0, false)
    };
    let result = invoke("extract", &[]);
    assert_eq!(result["summary"]["feed_entries_examined"], 2);
    assert_eq!(result["summary"]["feed_entries_discovered_skipped"], 1);
    let pending = "SELECT id FROM feed_entries WHERE state='pending_fetch' ORDER BY id";
    let ordinary = ids(&db, pending).await;
    let result = invoke("extract", &["--include-legacy-discovered"]);
    assert_eq!(result["summary"]["feed_entries_discovered_reset"], 1);
    let recovered = ids(&db, pending).await;

    sqlx::raw_sql("
        UPDATE feed_entries SET state='persisted';
        INSERT INTO articles (id,content_hash,canonical_link,title,body_text,extractor_strategy,
                              extractor_version,content_quality,origin_feed_entry_id,state,created_at)
        SELECT id,link_hash,normalized_link,title_raw,'body','readability',102,'high',id,'publish_skipped',created_at
        FROM feed_entries;
        UPDATE feed_entries SET article_id=id;
        INSERT INTO rule_versions (id,kind,version_tag,description,payload_sha256,status)
        VALUES (9103,'prompt','fixture','p','p','active'),(9104,'ai_output_schema','v1','schema','v1','active');
        INSERT INTO article_ai_results (article_id,prompt_version,output_schema_version,model_id,state,keep_decision,importance_score)
        SELECT id,9103,9104,'prior','succeeded',1,CASE WHEN id=3 THEN NULL ELSE 88 END FROM articles;
    ").execute(&db).await.unwrap();
    let repair = invoke("ai", &["--repair-publish-skipped"]);
    let repaired = &repair["summary"]["publish_skipped_repair"];
    let ready = ids(
        &db,
        "SELECT id FROM articles WHERE state='ready_for_publish' ORDER BY id",
    )
    .await;
    let low = ids(
        &db,
        "SELECT id FROM articles WHERE state='ai_done' ORDER BY id",
    )
    .await;
    let repeated = invoke("ai", &["--repair-publish-skipped"]);
    assert_eq!(repeated["summary"]["publish_skipped_repair"]["examined"], 0);
    assert_eq!(
        ids(&db, "SELECT COUNT(*) FROM article_ai_results").await,
        [5]
    );
    let args = [
        "--prompt-version-tag",
        "window",
        "--model",
        "chosen",
        "--batch-size",
        "1",
    ];
    for inserted in [2, 0] {
        let receipt = invoke("ai", &args);
        let summary = &receipt["summary"];
        assert_eq!(summary["articles_scanned"], 2);
        assert_eq!(summary["ai_tasks_inserted"], inserted);
        assert_eq!(summary["ai_tasks_conflict"], 2 - inserted);
        assert_eq!(summary["model_id"], "chosen");
    }
    let queued = ids(
        &db,
        "SELECT article_id FROM article_ai_results WHERE model_id='chosen'
        AND state='pending' ORDER BY article_id",
    )
    .await;
    assert_eq!(
        (ordinary, recovered, ready, low, queued),
        (vec![2], vec![2, 3], vec![2], vec![3], vec![2, 3])
    );
    assert_eq!(repaired["examined"], 2);
    assert_eq!(repaired["to_ready_for_publish"], 1);
    assert_eq!(repaired["to_ai_done"], 1);
}

#[tokio::test]
async fn ai_enqueue_failure_preserves_the_committed_prefix_and_retry_reuses_its_identity() {
    check_prefix(None).await;
}

#[tokio::test]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_ai_enqueue_failure_preserves_the_committed_prefix_and_retry_reuses_its_identity() {
    let (_container, url) = super::postgres_site_database().await;
    check_prefix(Some(url)).await;
}

async fn check_prefix(url: Option<String>) {
    let (site, db) = fixture(url).await;
    let config = site.path().join("configs/categories/ai.toml");
    let base = std::fs::read_to_string(&config).unwrap();
    std::fs::write(config, format!("{base}\n[category.ai_override]\nmodel = \"category-model\"\nprompt_template = \"retry:{{title}}/{{body_text}}\"\n")).unwrap();
    sqlx::raw_sql("
        INSERT INTO feed_entries(id,source_id,feed_entry_uid,normalized_link,link_hash,title_raw,discovered_at,state)
        VALUES (1,1,'1','u1','h1','t','2026-09-01','persisted'),
               (2,1,'2','u2','h2','t','2026-09-01','persisted'),
               (3,2,'3','u3','h3','t','2026-09-01','persisted');
        INSERT INTO articles (id,content_hash,canonical_link,title,body_text,extractor_strategy,
                              extractor_version,content_quality,origin_feed_entry_id)
        SELECT id,link_hash,normalized_link,title_raw,'body','readability',102,'high',id FROM feed_entries;
        UPDATE feed_entries SET article_id=id;
        INSERT INTO rule_versions(id,kind,version_tag,description,payload_sha256,status)
        VALUES (9103,'prompt','default','normal','0','active');
        CREATE UNIQUE INDEX one_task_only ON article_ai_results(model_id);
    ").execute(&db).await.unwrap();
    let args = [
        "-C",
        "ai",
        "backfill",
        "--target",
        "ai",
        "--batch-size",
        "1",
        "--model",
        "operator",
        "--prompt-version-tag",
        "retry-tag",
    ];
    let failed = site.json("backfill", &args, 1, false);
    assert_eq!(failed["errors"][0]["kind"], "runtime", "{failed}");
    assert!(
        failed["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("article_ai_results"),
        "{failed}"
    );
    let advanced = "SELECT id FROM articles WHERE state='ai_pending' ORDER BY id";
    let scheduled = "SELECT article_id FROM article_ai_results WHERE model_id='operator' AND state='pending' ORDER BY article_id";
    assert_eq!(ids(&db, advanced).await, [1]);
    assert_eq!(ids(&db, scheduled).await, [1]);
    let sealed = "SELECT id FROM rule_versions WHERE kind='prompt' AND version_tag='retry-tag'
                  AND status='pending' AND payload_sha256='a95153712192677437f8682f5ed3d8bee7ab0387c2792425f447fa5ff7af2673'";
    let versions = ids(&db, sealed).await;
    assert_eq!(versions.len(), 1);
    let first = ids(&db, "SELECT id FROM article_ai_results WHERE article_id=1").await;
    sqlx::query("DROP INDEX one_task_only")
        .execute(&db)
        .await
        .unwrap();
    for inserted in [1, 0] {
        let receipt = site.json("backfill", &args, 0, false);
        let summary = &receipt["summary"];
        assert_eq!(summary["model_id"], "operator");
        assert_eq!(summary["new_prompt_version_id"], versions[0]);
        assert_eq!(summary["new_prompt_version_tag"], "retry-tag");
        assert_eq!(summary["articles_scanned"], 2);
        assert_eq!(summary["ai_tasks_inserted"], inserted);
        assert_eq!(summary["ai_tasks_conflict"], 2 - inserted);
        assert_eq!(ids(&db, advanced).await, [1, 2]);
        assert_eq!(ids(&db, scheduled).await, [1, 2]);
        assert_eq!(
            ids(&db, "SELECT id FROM article_ai_results WHERE article_id=1").await,
            first
        );
        assert_eq!(
            ids(
                &db,
                "SELECT prompt_version FROM article_ai_results ORDER BY article_id"
            )
            .await,
            [versions[0]; 2]
        );
        assert_eq!(
            ids(&db, "SELECT id FROM articles WHERE state='persisted'").await,
            [3]
        );
        assert_eq!(
            ids(
                &db,
                "SELECT id FROM rule_versions WHERE kind='prompt' AND status='active'"
            )
            .await,
            [9103]
        );
    }
}

const EXPERIMENT: [&str; 7] = [
    "-C",
    "ai",
    "backfill",
    "--target",
    "ai",
    "--prompt-version-tag",
    "frozen-case",
];
// SHA-256 of the exact configured template, also used by the legacy fixture.
const TEMPLATE_SHA: &str = "64604dc60182401d02905ca2fab8e1813dea6c383bee80441827a8dd4d373c6a";

async fn experiment_fixture(url: Option<String>) -> (Site, AnyPool) {
    let (site, db) = fixture(url).await;
    let path = site.path().join("configs/categories/ai.toml");
    let base = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        path,
        format!(
            "{base}
[category.ai_override]
model = \"category-model\"
prompt_template = \"proof {{title}} | {{body_text}}\"
"
        ),
    )
    .unwrap();
    sqlx::raw_sql("
        INSERT INTO feed_entries(id,source_id,feed_entry_uid,normalized_link,link_hash,title_raw,discovered_at,state)
        VALUES (1,1,'1','u1','h1','case-one','2026-09-01','persisted');
        INSERT INTO articles (id,content_hash,canonical_link,title,body_text,extractor_strategy,
                              extractor_version,content_quality,origin_feed_entry_id)
        VALUES (1,'h1','u1','case-one','private article body','readability',102,'high',1);
        UPDATE feed_entries SET article_id=id;
    ").execute(&db).await.unwrap();
    (site, db)
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct ExperimentEvidence {
    id: i64,
    prompt_version: i64,
    model_id: String,
    payload_sha256: String,
    definition_json: String,
    definition_sha256: String,
    input_json: String,
    input_sha256: String,
}

async fn evidence(db: &AnyPool) -> ExperimentEvidence {
    sqlx::query_as(
        "SELECT r.id,r.prompt_version,r.model_id,v.payload_sha256,
            d.definition_json,d.definition_sha256,r.input_json,r.input_sha256
        FROM article_ai_results r JOIN rule_versions v ON r.prompt_version=v.id
        JOIN ai_backfill_definitions d ON d.prompt_version=v.id
        WHERE r.article_id=1 AND r.state='pending' AND r.input_origin='pinned'
          AND v.kind='prompt' AND v.version_tag='frozen-case' AND v.status='pending'",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn ai_backfill_rejects_tag_drift_before_enqueue() {
    check_tag_drift(None).await;
}

#[tokio::test]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_ai_backfill_rejects_tag_drift_before_enqueue() {
    let (_container, url) = super::postgres_site_database().await;
    check_tag_drift(Some(url)).await;
}

async fn check_tag_drift(url: Option<String>) {
    let (site, db) = experiment_fixture(url).await;
    let first = site.json("backfill", &EXPERIMENT, 0, false);
    let original = evidence(&db).await;
    assert_eq!(first["summary"]["ai_tasks_inserted"], 1);
    assert_eq!(first["summary"]["model_id"], "category-model");
    assert_eq!(
        first["summary"]["new_prompt_version_id"],
        original.prompt_version
    );
    assert_eq!(original.model_id, "category-model");
    assert_eq!(original.payload_sha256, TEMPLATE_SHA);
    let definition: serde_json::Value = serde_json::from_str(&original.definition_json).unwrap();
    let input: serde_json::Value = serde_json::from_str(&original.input_json).unwrap();
    assert_eq!(definition["category"], "ai");
    assert_eq!(definition["model"], original.model_id);
    assert_eq!(
        definition["input"]["template"],
        "proof {title} | {body_text}"
    );
    assert_eq!(input["title"], "case-one");
    assert_eq!(input["body_text"], "private article body");
    assert_eq!(input["definition_sha256"], original.definition_sha256);
    assert_eq!(original.input_sha256.len(), 64);
    assert_eq!(original.definition_sha256.len(), 64);
    // Ensure the collision check also precedes any writes for a newly eligible article.
    sqlx::raw_sql("
        INSERT INTO feed_entries(id,source_id,feed_entry_uid,normalized_link,link_hash,title_raw,discovered_at,state)
        VALUES (2,1,'2','u2','h2','case-two','2026-09-02','persisted');
        INSERT INTO articles(id,content_hash,canonical_link,title,body_text,extractor_strategy,
                             extractor_version,content_quality,origin_feed_entry_id)
        VALUES (2,'h2','u2','case-two','new body','readability',102,'high',2);
        UPDATE feed_entries SET article_id=id WHERE id=2;
    ").execute(&db).await.unwrap();
    let path = site.path().join("configs/categories/ai.toml");
    let base = std::fs::read_to_string(&path).unwrap();
    for edited in [
        base.replace("proof {title}", "drift {title}"),
        base.replace("category-model", "changed-model"),
    ] {
        assert_ne!(edited, base);
        std::fs::write(&path, edited).unwrap();
        let rejected = site.json("backfill", &EXPERIMENT, 1, false);
        let error = &rejected["errors"][0];
        assert_eq!(error["kind"], "runtime", "{rejected}");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("frozen-case") && message.contains("--prompt-version-tag"),
            "{rejected}"
        );
        assert_eq!(evidence(&db).await, original);
        assert_eq!(
            ids(&db, "SELECT id FROM article_ai_results").await,
            [original.id]
        );
        assert_eq!(
            ids(&db, "SELECT id FROM articles WHERE state='persisted'").await,
            [2]
        );
        assert_eq!(
            ids(&db, "SELECT prompt_version FROM ai_backfill_definitions").await,
            [original.prompt_version]
        );
    }
    std::fs::write(path, base).unwrap();
    for inserted in [1, 0] {
        let retry = site.json("backfill", &EXPERIMENT, 0, false);
        assert_eq!(retry["summary"]["ai_tasks_inserted"], inserted);
        assert_eq!(retry["summary"]["ai_tasks_conflict"], 2 - inserted);
        assert_eq!(evidence(&db).await, original);
        assert_eq!(
            ids(
                &db,
                "SELECT article_id FROM article_ai_results WHERE input_origin='pinned'
            AND state='pending' AND input_json IS NOT NULL ORDER BY article_id"
            )
            .await,
            [1, 2]
        );
    }
}

#[tokio::test]
async fn ai_run_blocks_missing_backfill_evidence_across_restarts() {
    for legacy in [true, false] {
        check_missing_evidence(None, legacy).await;
    }
}

#[tokio::test]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_ai_run_blocks_missing_backfill_evidence_across_restarts() {
    for legacy in [true, false] {
        let (_container, url) = super::postgres_site_database().await;
        check_missing_evidence(Some(url), legacy).await;
    }
}

async fn before_provenance(site: &Site) {
    if let Some(url) = &site.database_url {
        let db = sqlx::PgPool::connect(url).await.unwrap();
        sqlx::migrate!("migrations/postgres")
            .undo(&db, 13)
            .await
            .unwrap();
        db.close().await;
    } else {
        let opts = SqliteConnectOptions::new().filename(site.path().join("data/rss-ai-news.db"));
        let db = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        sqlx::migrate!("migrations/sqlite")
            .undo(&db, 13)
            .await
            .unwrap();
        db.close().await;
    }
}

async fn seed_legacy_backfill(db: &AnyPool) {
    // The configured template even matches the old hash. The row cannot
    // establish what model chain and messages the earlier client intended.
    sqlx::query(
        "INSERT INTO rule_versions(id,kind,version_tag,description,payload_sha256,status)
        VALUES (9103,'prompt','old-test','manual backfill via CLI',$1,'pending')",
    )
    .bind(TEMPLATE_SHA)
    .execute(db)
    .await
    .unwrap();
    sqlx::raw_sql(
        "
        INSERT INTO rule_versions(id,kind,version_tag,description,payload_sha256,status)
        VALUES (9104,'ai_output_schema','v1','AI v1 schema','v1','active');
        INSERT INTO article_ai_results(id,article_id,prompt_version,output_schema_version,model_id)
        VALUES (7145,1,9103,9104,'category-model');
        UPDATE articles SET state='ai_pending' WHERE id=1;
    ",
    )
    .execute(db)
    .await
    .unwrap();
}

async fn check_missing_evidence(url: Option<String>, legacy: bool) {
    let (site, db) = experiment_fixture(url).await;
    let task_id = if legacy {
        before_provenance(&site).await;
        seed_legacy_backfill(&db).await;
        for args in [
            &["-C", "ai", "ai-run"][..],
            &["migrate", "run"],
            &["migrate", "run", "--accept-legacy-holds", "2"],
        ] {
            let output = site
                .command()
                .env("OPENAI_API_KEY", "fixture-key")
                .args(args)
                .output()
                .unwrap();
            super::assert_exit(&output, 1, args);
            assert!(String::from_utf8_lossy(&output.stderr).contains("--accept-legacy-holds"));
            assert_eq!(
                ids(&db, "SELECT MAX(version) FROM _sqlx_migrations").await,
                [13]
            );
        }
        sqlx::query("UPDATE article_ai_results SET state='running', lease_owner='old-worker'")
            .execute(&db)
            .await
            .unwrap();
        let running = site.json("migrate", &["migrate", "run"], 1, false);
        assert_eq!(running["errors"][0]["kind"], "legacy_review_required");
        sqlx::query("UPDATE article_ai_results SET state='pending', lease_owner=NULL")
            .execute(&db)
            .await
            .unwrap();
        site.json(
            "migrate",
            &["migrate", "run", "--accept-legacy-holds", "1"],
            0,
            false,
        );
        7145
    } else {
        let queued = site.json("backfill", &EXPERIMENT, 0, false);
        assert_eq!(queued["summary"]["ai_tasks_inserted"], 1);
        let original = evidence(&db).await;
        sqlx::query("UPDATE article_ai_results SET input_json=NULL WHERE id=$1")
            .bind(original.id)
            .execute(&db)
            .await
            .unwrap();
        original.id
    };
    let args = [
        "-o",
        "json",
        "-C",
        "ai",
        "ai-run",
        "--batch-size",
        "1",
        "--max-batches",
        "1",
    ];
    for _ in 0..2 {
        let output = site
            .command()
            .env("OPENAI_API_KEY", "fixture-key")
            .args(args)
            .output()
            .unwrap();
        super::assert_exit(&output, 1, &args);
        let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["command"], "ai-run", "{receipt}");
        assert_eq!(receipt["status"], "fail", "{receipt}");
        assert_eq!(receipt["summary"]["process_input_blocked"], 1, "{receipt}");
        for field in [
            "process_claimed",
            "process_succeeded",
            "process_permanent_failed",
            "process_retryable_failed",
        ] {
            assert_eq!(receipt["summary"][field], 0, "{receipt}");
        }
        let error = &receipt["errors"][0];
        assert_eq!(error["kind"], "ai_input_blocked", "{receipt}");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("ai 任务 {task_id} ")),
            "{receipt}"
        );
        assert!(message.contains("--prompt-version-tag"), "{receipt}");
        let reason = if legacy {
            "旧任务"
        } else {
            "缺少原始回填输入"
        };
        assert!(message.contains(reason), "{receipt}");
        assert!(!message.contains("private article body") && !message.contains("fixture-key"));
        let blocked = ids(&db, "SELECT id FROM article_ai_results
            WHERE state='pending' AND attempt_count=0 AND lease_owner IS NULL AND lease_expires_at IS NULL
              AND started_at IS NULL AND completed_at IS NULL AND effective_model_id IS NULL
              AND input_json IS NULL AND length(input_block_reason)>0").await;
        assert_eq!(blocked, [task_id]);
        let intact = if legacy {
            "SELECT r.id FROM article_ai_results r JOIN rule_versions v ON v.id=r.prompt_version
             WHERE r.input_origin='legacy' AND r.input_sha256 IS NULL AND v.version_tag='old-test'
               AND NOT EXISTS (SELECT 1 FROM ai_backfill_definitions)"
        } else {
            "SELECT r.id FROM article_ai_results r JOIN ai_backfill_definitions d
             ON d.prompt_version=r.prompt_version
             WHERE r.input_origin='pinned' AND length(r.input_sha256)=64"
        };
        assert_eq!(ids(&db, intact).await, [task_id]);
        assert_eq!(
            ids(&db, "SELECT id FROM article_ai_results").await,
            [task_id]
        );
        assert_eq!(
            ids(&db, "SELECT id FROM articles WHERE state='ai_pending'").await,
            [1]
        );
        assert!(
            ids(&db, "SELECT ai_result_id FROM ai_backfill_attempts")
                .await
                .is_empty()
        );
    }
    if !legacy {
        // A held pinned task must never qualify for legacy retirement.
        retire_task(&site, task_id, "ai", &prompt_version(&db).await, 1);
        assert_eq!(
            ids(
                &db,
                "SELECT id FROM article_ai_results WHERE state='pending'"
            )
            .await,
            [task_id]
        );
    }
}

async fn prompt_version(db: &AnyPool) -> String {
    ids(db, "SELECT prompt_version FROM article_ai_results").await[0].to_string()
}

fn retire_task(
    site: &Site,
    task_id: i64,
    category: &str,
    prompt: &str,
    exit: i32,
) -> serde_json::Value {
    let id = task_id.to_string();
    site.json(
        "migrate",
        &[
            "-C",
            category,
            "migrate",
            "retire-legacy",
            "--task-id",
            &id,
            "--prompt-version",
            prompt,
            "--confirm",
        ],
        exit,
        false,
    )
}

#[tokio::test]
async fn legacy_retirement_checks_identity_and_preserves_history() {
    check_retirement(None).await;
}

#[tokio::test]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_legacy_retirement_checks_identity_and_preserves_history() {
    let (_container, url) = super::postgres_site_database().await;
    check_retirement(Some(url)).await;
}

async fn check_retirement(url: Option<String>) {
    let (site, db) = experiment_fixture(url).await;
    before_provenance(&site).await;
    seed_legacy_backfill(&db).await;
    let task_id = 7145_i64;
    let id = task_id.to_string();
    sqlx::query("UPDATE article_ai_results SET attempt_count=1,last_error_kind='http_status',last_error='HTTP 503' WHERE id=7145")
        .execute(&db).await.unwrap();
    site.json(
        "migrate",
        &["migrate", "run", "--accept-legacy-holds", "1"],
        0,
        false,
    );
    let version = prompt_version(&db).await;
    let retire =
        |category: &str, prompt: &str, exit| retire_task(&site, task_id, category, prompt, exit);
    // Migrating does not itself confirm that ai-run put the task on hold.
    retire("ai", &version, 1);
    let args = ["-C", "ai", "ai-run"];
    let output = site
        .command()
        .env("OPENAI_API_KEY", "fixture-key")
        .args(args)
        .output()
        .unwrap();
    super::assert_exit(&output, 1, &args);
    retire("other", &version, 1);
    retire("ai", "99999", 1);
    let rejected = site.json(
        "migrate",
        &[
            "-C",
            "ai",
            "migrate",
            "retire-legacy",
            "--task-id",
            &id,
            "--prompt-version",
            &version,
        ],
        2,
        false,
    );
    assert_eq!(
        rejected["errors"][0]["kind"],
        "legacy_confirmation_required"
    );
    sqlx::query("UPDATE article_ai_results SET lease_owner='other'")
        .execute(&db)
        .await
        .unwrap();
    retire("ai", &version, 1);
    sqlx::query("UPDATE article_ai_results SET lease_owner=NULL")
        .execute(&db)
        .await
        .unwrap();
    let receipt = retire("ai", &version, 0);
    assert_eq!(receipt["summary"]["task_id"], task_id);
    retire("ai", &version, 1);
    let summary = site.json("ai-run", &["-C", "ai", "ai-run"], 0, true);
    assert_eq!(summary["summary"]["process_input_blocked"], 0);
    assert_eq!(
        ids(
            &db,
            "SELECT id FROM article_ai_results WHERE state='permanent_failed'
        AND input_block_reason LIKE 'operator_retired_legacy:%' AND completed_at IS NOT NULL
        AND attempt_count=1 AND last_error_kind='http_status' AND last_error='HTTP 503'"
        )
        .await,
        [task_id]
    );
    assert_eq!(
        ids(&db, "SELECT id FROM articles WHERE state='ai_pending'").await,
        [1]
    );
}

#[test]
fn invalid_experiment_labels_leave_storage_unopened() {
    let site = Site::new("http://127.0.0.1:1");
    for tag in ["default", " ", "  default  "] {
        let mut args = EXPERIMENT;
        args[6] = tag;
        let err = site.json("backfill", &args, 1, false);
        assert!(
            err["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("--prompt-version-tag")
        );
        assert!(!site.path().join("data/rss-ai-news.db").exists(), "{tag:?}");
    }
}

#[test]
fn ai_backfill_requires_a_route_before_opening_storage_but_not_a_key() {
    let site = Site::new("http://127.0.0.1:1");
    for base in ["", "file:///tmp/provider"] {
        let output = site
            .command()
            .env("OPENAI_BASE_URL", base)
            .args(["-o", "json"])
            .args(EXPERIMENT)
            .output()
            .unwrap();
        super::assert_exit(&output, 1, &EXPERIMENT);
        let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["status"], "error");
        assert!(
            receipt["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("模型服务地址")
        );
        assert!(!site.path().join("data/rss-ai-news.db").exists());
    }
    let ok = site.json("backfill", &EXPERIMENT, 0, false);
    assert_eq!(ok["summary"]["ai_tasks_inserted"], 0);
    assert!(site.path().join("data/rss-ai-news.db").exists());
}
