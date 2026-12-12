use serde_json::{Value, json};
use sqlx::{AnyPool, ConnectOptions, SqlitePool, sqlite::SqliteConnectOptions};

use super::{Mock, MockServer, ResponseTemplate, Site, method, path};

const LINK: &str = "https://example.test/shared";
const SECRET: &str = "fixture-private-value";

async fn serve(server: &MockServer, items: &[(&str, &str)]) {
    serve_tagged(server, items, "\"v1\"").await;
}

async fn serve_tagged(server: &MockServer, items: &[(&str, &str)], etag: &str) {
    server.reset().await;
    let items = items.iter().map(|(uid, link)| {
        format!(r#"<item><guid isPermaLink="false">{uid}</guid><link>{link}</link><title>News</title></item>"#)
    }).collect::<String>();
    let feed = format!(
        r#"<rss version="2.0"><channel><title>News</title><link>{LINK}</link><description>Fixture</description>{items}</channel></rss>"#
    );
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", etag)
                .set_body_raw(feed, "application/rss+xml"),
        )
        .expect(1)
        .mount(server)
        .await;
}

/// A constraint failure elsewhere in the same INSERT must leave this HTTP
/// representation retryable, including entries past the failing row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_feed_write_keeps_its_validator_and_retry_drains_the_backlog() {
    check_feed_write_recovery(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_failed_feed_write_keeps_its_validator_and_retry_drains_the_backlog() {
    let (_database, url) = super::postgres_site_database().await;
    check_feed_write_recovery(Some(url)).await;
}

async fn check_feed_write_recovery(postgres_url: Option<String>) {
    let server = MockServer::start().await;
    let mut site = Site::new(&server.uri());
    if let Some(url) = postgres_url {
        site.use_postgres(url);
    }
    let urls = ["seed", "kept", "blocked", "last"].map(|name| format!("{}/{name}", server.uri()));
    let seed = ("seed", urls[0].as_str());
    serve(&server, &[seed]).await;
    site.json("ingest", &["ingest", "--skip-fetch"], 0, true);
    sqlx::any::install_default_drivers();
    let sqlite_url = SqliteConnectOptions::new()
        .filename(site.path().join("data/rss-ai-news.db"))
        .to_url_lossy();
    let db = AnyPool::connect(site.database_url.as_deref().unwrap_or(sqlite_url.as_str()))
        .await
        .unwrap();
    // Both DBs must propagate an unrelated UNIQUE violation. SQLite also
    // exercises a write performed indirectly by a trigger.
    let (install, remove) = if site.database_url.is_some() {
        (
            "CREATE UNIQUE INDEX fixture_guard ON feed_entries(title_raw)
          WHERE feed_entry_uid IN ('seed', 'blocked')",
            "DROP INDEX fixture_guard",
        )
    } else {
        ("CREATE TABLE fixture_audit (slot TEXT UNIQUE);
          INSERT INTO fixture_audit VALUES ('occupied');
          CREATE TRIGGER audit_insert BEFORE INSERT ON feed_entries
          WHEN NEW.feed_entry_uid = 'blocked' BEGIN INSERT INTO fixture_audit VALUES ('occupied'); END;",
         "DROP TRIGGER audit_insert")
    };
    sqlx::raw_sql(install).execute(&db).await.unwrap();
    let mut items = vec![seed; 80];
    items.push(("new-uid-same-link", urls[0].as_str()));
    items.extend([
        ("kept", urls[1].as_str()),
        ("blocked", urls[2].as_str()),
        ("last", urls[3].as_str()),
    ]);
    serve_tagged(&server, &items, "\"v2\"").await;
    let output = site
        .command()
        .args(["-o", "json", "ingest", "--skip-fetch"])
        .output()
        .unwrap();
    super::assert_exit(&output, 1, &["ingest", "--skip-fetch"]);
    let failed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(failed["status"], "fail", "{failed}");
    assert_eq!(failed["errors"][0]["kind"], "ingest_storage_failed");
    assert_eq!(failed["summary"]["sources_storage_failed"], 1);
    assert_eq!(failed["summary"]["entries_discovered"], 83);
    assert_eq!(failed["summary"]["entries_inserted"], 1);
    let source: (String, String) = sqlx::query_as("SELECT etag, last_error_kind FROM feed_sources")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(source, ("\"v1\"".into(), "conflict".into()));
    let totals: String = sqlx::query_scalar("SELECT context_json FROM run_events WHERE stage='ingest' AND event_kind='run_completed' ORDER BY id DESC LIMIT 1")
        .fetch_one(&db).await.unwrap();
    let totals: Value = serde_json::from_str(&totals).unwrap();
    assert_eq!(totals["entries_uid_dup"], 80);
    assert_eq!(totals["entries_link_dup"], 1);
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT feed_entry_uid FROM feed_entries ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(stored, ["seed", "kept"]);
    server.verify().await;

    sqlx::query(remove).execute(&db).await.unwrap();
    serve_tagged(&server, &items, "\"v2\"").await;
    for name in ["seed", "kept", "blocked", "last"] {
        let html = include_str!("../../crates/extractor/tests/fixtures/simple_article.html")
            .replace("Research news systems", &format!("Article about {name}"));
        Mock::given(method("GET"))
            .and(path(format!("/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(html))
            .expect(1)
            .mount(&server)
            .await;
    }
    let recovered = site.json(
        "ingest",
        &["ingest", "--batch-size", "4", "--max-batches", "1"],
        0,
        true,
    );
    let summary = &recovered["summary"];
    assert_eq!(summary["sources_succeeded"], 1, "{recovered}");
    assert_eq!(summary["entries_discovered"], 84);
    assert_eq!(summary["entries_inserted"], 2);
    assert_eq!(summary["extract_work"]["claimed"], 4);
    assert_eq!(summary["articles_persisted"], 4);
    assert_eq!(site.entry_states(), vec!["persisted"; 4]);
    let source: (String, Option<String>) =
        sqlx::query_as("SELECT etag, last_error_kind FROM feed_sources")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(source, ("\"v2\"".into(), None));
    let requests = server.received_requests().await.unwrap();
    let feed = requests
        .iter()
        .find(|request| request.url.path() == "/feed")
        .unwrap();
    assert_eq!(feed.headers.get("if-none-match").unwrap(), "\"v1\"");
    server.verify().await;
}

/// A source can return HTTP 200 each day with both old UIDs and renamed ones
/// pointing at the same URL. Check the operator's counters and the persisted
/// evidence after a small repeat, a large repeat and a mid-feed storage error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_feeds_preserve_audit_bytes_counts_and_partial_failure() {
    let server = MockServer::start().await;
    let site = Site::new(&server.uri());
    let args = ["ingest", "--skip-fetch"];
    serve(&server, &[("seed", LINK)]).await;
    assert_eq!(
        site.json("ingest", &args, 0, true)["summary"]["entries_inserted"],
        1
    );
    let db = SqlitePool::connect_with(
        SqliteConnectOptions::new().filename(site.path().join("data/rss-ai-news.db")),
    )
    .await
    .unwrap();
    let link_hash: String = sqlx::query_scalar("SELECT link_hash FROM feed_entries")
        .fetch_one(&db)
        .await
        .unwrap();
    for (round, (pairs, fail)) in [(1, false), (95, false), (3, true)].into_iter().enumerate() {
        let uids: Vec<_> = (0..pairs)
            .map(|i| format!("日报🦀{i} \\\" Authorization: Bearer {SECRET}"))
            .collect();
        let mut items = Vec::new();
        let mut links = Vec::new();
        let mut same_uids = Vec::new();
        for uid in &uids {
            items.extend([
                ("seed", "https://example.test/different"),
                (uid.as_str(), LINK),
            ]);
            same_uids.push(json!({"feed_entry_uid":"seed"}));
            links.push(json!({
                "feed_entry_uid": uid.replace(SECRET, "***"),
                "link_hash": link_hash,
                "normalized_link": LINK,
            }));
        }
        if fail {
            sqlx::query(
                "CREATE TRIGGER stop_ingest BEFORE INSERT ON feed_entries
                 WHEN NEW.feed_entry_uid='stop'
                 BEGIN SELECT RAISE(ABORT, 'fixture storage error'); END",
            )
            .execute(&db)
            .await
            .unwrap();
            items.extend([
                ("kept", "https://example.test/kept"),
                ("stop", "https://example.test/new"),
                ("unvisited", LINK),
            ]);
        }
        serve(&server, &items).await;
        let output = site
            .command()
            .args(["-o", "json"])
            .args(args)
            .output()
            .unwrap();
        super::assert_exit(&output, i32::from(fail), &args);
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        let summary = &receipt["summary"];
        assert_eq!(
            summary["sources_storage_failed"],
            i32::from(fail),
            "{receipt}"
        );
        assert_eq!(
            summary["entries_discovered"],
            pairs * 2 + 2 * i32::from(fail)
        );
        assert_eq!(summary["entries_inserted"], i32::from(fail));
        assert_eq!(receipt["status"], if fail { "fail" } else { "success" });
        let errors = receipt["errors"].as_array().unwrap();
        assert_eq!(errors.len(), usize::from(fail));
        if fail {
            assert_eq!(errors[0]["kind"], "ingest_storage_failed");
            assert!(errors[0]["message"].as_str().unwrap().contains("persist"));
        }
        let (audit, totals): (String, String) = sqlx::query_as(
            "SELECT d.context_json, c.context_json FROM run_events d
             JOIN run_events c ON c.run_id = d.run_id AND c.stage = 'ingest' AND c.event_kind = 'run_completed'
             WHERE d.event_kind = 'entry_dedup_skipped' ORDER BY d.id DESC LIMIT 1",
        ).fetch_one(&db).await.unwrap();
        let totals: Value = serde_json::from_str(&totals).unwrap();
        assert_eq!(totals["entries_uid_dup"], pairs);
        assert_eq!(totals["entries_link_dup"], pairs);
        let full = json!({"uid_dup":same_uids,"link_dup":links}).to_string();
        if full.len() <= 4096 {
            assert_eq!(audit, full);
        } else {
            let mut expected = json!({"truncated":true, "original_len":full.len(), "preview":""});
            let end = full.floor_char_boundary((4096 - expected.to_string().len()) / 2);
            expected["preview"] = full[..end].into();
            assert_eq!(audit, expected.to_string());
        }
        assert!(audit.len() <= 4096 && !audit.contains(SECRET));
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM run_events WHERE event_kind='entry_dedup_skipped'),
                    (SELECT COUNT(*) FROM feed_entries)",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(counts, (round as i64 + 1, 1 + i64::from(fail)));
        if fail {
            let uids: Vec<String> = sqlx::query_scalar(
                "SELECT feed_entry_uid FROM feed_entries WHERE state='pending_fetch' ORDER BY id",
            )
            .fetch_all(&db)
            .await
            .unwrap();
            assert_eq!(uids, ["seed", "kept"]);
        }
        server.verify().await;
    }
}
