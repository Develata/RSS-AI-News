use super::{Site, assert_exit};
use serde_json::{Value, json};
use std::fs;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

async fn feed(server: &MockServer, count: usize) {
    let base = server.uri();
    let items = (1..=count).map(|id| format!(
        "<item><guid>item-{id}</guid><title>Title {id}</title><link>{base}/item-{id}</link><description>Summary {id}</description></item>"
    )).collect::<String>();
    let xml = format!(
        "<rss version=\"2.0\"><channel><title>Test</title><link>{base}</link><description>Test feed</description>{items}</channel></rss>"
    );
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(ResponseTemplate::new(200).set_body_string(xml))
        .mount(server)
        .await;
}

fn site(server: &MockServer) -> Site {
    let site = Site::new(&server.uri());
    let app = site.path().join("configs/app.toml");
    let toml = fs::read_to_string(&app)
        .unwrap()
        .replace("[ai]\nenabled = true", "[ai]\nenabled = false")
        .replace("max_retries = 3", "max_retries = 0");
    fs::write(app, toml).unwrap();
    site
}

fn check_receipt(site: &Site, args: &[&str], pretty: bool, expected: &Value, lines: &[&str]) {
    if pretty {
        let output = site.command().args(args).output().unwrap();
        assert_exit(&output, 0, args);
        let stdout = String::from_utf8(output.stdout).unwrap();
        for line in lines {
            assert!(stdout.contains(line), "{args:?} missing {line:?}\n{stdout}");
        }
        assert_eq!(
            stdout.contains("remaining work unknown"),
            expected["max_batches_reached"] == true
        );
    } else {
        let receipt = site.json(args[0], args, 0, false);
        let ingest = if args[0] == "run" {
            &receipt["summary"]["ingest"]
        } else {
            &receipt["summary"]
        };
        assert_eq!(&ingest["extract_work"], expected, "{receipt}");
    }
}

