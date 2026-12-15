//! Independent CLI processes sharing only the operator's configuration and DB.
use super::{Site, backfill::fixture};
use serde_json::{Value, json};
use sqlx::AnyPool;
use std::fs;

#[path = "screening_delivery.rs"]
mod delivery;

fn add(site: &Site, file: &str, suffix: &str) {
    let path = site.path().join("configs").join(file);
    let mut text = fs::read_to_string(&path).unwrap();
    text.push('\n');
    text.push_str(suffix);
    fs::write(path, text).unwrap();
}
const SETTINGS: &str = r#"
[decision]
enabled=true
provider="jev"
model="jev-latest"
api_key_env="OPENAI_API_KEY"
base_url="http://127.0.0.1:1"
max_state_chars=2000
"#;
const QUESTIONS: &str = r#"
[[category.decision.questions]]
id="q_keep"
type="noul"
instructions="Keep?"
[[category.decision.questions]]
id="q_importance"
type="score"
instructions="Rate?"
levels=["A","B","C","D","E"]
"#;
fn configure(site: &Site, mode: &str, action: &str, extra: &str) {
    add(site, "app.toml", SETTINGS);
    add(site, "categories/ai.toml", QUESTIONS);
    add(
        site,
        "categories/ai.toml",
        &format!(
            r#"
[category.screening]
workflow="jev_routed"
mode="{mode}"
jev_max_requests=0
{extra}
[[category.screening.routes]]
name="papers"
sources=["fixture"]
action="{action}"
{}"#,
            if action == "top_k" {
                "k=1\nperiod_hours=24"
            } else {
                ""
            }
        ),
    );
}
const POLICY: &str = "81f45c0603b51987b9f971e0af35c822498116132092a1de31f2765a25e53f6b";
async fn seed(db: &AnyPool) {
    sqlx::raw_sql(r#"
        INSERT INTO feed_entries(id,source_id,feed_entry_uid,normalized_link,link_hash,title_raw,state,discovered_at)
        VALUES (1,1,'u','u','u','article','persisted',CURRENT_TIMESTAMP);
        INSERT INTO decision_policies(policy_version,canonical_json) VALUES ('81f45c0603b51987b9f971e0af35c822498116132092a1de31f2765a25e53f6b','{"max_state_chars":2000,"policy_schema":1,"questions":[{"id":"q_keep","instructions":"Keep?","type":"noul"},{"id":"q_importance","instructions":"Rate?","levels":["A","B","C","D","E"],"type":"score"}],"state_shape":["title","body"]}');
    "#).execute(db).await.unwrap();
}
async fn article(db: &AnyPool, id: i64, keep: Option<f64>) {
    sqlx::query("INSERT INTO articles(id,content_hash,canonical_link,title,body_text,extractor_strategy,extractor_version,content_quality,origin_feed_entry_id,state) VALUES ($1,$2,'url','Title','Body','fixture',102,'good',1,'persisted')")
        .bind(id).bind(format!("hash-{id}")).execute(db).await.unwrap();
    if let Some(p) = keep {
        let doc = json!({"schema":1,"answers":[
            {"id":"q_keep","type":"noul","p_yes":p,"top_probability":null},
            {"id":"q_importance","type":"score","expected":2.0,"probabilities":[0.0,0.0,1.0,0.0,0.0],"spread_confidence":{"kind":"jev_score","value":1.0},"top_probability":null}
        ]});
        sqlx::query("INSERT INTO decision_results(article_id,category_key,policy_version,execution_key,provider,requested_model,state,reported_model,answers_json,state_sha256) VALUES ($1,'ai',$2,'jev:jev-latest','jev','jev-latest','succeeded','jev-1.14.0',$3,'da2b36b51e9d73c93dd952628f7b2f579c247afe21b7c0fc3153b9d82306132b')")
            .bind(id).bind(POLICY).bind(doc.to_string()).execute(db).await.unwrap();
    }
}
async fn ids(db: &AnyPool, sql: &'static str) -> Vec<i64> {
    sqlx::query_scalar(sql).fetch_all(db).await.unwrap()
}
fn backfill(site: &Site, tag: &str, release: bool) -> Value {
    let mut args = vec![
        "-C",
        "ai",
        "backfill",
        "--target",
        "ai",
        "--prompt-version-tag",
        tag,
    ];
    if release {
        args.push("--rescreened-only")
    }
    site.json("backfill", &args, 0, false)["summary"].clone()
}

#[tokio::test]
async fn enforced_skips_do_not_call_llm_and_only_explicit_backfill_reopens_them() {
    check_gate(None).await;
}
#[tokio::test]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_enforced_skips_require_explicit_backfill() {
    let (_c, url) = super::postgres_site_database().await;
    check_gate(Some(url)).await;
}
async fn check_gate(url: Option<String>) {
    let (site, db) = fixture(url).await;
    configure(&site, "enforce", "gate", "");
    seed(&db).await;
    article(&db, 1, Some(0.1)).await;
    article(&db, 2, Some(0.15)).await;
    article(&db, 3, Some(0.5)).await;
    let receipt = site.json(
        "ai-run",
        &["-C", "ai", "ai-run", "--batch-size", "3"],
        0,
        true,
    );
    assert_eq!(receipt["summary"]["task_gen_screened_out"], 3, "{receipt}");
    assert_eq!(receipt["summary"]["process_claimed"], 0);
    let reasons: Vec<String> =
        sqlx::query_scalar("SELECT reason FROM screening_outcomes ORDER BY article_id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(reasons, ["rejectable", "rejectable", "uncertain"]);
    assert_eq!(
        ids(
            &db,
            "SELECT id FROM articles WHERE state='publish_skipped' ORDER BY id"
        )
        .await,
        [1, 2, 3]
    );
    // Offline backfill cannot claim either a live or abandoned shadow job.
    for id in [4, 5] {
        article(&db, id, None).await;
    }
    sqlx::query("INSERT INTO decision_results(article_id,category_key,policy_version,execution_key,provider,requested_model,state,attempt_count,lease_owner,lease_expires_at)
      VALUES (4,'ai',$1,'jev:jev-latest','jev','jev-latest','running',1,'shadow','2099-01-01T00:00:00Z'),
             (5,'ai',$1,'jev:jev-latest','jev','jev-latest','running',1,'abandoned','2000-01-01T00:00:00Z')")
        .bind(POLICY).execute(&db).await.unwrap();
    let held = backfill(&site, "ordinary", false);
    assert_eq!(held["ai_tasks_inserted"], 0);
    assert_eq!(held["screening_deferred"], 2);
    let again = site.json("ai-run", &["-C", "ai", "ai-run"], 0, true);
    assert_eq!(again["summary"]["screening_deferred"], 2);
    assert_eq!(again["summary"]["task_gen_inserted"], 0);
    assert_eq!(
        ids(
            &db,
            "SELECT id FROM articles WHERE state='persisted' ORDER BY id"
        )
        .await,
        [4, 5]
    );
    assert_eq!(
        ids(
            &db,
            "SELECT article_id FROM screening_outcomes ORDER BY article_id"
        )
        .await,
        [1, 2, 3]
    );
    assert!(
        ids(&db, "SELECT id FROM article_ai_results")
            .await
            .is_empty()
    );
    sqlx::query("UPDATE articles SET state='published' WHERE id=3")
        .execute(&db)
        .await
        .unwrap();
    let released = backfill(&site, "release", true);
    assert_eq!(released["articles_scanned"], 2);
    assert_eq!(released["ai_tasks_inserted"], 2);
    let repeated = backfill(&site, "repeat-release", true);
    assert_eq!(repeated["articles_scanned"], 0);
    assert_eq!(repeated["ai_tasks_inserted"], 0);
    assert_eq!(ids(&db,"SELECT article_id FROM article_ai_results WHERE input_origin='pinned' ORDER BY article_id").await,[1,2]);
    assert_eq!(
        ids(
            &db,
            "SELECT id FROM articles WHERE state='ai_pending' ORDER BY id"
        )
        .await,
        [1, 2]
    );
    assert_eq!(
        ids(&db, "SELECT id FROM articles WHERE state='published'").await,
        [3]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_budget_waits_for_new_and_retryable_decisions() {
    check_prefetch(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_zero_budget_waits_for_new_and_retryable_decisions() {
    let (_container, url) = super::postgres_site_database().await;
    check_prefetch(Some(url)).await;
}

async fn check_prefetch(url: Option<String>) {
    use super::{Mock, MockServer, ResponseTemplate, method, path};
    let (mut site, db) = fixture(url).await;
    let server = MockServer::start().await;
    site.provider_url = server.uri();
    configure(&site, "enforce", "gate", "");
    set_jev_url(&site, &server.uri());
    let prefetch = || site.json("decision-run", &["-C", "ai", "decision-run"], 0, true);
    let run = || site.json("ai-run", &["-C", "ai", "ai-run"], 0, true);
    seed(&db).await;
    prefetch(); // A successful prefetch cannot cover later intake.
    article(&db, 1, None).await;
    sqlx::query("UPDATE articles SET extractor_strategy='readability',content_quality='high', canonical_link='https://example.test/new'")
        .execute(&db).await.unwrap();
    for failed in [false, true] {
        if failed {
            Mock::given(method("POST"))
                .and(path("/v1/systemone"))
                .respond_with(ResponseTemplate::new(503))
                .expect(1)
                .mount(&server)
                .await;
            prefetch();
            assert_eq!(
                ids(
                    &db,
                    "SELECT article_id FROM decision_results WHERE state='pending'"
                )
                .await,
                [1]
            );
            server.verify().await;
            server.reset().await;
        }
        let result = run();
        assert_eq!(result["summary"]["screening_deferred"], 1, "{result}");
        assert!(result["summary"].get("task_gen_screened_out").is_none());
        assert_eq!(
            ids(&db, "SELECT id FROM articles WHERE state='persisted'").await,
            [1]
        );
        assert!(
            ids(&db, "SELECT article_id FROM screening_outcomes")
                .await
                .is_empty()
        );
        assert!(
            ids(&db, "SELECT article_id FROM article_ai_results")
                .await
                .is_empty()
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        delivery::waiting(&site, &["-C", "ai", "publish", "--local-only"]);
    }
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(valuable())
        .expect(1)
        .mount(&server)
        .await;
    mount_llm(&server, 1).await;
    prefetch();
    for n in [1, 0] {
        let result = run();
        assert_eq!(result["summary"]["process_succeeded"], n, "{result}");
        assert!(result["summary"].get("screening_deferred").is_none());
    }
    assert_eq!(ids(&db, "SELECT article_id FROM screening_outcomes WHERE mode='enforce' AND reason='valuable' AND verdict='pass'").await,[1]);
    assert_eq!(
        ids(
            &db,
            "SELECT id FROM articles WHERE state='ready_for_publish'"
        )
        .await,
        [1]
    );
    server.verify().await;
    server.reset().await;
    let publish = ["-C", "ai", "publish", "--local-only"];
    site.json("publish", &publish, 0, false);
    site.json("publish", &publish, 0, false);
    assert_eq!(ids(&db, "SELECT article_id FROM publish_items").await, [1]);

    // Explicit dispatch still proceeds without a prefetched decision.
    let category = site.path().join("configs/categories/ai.toml");
    let original = fs::read_to_string(&category).unwrap();
    fs::write(
        &category,
        original.replace(
            "jev_max_requests=0",
            "jev_max_requests=0\non_unsure=\"dispatch\"",
        ),
    )
    .unwrap();
    article(&db, 2, None).await;
    sqlx::query("UPDATE articles SET extractor_strategy='readability',content_quality='high', canonical_link='https://example.test/dispatch' WHERE id=2")
        .execute(&db).await.unwrap();
    mount_llm(&server, 1).await;
    assert_eq!(run()["summary"]["process_succeeded"], 1);
    assert_eq!(
        ids(
            &db,
            "SELECT article_id FROM screening_outcomes WHERE reason='budget' AND verdict='pass'"
        )
        .await,
        [2]
    );
    server.verify().await;

    // Offline backfill has no automatic prefetch step and retains its policy.
    fs::write(&category, original).unwrap();
    article(&db, 3, None).await;
    backfill(&site, "offline", false);
    assert_eq!(
        ids(
            &db,
            "SELECT article_id FROM screening_outcomes WHERE reason='budget' AND verdict='skip'"
        )
        .await,
        [3]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observe_without_jev_delivers_after_expiry_but_waits_for_a_live_owner() {
    check_observe_expiry(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_observe_without_jev_delivers_after_expiry_but_waits_for_a_live_owner() {
    let (_container, url) = super::postgres_site_database().await;
    check_observe_expiry(Some(url)).await;
}

fn set_jev_url(site: &Site, url: &str) {
    let app = site.path().join("configs/app.toml");
    fs::write(
        &app,
        fs::read_to_string(&app)
            .unwrap()
            .replace("http://127.0.0.1:1", url),
    )
    .unwrap();
}

fn valuable() -> super::ResponseTemplate {
    super::ResponseTemplate::new(200).set_body_json(json!({
        "model":"jev-1.14.0", "usage":{"input_tokens":17}, "answers":{
            "q_keep":{"type":"noul","noul":0.95},
            "q_importance":{"type":"score","score":2,"confidence":1,
                "probabilities":{"0":0,"1":0,"2":1,"3":0,"4":0}}
        }
    }))
}

fn llm_reply() -> super::ResponseTemplate {
    let answer = json!({"keep_decision":true,"summary":"Summary","importance_score":88,"tags":[]});
    super::ResponseTemplate::new(200).set_body_json(json!({
        "choices":[{"message":{"content":answer.to_string()}}]
    }))
}

async fn mount_llm(server: &super::MockServer, calls: u64) {
    use super::{Mock, method, path};
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(llm_reply())
        .expect(calls)
        .mount(server)
        .await;
}
async fn check_observe_expiry(url: Option<String>) {
    let (mut site, db) = fixture(url).await;
    let server = super::MockServer::start().await;
    site.provider_url = server.uri();
    mount_llm(&server, 2).await;
    configure(&site, "observe", "gate", "");
    set_missing_jev(&site);
    seed(&db).await;
    for id in 1..=2 {
        article(&db, id, None).await;
    }
    sqlx::query("INSERT INTO decision_results(article_id,category_key,policy_version,execution_key,provider,requested_model,state,attempt_count,lease_owner,lease_expires_at)
      VALUES (1,'ai',$1,'jev:jev-latest','jev','jev-latest','running',1,'crashed','2000-01-01T00:00:00Z'),
             (2,'ai',$1,'jev:jev-latest','jev','jev-latest','running',1,'active','2099-01-01T00:00:00Z')")
        .bind(POLICY).execute(&db).await.unwrap();
    let offline = backfill(&site, "offline", false);
    assert_eq!(offline["screening_deferred"], 2);
    assert_eq!(offline["ai_tasks_inserted"], 0);
    assert_eq!(
        ids(
            &db,
            "SELECT article_id FROM decision_results WHERE state='running' ORDER BY article_id"
        )
        .await,
        [1, 2]
    );
    article(&db, 3, None).await;
    sqlx::query("UPDATE articles SET extractor_strategy='readability',content_quality='high', canonical_link='https://example.test/item'")
        .execute(&db).await.unwrap();
    for n in [2, 0] {
        let result = site.json(
            "ai-run",
            &["-C", "ai", "ai-run", "--batch-size", "5"],
            0,
            true,
        );
        let summary = &result["summary"];
        assert_eq!(summary["process_succeeded"], n, "{result}");
        assert_eq!(summary["screening_deferred"], 1);
        assert_eq!(summary["task_gen_scanned"], n);
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert_eq!(ids(&db,"SELECT article_id FROM screening_outcomes WHERE mode='observe' AND evidence_reason='missing' ORDER BY article_id").await,[1,3]);
    assert_eq!(ids(&db,"SELECT article_id FROM decision_results WHERE state='pending' AND lease_owner IS NULL AND lease_expires_at IS NULL AND attempt_count=1").await,[1]);
    assert_eq!(
        ids(
            &db,
            "SELECT article_id FROM decision_results WHERE state='running' AND lease_owner='active'"
        )
        .await,
        [2]
    );
    assert_eq!(
        ids(&db, "SELECT id FROM articles WHERE state='persisted'").await,
        [2]
    );
}

#[tokio::test]
async fn quota_ranks_before_enqueue_and_survives_restarts() {
    check_quota(None).await;
}
#[tokio::test]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_quota_ranks_before_enqueue_and_survives_restarts() {
    let (_c, url) = super::postgres_site_database().await;
    check_quota(Some(url)).await;
}
async fn check_quota(url: Option<String>) {
    let (site, db) = fixture(url).await;
    configure(&site, "enforce", "top_k", "");
    seed(&db).await;
    article(&db, 1, Some(0.3)).await;
    article(&db, 2, Some(0.8)).await;
    assert_eq!(backfill(&site, "ranking", false)["ai_tasks_inserted"], 1);
    assert_eq!(
        ids(&db, "SELECT article_id FROM article_ai_results").await,
        [2]
    );
    article(&db, 3, Some(1.)).await;
    assert_eq!(backfill(&site, "ranking", false)["ai_tasks_inserted"], 0);
    assert_eq!(ids(&db,"SELECT article_id FROM screening_outcomes WHERE reason='below_quota' ORDER BY article_id").await,[1,3]);
    assert_eq!(ids(&db,"SELECT article_id FROM screening_outcomes WHERE evidence_reason='scored' AND approval_status='not_required' AND quota_status='below_quota' ORDER BY article_id").await,[1,3]);
    sqlx::query("UPDATE screening_outcomes SET created_at='2001-01-01T00:00:00Z'")
        .execute(&db)
        .await
        .unwrap();
    article(&db, 4, Some(0.9)).await;
    assert_eq!(backfill(&site, "ranking", false)["ai_tasks_inserted"], 1);
    assert_eq!(
        ids(
            &db,
            "SELECT article_id FROM screening_outcomes WHERE verdict='pass' ORDER BY article_id"
        )
        .await,
        [2, 4]
    );
}

#[tokio::test]
async fn observe_rolls_back_outcome_task_and_article_then_retries_once() {
    let (site, db) = fixture(None).await;
    configure(&site, "observe", "gate", "");
    seed(&db).await;
    article(&db, 1, Some(0.01)).await;
    sqlx::raw_sql("CREATE TRIGGER pause BEFORE UPDATE OF state ON articles BEGIN SELECT RAISE(ABORT,'paused'); END;").execute(&db).await.unwrap();
    let output = site
        .command()
        .args([
            "-C",
            "ai",
            "backfill",
            "--target",
            "ai",
            "--prompt-version-tag",
            "retry",
        ])
        .output()
        .unwrap();
    super::assert_exit(&output, 1, &["backfill"]);
    assert!(
        ids(&db, "SELECT article_id FROM screening_outcomes")
            .await
            .is_empty()
    );
    assert!(
        ids(&db, "SELECT id FROM article_ai_results")
            .await
            .is_empty()
    );
    assert_eq!(
        ids(&db, "SELECT id FROM articles WHERE state='persisted'").await,
        [1]
    );
    sqlx::query("DROP TRIGGER pause")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(backfill(&site, "retry", false)["ai_tasks_inserted"], 1);
    assert_eq!(backfill(&site, "retry", false)["ai_tasks_inserted"], 0);
    assert_eq!(ids(&db,"SELECT s.article_id FROM screening_outcomes s JOIN article_ai_results r ON r.id=s.ai_result_id WHERE s.mode='observe' AND s.verdict='skip' AND s.reason='rejectable' AND r.input_origin='pinned'").await,[1]);
}

#[tokio::test]
async fn approval_drift_observes_and_corrupt_answers_never_rank() {
    for (extra, reason) in [
        (
            format!(
                "[category.screening.approval]\npolicy_version=\"{POLICY}\"\napproved_models=[\"jev-1.13.0\"]"
            ),
            "model_not_approved",
        ),
        ("on_unsure=\"dispatch\"".into(), "malformed"),
    ] {
        let (site, db) = fixture(None).await;
        configure(&site, "enforce", "gate", &extra);
        seed(&db).await;
        article(&db, 1, Some(0.1)).await;
        if reason == "malformed" {
            sqlx::query("UPDATE decision_results SET answers_json='{}'")
                .execute(&db)
                .await
                .unwrap();
        }
        assert_eq!(backfill(&site, "observe", false)["ai_tasks_inserted"], 1);
        let row: (String, String) = sqlx::query_as(
            "SELECT reason,mode FROM screening_outcomes WHERE score IS NULL OR mode='observe'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(row.0, reason);
        assert_eq!(
            row.1,
            if reason == "malformed" {
                "enforce"
            } else {
                "observe"
            }
        );
    }
}
fn set_missing_jev(site: &Site) {
    for (file, from, to) in [
        (
            "app.toml",
            SETTINGS.to_owned(),
            SETTINGS.replace("OPENAI_API_KEY", "MISSING_JEV"),
        ),
        (
            "categories/ai.toml",
            "jev_max_requests=0".into(),
            "jev_max_requests=1".into(),
        ),
    ] {
        let path = site.path().join("configs").join(file);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(&from));
        fs::write(path, text.replace(&from, &to)).unwrap();
    }
}

#[test]
fn missing_jev_credentials_block_online_enforcement_before_storage() {
    for (mode, action, exit) in [
        ("enforce", "gate", 78),
        ("enforce", "top_k", 78),
        ("observe", "gate", 0),
        ("enforce", "llm", 0),
    ] {
        let site = Site::new("http://127.0.0.1:1");
        configure(&site, mode, action, "");
        set_missing_jev(&site);
        let args = ["-C", "ai", "ai-run"];
        let out = site
            .command()
            .env("OPENAI_API_KEY", "fixture-key")
            .env_remove("MISSING_JEV")
            .args(args)
            .output()
            .unwrap();
        super::assert_exit(&out, exit, &args);
        assert_eq!(site.path().join("data/rss-ai-news.db").exists(), exit == 0);
        if exit == 78 {
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains("screening") && !err.contains("fixture-key"));
        }
    }
}

#[test]
fn invalid_routes_fail_before_opening_storage() {
    let site = Site::new("http://127.0.0.1:1");
    configure(&site, "enforce", "gate", "");
    add(
        &site,
        "categories/ai.toml",
        "[[category.screening.routes]]\nname='duplicate'\nsources=['fixture']\naction='llm'",
    );
    let args = ["-C", "ai", "ai-run"];
    let out = site
        .command()
        .env("OPENAI_API_KEY", "fixture-key")
        .args(args)
        .output()
        .unwrap();
    super::assert_exit(&out, 78, &args);
    assert!(!site.path().join("data/rss-ai-news.db").exists());
    assert!(String::from_utf8_lossy(&out.stderr).contains("screening"));
}

#[tokio::test]
async fn stale_snapshots_only_retire_before_delivery_without_an_active_retry() {
    check_retirement(None).await;
}
#[tokio::test]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_stale_snapshots_only_retire_before_delivery() {
    let (_c, url) = super::postgres_site_database().await;
    check_retirement(Some(url)).await;
}
async fn check_retirement(url: Option<String>) {
    let (site, db) = fixture(url).await;
    for id in 1_i64..=19 {
        sqlx::query("INSERT INTO publish_records(id,idempotency_key,category_key,report_date,target_timezone,render_version,selection_policy_version,state,snapshot_frozen_at,updated_at)
        VALUES ($1,$2,'ai','2001-01-01','Asia/Shanghai',101,102,'snapshot_frozen','2001-01-01T00:00:00Z','2001-01-02T00:00:00Z')")
            .bind(id).bind(format!("idle-{id}")).execute(&db).await.unwrap();
    }
    sqlx::raw_sql("
        UPDATE publish_records SET state='rendered',rendered_at='2001-01-01T01:00:00Z' WHERE id=2;
        UPDATE publish_records SET state='stored_local' WHERE id=3;
        UPDATE publish_records SET last_error_kind='remote_write_unverified' WHERE id=4;
        UPDATE publish_records SET lease_owner='active', lease_expires_at='2099-01-01T00:00:00Z' WHERE id=5;
        UPDATE publish_records SET next_attempt_at='2099-01-01T00:00:00Z' WHERE id=6;
        UPDATE publish_records SET updated_at=CURRENT_TIMESTAMP WHERE id=7;
        UPDATE publish_records SET report_date='2099-01-01' WHERE id=8;
        UPDATE publish_records SET target_timezone='UTC' WHERE id=9;
        UPDATE publish_records SET category_key='other' WHERE id=10;
        UPDATE publish_records SET commit_sha='receipt' WHERE id=11;
        UPDATE publish_records SET local_path='output.md' WHERE id=12;
        UPDATE publish_records SET report_date='invalid' WHERE id=13;
        UPDATE publish_records SET unverified_write_path='uncertain.md' WHERE id=14;
        UPDATE publish_records SET unverified_write_blob_shas='abc' WHERE id=15;
        UPDATE publish_records SET unverified_write_authorized_at='2001-01-02T00:00:00Z' WHERE id=16;
        UPDATE publish_records SET remote_published_at='2001-01-02T00:00:00Z' WHERE id=17;
        UPDATE publish_records SET rendered_at=CURRENT_TIMESTAMP, state='rendered' WHERE id=18;
        UPDATE publish_records SET report_date='2001-02-29' WHERE id=19;
    ").execute(&db).await.unwrap();
    let run = || site.json("publish-maintenance", &["publish-maintenance"], 0, false);
    assert!(run()["summary"].get("retired_snapshot_ids").is_none());
    assert!(
        ids(&db, "SELECT id FROM publish_records WHERE state='failed'")
            .await
            .is_empty()
    );
    let path = site.path().join("configs/app.toml");
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace("[publish]\n", "[publish]\nstale_snapshot_hours=72\n"),
    )
    .unwrap();
    assert_eq!(run()["summary"]["retired_snapshot_ids"], json!([1, 2]));
    assert_eq!(ids(&db,"SELECT id FROM publish_records WHERE state='failed' AND last_error_kind='stale_snapshot' ORDER BY id").await,[1,2]);
    assert!(run()["summary"].get("retired_snapshot_ids").is_none());
    assert_eq!(
        ids(
            &db,
            "SELECT id FROM publish_records WHERE state<>'failed' ORDER BY id"
        )
        .await,
        (3..=19).collect::<Vec<i64>>()
    );
}

#[tokio::test]
async fn scheduled_retirement_keeps_history_and_allows_exactly_one_new_delivery() {
    let (site, db) = fixture(None).await;
    let app = site.path().join("configs/app.toml");
    fs::write(
        &app,
        fs::read_to_string(&app)
            .unwrap()
            .replace("[publish]\n", "[publish]\nstale_snapshot_hours=72\n")
            .replace("[ai]\nenabled = true", "[ai]\nenabled = false")
            .replace("include_unscored = false", "include_unscored = true"),
    )
    .unwrap();
    seed(&db).await;
    article(&db, 1, None).await;
    sqlx::raw_sql(
        "CREATE TRIGGER stop_after_freeze BEFORE UPDATE OF lease_owner ON publish_records
        WHEN NEW.lease_owner IS NOT NULL AND OLD.state='snapshot_frozen'
        BEGIN SELECT RAISE(ABORT,'stage interrupted');END;",
    )
    .execute(&db)
    .await
    .unwrap();
    let output = site
        .command()
        .args([
            "-C",
            "ai",
            "publish",
            "--date",
            "2001-01-01",
            "--force",
            "--local-only",
        ])
        .output()
        .unwrap();
    super::assert_exit(&output, 1, &["publish"]);
    let old: i64 =
        sqlx::query_scalar("SELECT id FROM publish_records WHERE state='snapshot_frozen'")
            .fetch_one(&db)
            .await
            .unwrap();
    sqlx::raw_sql("DROP TRIGGER stop_after_freeze;
          UPDATE publish_records SET updated_at='2001-01-01T00:00:00Z',snapshot_frozen_at='2001-01-01T00:00:00Z'").execute(&db).await.unwrap();
    let explicit = site.json(
        "publish",
        &[
            "-C",
            "ai",
            "publish",
            "--date",
            "2001-01-02",
            "--local-only",
        ],
        0,
        false,
    );
    assert_eq!(explicit["summary"]["items"], 0);
    assert_eq!(
        ids(
            &db,
            "SELECT id FROM publish_records WHERE state='snapshot_frozen'"
        )
        .await,
        [old]
    );
    let normal = || {
        site.json(
            "publish",
            &["-C", "ai", "publish", "--local-only"],
            0,
            false,
        )
    };
    let current = normal();
    assert_eq!(current["summary"]["items"], 1, "{current}");
    let new = current["summary"]["publish_record_id"].as_i64().unwrap();
    assert_ne!(old, new);
    assert_eq!(ids(&db,"SELECT id FROM publish_records WHERE state='failed' AND last_error_kind='stale_snapshot'").await,[old]);
    assert_eq!(ids(&db,"SELECT publish_record_id FROM publish_items WHERE article_id=1 ORDER BY publish_record_id").await,[old,new]);
    assert_eq!(
        ids(&db, "SELECT id FROM articles WHERE state='published'").await,
        [1]
    );
    let path = current["summary"]["local_path"].as_str().unwrap();
    let file = site.path().join(path);
    let report = fs::read(&file).unwrap();
    assert!(!report.is_empty());
    assert_eq!(normal()["summary"]["publish_record_id"], new);
    assert_eq!(fs::read(file).unwrap(), report);
    assert_eq!(
        ids(
            &db,
            "SELECT id FROM publish_records WHERE state='published_local'"
        )
        .await,
        [new]
    );
}

#[tokio::test]
async fn concurrent_routing_cannot_double_spend_the_last_slot() {
    check_concurrency(None).await;
}

#[tokio::test]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_concurrent_routing_cannot_double_spend_the_last_slot() {
    let (_c, url) = super::postgres_site_database().await;
    check_concurrency(Some(url)).await;
}

async fn check_concurrency(url: Option<String>) {
    let (site, db) = fixture(url).await;
    configure(&site, "enforce", "top_k", "");
    seed(&db).await;
    article(&db, 1, Some(0.7)).await;
    article(&db, 2, Some(0.8)).await;
    sqlx::raw_sql(
        "UPDATE articles SET created_at='2026-01-01T00:00:00Z' WHERE id=1;
                   UPDATE articles SET created_at='2026-01-02T00:00:00Z' WHERE id=2;",
    )
    .execute(&db)
    .await
    .unwrap();
    let invoke = |date: &str| {
        site.json(
            "backfill",
            &[
                "-C",
                "ai",
                "backfill",
                "--target",
                "ai",
                "--date-from",
                date,
                "--date-to",
                date,
                "--prompt-version-tag",
                date,
            ],
            0,
            false,
        )
    };
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| invoke("2026-01-01"));
        let b = invoke("2026-01-02");
        (a.join().unwrap(), b)
    });
    assert_eq!(
        a["summary"]["ai_tasks_inserted"].as_i64().unwrap()
            + b["summary"]["ai_tasks_inserted"].as_i64().unwrap(),
        1
    );
    assert_eq!(
        ids(
            &db,
            "SELECT article_id FROM screening_outcomes WHERE verdict='pass'"
        )
        .await,
        ids(&db, "SELECT article_id FROM article_ai_results").await
    );
    assert_eq!(
        ids(
            &db,
            "SELECT article_id FROM screening_outcomes WHERE reason='below_quota'"
        )
        .await
        .len(),
        1
    );
}
