//! Hold the actual Jev response until an independent run has tried to publish.
use super::{add, article, configure, fixture, ids, mount_llm, seed, set_jev_url, valuable};
use crate::{Mock, MockServer, ResponseTemplate, Site, assert_exit, method, path};
use serde_json::Value;
use std::{
    fs,
    process::Stdio,
    sync::{Mutex, mpsc},
    time::Duration,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn daily_freeze_waits_for_overlapping_prefetch() {
    check_delivery(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_daily_freeze_waits_for_overlapping_prefetch() {
    let (_container, url) = crate::postgres_site_database().await;
    check_delivery(Some(url)).await;
}

pub(super) fn waiting(site: &Site, args: &[&str]) {
    let out = site
        .command()
        .args(["-o", "json"])
        .args(args)
        .output()
        .unwrap();
    assert_exit(&out, 1, args);
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let errors = doc["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{doc}");
    assert!(
        errors[0]["message"]
            .as_str()
            .unwrap()
            .contains("[ai] freeze ScreeningPending"),
        "{doc}"
    );
}

// Synchronize on receipt of the actual POST. Timeouts only bound failures.
async fn held_post(
    server: &MockServer,
    route: &'static str,
    reply: fn() -> ResponseTemplate,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, ready) = mpsc::channel();
    let (send, release) = mpsc::channel();
    let release = Mutex::new(release);
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(move |_: &wiremock::Request| {
            entered.send(()).unwrap();
            release.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
            reply()
        })
        .expect(1)
        .mount(server)
        .await;
    (ready, send)
}

const TIMEOUT: Duration = Duration::from_secs(20);

fn worker(site: &Site, args: &[&str]) -> std::process::Child {
    site.command()
        .env("OPENAI_API_KEY", "fixture-key")
        .args(["-o", "json"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

async fn check_delivery(url: Option<String>) {
    let (mut site, db) = fixture(url).await;
    let http = MockServer::start().await;
    let jev = MockServer::start().await;
    let base = http.uri();
    site.provider_url = base.clone();
    configure(&site, "observe", "gate", "");
    set_jev_url(&site, &jev.uri());
    let category = site.path().join("configs/categories/ai.toml");
    fs::write(
        &category,
        fs::read_to_string(&category)
            .unwrap()
            .replace("http://127.0.0.1:1", &base),
    )
    .unwrap();
    add(
        &site,
        "categories/ai.toml",
        &format!(
            r#"
[[sources]]
key="direct"
display_name="Direct"
feed_url="{base}/direct"
feed_kind="rss"
priority=2
enabled=true"#
        ),
    );
    fs::write(
        site.path().join("configs/categories/other.toml"),
        format!(
            r#"schema_version="1"
[category]
key="other"
display_name="Other"
priority=20
[[sources]]
key="second"
display_name="Other"
feed_url="{base}/other"
feed_kind="rss"
priority=1
enabled=true"#
        ),
    )
    .unwrap();
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_string(
        format!(r#"<rss version="2.0"><channel><title>Empty</title><link>{base}</link><description>Empty</description></channel></rss>"#)))
        .mount(&http).await;
    mount_llm(&http, 2).await;
    seed(&db).await;
    for (id, route) in [(1, "feed"), (2, "other")] {
        sqlx::query("UPDATE feed_sources SET feed_url=$1 WHERE id=$2")
            .bind(format!("{base}/{route}"))
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO feed_sources (id,category_key,source_key,display_name,feed_url,feed_kind,config_version)
        VALUES (3,'ai','direct','Direct',$1,'rss',101)")
        .bind(format!("{base}/direct")).execute(&db).await.unwrap();
    sqlx::raw_sql("
        INSERT INTO feed_entries(id,source_id,feed_entry_uid,normalized_link,link_hash,title_raw,state,discovered_at)
        VALUES (2,3,'d','d','d','direct','persisted',CURRENT_TIMESTAMP),
               (3,2,'o','o','o','other','persisted',CURRENT_TIMESTAMP);
    ").execute(&db).await.unwrap();
    for id in 1..=3 {
        article(&db, id, None).await;
        sqlx::query("UPDATE articles SET origin_feed_entry_id=id,extractor_strategy='readability',content_quality='high',canonical_link=$1 WHERE id=$2")
            .bind(format!("{base}/article-{id}")).bind(id).execute(&db).await.unwrap();
    }

    let (ready, send) = held_post(&jev, "/v1/systemone", valuable).await;
    let prefetch = worker(&site, &["-C", "ai", "decision-run", "--max-requests", "1"]);
    ready.recv_timeout(TIMEOUT).unwrap();
    let run = ["run", "--publish-date", "2026-01-23"];
    let publish = [
        "-C",
        "ai",
        "publish",
        "--date",
        "2026-01-23",
        "--local-only",
    ];
    let first = site
        .command()
        .env("OPENAI_API_KEY", "fixture-key")
        .args(["-o", "json"])
        .args(run)
        .output()
        .unwrap();
    send.send(()).unwrap();
    assert_exit(&prefetch.wait_with_output().unwrap(), 0, &["decision-run"]);
    assert_exit(&first, 1, &run);
    let doc: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(doc["summary"]["ai_run"]["screening_deferred"], 1, "{doc}");
    assert_eq!(doc["summary"]["ai_run"]["process_succeeded"], 2, "{doc}");
    assert_eq!(ids(&db, "SELECT article_id FROM publish_items").await, [3]);
    let held = ids(&db, "SELECT id FROM publish_records WHERE category_key='ai' AND state='pending' AND lease_owner IS NULL AND attempt_count=0 AND stage_attempt_count=0").await;
    assert_eq!(held.len(), 1, "{doc}");
    assert!(crate::run_publication(&doc, "ai")["local_path"].is_null());
    assert!(!site.path().join("output/AI").exists());
    // A completed judgment alone is still not a scored article. Standalone
    // publish must see the hold too, even in a fresh process.
    waiting(&site, &publish);
    assert_eq!(ids(&db, "SELECT article_id FROM publish_items").await, [3]);
    // A second publish between task creation and the LLM response also waits.
    let llm = MockServer::start().await;
    site.provider_url = llm.uri();
    let (ready, send) = held_post(&llm, "/v1/chat/completions", super::llm_reply).await;
    let retry = worker(&site, &run);
    ready.recv_timeout(TIMEOUT).unwrap();
    waiting(&site, &publish);
    send.send(()).unwrap();
    let output = retry.wait_with_output().unwrap();
    assert_exit(&output, 0, &run);
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    let publication = crate::run_publication(&receipt, "ai");
    assert_eq!(publication["publish_record_id"], held[0]);
    let file = site
        .path()
        .join(publication["local_path"].as_str().unwrap());
    assert!(file.ends_with("AI/2026/20260123.md"), "{file:?}");
    let content = fs::read_to_string(&file).unwrap();
    for id in 1..=2 {
        assert!(
            content.contains(&format!("{base}/article-{id}")),
            "{content}"
        );
    }
    site.json("run", &run, 0, true);
    assert_eq!(fs::read_to_string(&file).unwrap(), content);
    assert_eq!(
        ids(
            &db,
            "SELECT id FROM publish_records WHERE category_key='ai' AND state='published_local'"
        )
        .await,
        held
    );
    assert_eq!(
        ids(
            &db,
            "SELECT article_id FROM publish_items ORDER BY article_id"
        )
        .await,
        [1, 2, 3]
    );
    http.verify().await;
    jev.verify().await;
    llm.verify().await;

    // A direct source and a screened article outside the source-time window
    // must not delay a new day. A fresh screened article must not rewrite
    // yesterday's completed report, even when it blocks a new one.
    article(&db, 4, Some(0.95)).await;
    article(&db, 5, Some(0.95)).await;
    sqlx::raw_sql(
        "
        UPDATE feed_entries SET published_at='2001-01-01T00:00:00Z' WHERE id=1;
        UPDATE articles SET origin_feed_entry_id=2 WHERE id=5;
    ",
    )
    .execute(&db)
    .await
    .unwrap();
    let mut next = publish;
    next[4] = "2026-01-24";
    site.json("publish", &next, 0, false);
    sqlx::query("UPDATE feed_entries SET published_at=CURRENT_TIMESTAMP WHERE id=1")
        .execute(&db)
        .await
        .unwrap();
    waiting(&site, &next);
    site.json("publish", &publish, 0, false);
    assert_eq!(fs::read_to_string(file).unwrap(), content);
}