/// Both fixtures have a batch size and a batch limit of one. Each nonempty
/// claim therefore costs exactly one batch, even the claim of the final row.
fn observed(claimed: u32, deferred: u32) -> Value {
    json!({
        "status": "ran", "batch_size": 1, "max_batches": 1,
        "claimed": claimed, "batches_executed": claimed,
        "max_batches_reached": claimed == 1, "retries_deferred": deferred,
        "dedup_skipped": 0, "permanent_failed": 0
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_source_articles_enter_extraction_and_remain_available_for_a_later_report() {
    let server = MockServer::start().await;
    let site = site(&server);
    super::ingest_window::configure(&site, None);
    let base = server.uri();
    let old = format!("{base}/archive");
    let new = format!("{base}/today");
    let xml = format!("<rss version='2.0'><channel><title>Archive</title><link>{base}</link><description>News</description>
        <item><guid>archive</guid><title>Archive</title><link>{old}</link><pubDate>Sat, 01 Jan 2000 12:00:00 GMT</pubDate></item>
        <item><guid>today</guid><title>Today</title><link>{new}</link></item></channel></rss>");
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(ResponseTemplate::new(200).set_body_string(xml))
        .expect(1)
        .mount(&server)
        .await;
    for name in ["archive", "today"] {
        let html = include_str!("../../crates/extractor/tests/fixtures/simple_article.html")
            .replace("Research news systems", &format!("News about {name}"));
        Mock::given(method("GET"))
            .and(path(format!("/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(html))
            .expect(1)
            .mount(&server)
            .await;
    }

    let ingest = site.json("ingest", &["ingest"], 0, false);
    assert_eq!(ingest["summary"]["entries_inserted"], 2);
    assert_eq!(ingest["summary"]["extract_work"]["claimed"], 2);
    assert_eq!(ingest["summary"]["articles_persisted"], 2);
    assert_eq!(site.entry_states(), ["persisted", "persisted"]);

    let empty = site.json(
        "publish",
        &["-C", "ai", "publish", "--date", "2026-01-22"],
        0,
        false,
    );
    assert_eq!(empty["summary"]["items"], 0);
    assert!(empty["summary"]["local_path"].is_null());
    assert_eq!(empty["summary"]["stages"][1]["status"], "SnapshotEmpty");
    let app = site.path().join("configs/app.toml");
    let settings = fs::read_to_string(&app)
        .unwrap()
        .replace("include_unscored = false", "include_unscored = true");
    fs::write(&app, &settings).unwrap();

    let publish = |date| {
        let receipt = site.json(
            "publish",
            &["-C", "ai", "publish", "--date", date],
            0,
            false,
        );
        assert_eq!(receipt["summary"]["items"], 1, "{receipt}");
        fs::read_to_string(
            site.path()
                .join(receipt["summary"]["local_path"].as_str().unwrap()),
        )
        .unwrap()
    };
    let daily = publish("2026-01-23");
    assert!(daily.contains(&new) && !daily.contains(&old), "{daily}");

    assert!(settings.contains("candidate_window_hours = 48"));
    fs::write(
        app,
        settings.replace("candidate_window_hours = 48", "candidate_window_hours = 0"),
    )
    .unwrap();
    let archive = publish("2026-01-24");
    assert!(
        archive.contains(&old) && !archive.contains(&new),
        "{archive}"
    );
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extract_budget_reports_observed_work_for_ingest_and_run() {
    let server = MockServer::start().await;
    feed(&server, 2).await;
    for id in 1..=2 {
        let body = include_str!("../../crates/extractor/tests/fixtures/simple_article.html")
            .replace(
                "Research news systems",
                &format!("Distinct article number {id}"),
            );
        Mock::given(method("GET"))
            .and(path(format!("/item-{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .expect(2)
            .mount(&server)
            .await;
    }
    // Each output format gets the same fresh database and workload.
    for pretty in [false, true] {
        let site = site(&server);
        let ingest = ["ingest", "--batch-size", "1", "--max-batches", "1"];
        let run = ["run", "--ingest-batch-size", "1", "--max-batches", "1"];
        check_receipt(
            &site,
            &["ingest", "--skip-fetch"],
            pretty,
            &json!({"status":"skipped_by_request"}),
            &["Extract: skipped (--skip-fetch)"],
        );
        assert_eq!(site.entry_states(), ["pending_fetch", "pending_fetch"]);

        let processed = observed(1, 0);
        let feedback = [
            "Extract: claimed 1, batches 1, batch size 1, batch limit 1",
            "remaining work unknown",
        ];
        check_receipt(&site, &ingest, pretty, &processed, &feedback);
        assert_eq!(site.entry_states(), ["pending_fetch", "persisted"]);
        check_receipt(&site, &run, pretty, &processed, &feedback);
        assert_eq!(site.entry_states(), ["persisted", "persisted"]);
        check_receipt(
            &site,
            &run,
            pretty,
            &observed(0, 0),
            &["Extract: claimed 0, batches 0"],
        );
        assert_eq!(site.entry_states(), ["persisted", "persisted"]);
    }
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extract_reports_a_deferred_retry_without_claiming_it_again() {
    let server = MockServer::start().await;
    feed(&server, 1).await;
    Mock::given(method("GET"))
        .and(path("/item-1"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "600"))
        .expect(2)
        .mount(&server)
        .await;
    for pretty in [false, true] {
        let site = site(&server);
        let ingest = ["ingest", "--batch-size", "1", "--max-batches", "1"];
        check_receipt(
            &site,
            &ingest,
            pretty,
            &observed(1, 1),
            &[
                "Extract outcomes: retries deferred 1",
                "remaining work unknown",
            ],
        );
        assert_eq!(site.entry_states(), ["pending_fetch"]);
        check_receipt(
            &site,
            &ingest,
            pretty,
            &observed(0, 0),
            &[
                "Extract: claimed 0, batches 0",
                "Extract outcomes: retries deferred 0",
            ],
        );
        assert_eq!(site.entry_states(), ["pending_fetch"]);
    }
    server.verify().await;
}
