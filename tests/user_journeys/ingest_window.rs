use super::{Mock, MockServer, ResponseTemplate, Site, method, path};
use std::fs;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(super) fn configure(site: &Site, days: Option<u32>) {
    let app = site.path().join("configs/app.toml");
    let mut config = fs::read_to_string(&app)
        .unwrap()
        .lines()
        .filter(|line| !line.trim_start().starts_with("candidate_window_days ="))
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(days) = days {
        config = config.replace(
            "[publish]\n",
            &format!("[publish]\ncandidate_window_days = {days}\n"),
        );
    }
    fs::write(app, config).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn widening_discovery_recovers_history_without_losing_conditional_requests() {
    check_window(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker; postgres acceptance lane"]
async fn pg_widening_discovery_recovers_history_without_losing_conditional_requests() {
    let (_database, url) = super::postgres_site_database().await;
    check_window(Some(url)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_window_diagnostics_and_invalid_values_are_actionable() {
    let server = MockServer::start().await;
    let site = Site::new(&server.uri());
    let feed = r#"<rss version="2.0"><channel><title>History</title><link>https://example.test</link><description>News</description>
        <item><title>Archive</title><guid>old-entry-uid</guid><link>https://example.test/archive</link><pubDate>Sat, 01 Jan 2000 12:00:00 GMT</pubDate></item></channel></rss>"#;
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed))
        .expect(1)
        .mount(&server)
        .await;
    let args = [
        "--log-level",
        "debug",
        "--log-format",
        "json",
        "ingest",
        "--skip-fetch",
    ];
    let output = site
        .command()
        .env_remove("RUST_LOG")
        .env("OPENAI_API_KEY", "fixture-key")
        .args(args)
        .output()
        .unwrap();
    super::assert_exit(&output, 0, &args);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("Entries outside discovery window: 1"),
        "{stdout}"
    );
    let traces: Vec<_> = String::from_utf8(output.stderr)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["fields"]["message"] == "entry_out_of_window")
        .collect();
    assert_eq!(traces.len(), 1);
    assert!(traces[0]["fields"]["source_id"].as_i64().is_some());
    assert!(
        traces[0]["fields"]["published_at"]
            .as_str()
            .unwrap()
            .starts_with("2000-01-01")
    );
    assert!(!traces[0].to_string().contains("old-entry-uid"));
    assert!(site.entry_states().is_empty());

    let app = site.path().join("configs/app.toml");
    let original = fs::read_to_string(&app).unwrap();
    for invalid in ["-1", "4294967296", "\"7\""] {
        fs::write(
            &app,
            original.replace(
                "candidate_window_days = 7",
                &format!("candidate_window_days = {invalid}"),
            ),
        )
        .unwrap();
        let receipt = site.json(
            "ingest",
            &["--db-path", "data/invalid.db", "ingest", "--skip-fetch"],
            78,
            true,
        );
        assert!(
            receipt["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("candidate_window_days"),
            "{receipt}"
        );
        assert!(!site.path().join("data/invalid.db").exists());
    }
    server.verify().await;
}

async fn check_window(database: Option<String>) {
    let server = MockServer::start().await;
    let mut site = Site::new(&server.uri());
    if let Some(url) = database {
        site.use_postgres(url);
    }
    let feed = r#"<rss version="2.0"><channel><title>Fixture</title><link>https://example.test/</link><description>News</description>
      <item><guid isPermaLink="false">archive</guid><link>https://example.test/archive</link><pubDate>Sat, 01 Jan 2000 12:00:00 GMT</pubDate><title>Archive</title></item>
      <item><guid isPermaLink="false">unknown</guid><link>https://example.test/unknown</link><title>Undated</title></item></channel></rss>"#;
    let modified = "Mon, 02 Jan 2006 15:04:05 GMT";
    let reject_next = Arc::new(AtomicBool::new(false));
    let reject = Arc::clone(&reject_next);
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(move |req: &wiremock::Request| {
            if reject.swap(false, Ordering::SeqCst)
                || req.headers.contains_key("if-none-match")
                || req.headers.contains_key("if-modified-since")
            {
                ResponseTemplate::new(304)
            } else {
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"feed-v1\"")
                    .insert_header("last-modified", modified)
                    .set_body_raw(feed, "application/rss+xml")
            }
        })
        .mount(&server)
        .await;
    let ingest = || site.json("ingest", &["ingest", "--skip-fetch"], 0, true)["summary"].clone();
    // Start from the unmodified shipped discovery settings.
    let first = ingest();
    assert_eq!(first["entries_discovered"], 2, "{first}");
    assert_eq!(first["entries_out_of_window"], 1, "{first}");
    assert_eq!(first["entries_inserted"], 1);
    assert_eq!(site.entry_states(), ["pending_fetch"]);
    assert_eq!(ingest()["sources_not_modified"], 1);
    // Both policies exclude the archive; widening alone need not fetch bytes.
    configure(&site, Some(14));
    assert_eq!(ingest()["sources_not_modified"], 1);
    configure(&site, Some(0));
    reject_next.store(true, Ordering::SeqCst);
    let refused = ingest();
    assert_eq!(refused["sources_failed"], 1, "{refused}");
    assert_eq!(refused["sources_storage_failed"], 0);
    assert_eq!(refused["sources_not_modified"], 0);
    assert_eq!(site.entry_states(), ["pending_fetch"]);
    let widened = ingest();
    assert_eq!(widened["sources_succeeded"], 1, "{widened}");
    assert_eq!(widened["entries_inserted"], 1);
    assert_eq!(widened["entries_out_of_window"], 0);
    assert_eq!(site.entry_states(), ["pending_fetch", "pending_fetch"]);
    assert_eq!(ingest()["sources_not_modified"], 1);
    configure(&site, Some(1));
    assert_eq!(ingest()["sources_not_modified"], 1);
    assert_eq!(site.entry_states(), ["pending_fetch", "pending_fetch"]);
    let requests = server.received_requests().await.unwrap();
    let conditional_requests = [false, true, true, false, false, true, true];
    assert_eq!(requests.len(), conditional_requests.len());
    for (request, conditional) in requests.iter().zip(conditional_requests) {
        assert_eq!(
            request
                .headers
                .get("if-none-match")
                .map(|h| h.to_str().unwrap()),
            conditional.then_some("\"feed-v1\"")
        );
        assert_eq!(
            request
                .headers
                .get("if-modified-since")
                .map(|h| h.to_str().unwrap()),
            conditional.then_some(modified)
        );
    }
}
