use std::{net::SocketAddr, process::Stdio, time::Duration};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, ChildStderr, Command},
};

use super::Site;

async fn get(address: SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

struct MonitoredCommand {
    child: Child,
    stderr: BufReader<ChildStderr>,
    address: SocketAddr,
}

impl MonitoredCommand {
    async fn start(site: &Site, args: &[&str]) -> Self {
        let mut child = Command::from(site.command())
            .env_remove("RUST_LOG")
            .env("OPENAI_API_KEY", "fixture-key")
            .args([
                "--metrics-bind",
                "127.0.0.1:0",
                "--log-format",
                "json",
                "-o",
                "json",
            ])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let address: SocketAddr = loop {
            let mut line = String::new();
            assert_ne!(
                stderr.read_line(&mut line).await.unwrap(),
                0,
                "no listener event"
            );
            if let Ok(event) = serde_json::from_str::<Value>(&line)
                && event["fields"]["message"] == "prometheus /metrics endpoint listening"
            {
                break event["fields"]["addr"].as_str().unwrap().parse().unwrap();
            }
        };
        assert!(address.ip().is_loopback());
        assert_ne!(
            address.port(),
            0,
            "report the port actually bound by the OS"
        );
        Self {
            child,
            stderr,
            address,
        }
    }

    async fn finish(mut self) -> Value {
        let mut tail = String::new();
        let (output, _) = tokio::try_join!(
            self.child.wait_with_output(),
            self.stderr.read_to_string(&mut tail)
        )
        .unwrap();
        assert!(output.status.success(), "{tail}");
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["status"], "success");
        receipt
    }
}

async fn accept_request(listener: &TcpListener) -> (String, TcpStream) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut socket = BufReader::new(socket);
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(socket.read_line(&mut request).await.unwrap(), 0);
    }
    let line = request.lines().next().unwrap();
    let path = line
        .strip_prefix("GET ")
        .unwrap()
        .strip_suffix(" HTTP/1.1")
        .unwrap();
    (path.to_string(), socket.into_inner())
}

async fn reply(mut socket: TcpStream, status: &str, headers: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\n{headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
}

fn rss(base: &str, count: u32) -> String {
    let items: String = (1..=count).map(|i| format!(
        "<item><title>Item {i}</title><link>{base}/item-{i}</link><guid>entry-{i}</guid></item>"
    )).collect();
    format!(
        "<rss version=\"2.0\"><channel><title>Test</title><link>{base}</link><description>Test</description>{items}</channel></rss>"
    )
}

#[tokio::test]
async fn metrics_bind_reports_ephemeral_listener_and_serves_until_ingest_exits() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let feed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = Site::new(&format!("http://{}", feed.local_addr().unwrap()));
        let command = MonitoredCommand::start(&site, &["ingest", "--skip-fetch"]).await;
        let (path, socket) = accept_request(&feed).await;
        assert_eq!(path, "/feed");
        let metrics = get(command.address, "/metrics").await;
        assert!(metrics.starts_with("HTTP/1.1 200 OK\r\n"), "{metrics}");
        assert!(
            metrics
                .lines()
                .any(|line| line == "Content-Type: text/plain; version=0.0.4; charset=utf-8"),
            "{metrics}"
        );
        let missing = get(command.address, "/missing").await;
        assert!(
            missing.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "{missing}"
        );
        assert_eq!(missing.split_once("\r\n\r\n").unwrap().1, "Not Found\n");

        reply(
            socket,
            "200 OK",
            "Content-Type: application/rss+xml",
            &rss(&site.provider_url, 1),
        )
        .await;
        let receipt = command.finish().await;
        assert_eq!(receipt["command"], "ingest");
        assert_eq!(receipt["status"], "success");
        assert_eq!(receipt["summary"]["sources_succeeded"], 1);
        assert_eq!(receipt["summary"]["entries_inserted"], 1);
    })
    .await
    .expect("timed out waiting for CLI, local feed or metrics endpoint");
}

fn assert_counter(response: &str, series: &str, value: u32) {
    let samples: Vec<_> = response
        .lines()
        .filter_map(|line| {
            let (key, sample) = line.split_once(' ')?;
            (key == series).then(|| sample.parse::<f64>().unwrap())
        })
        .collect();
    assert_eq!(
        samples,
        [f64::from(value)],
        "missing/incorrect {series}:\n{response}"
    );
}

// Keep the provider connection open while the operator scrapes the live CLI.
async fn ai_request(listener: &TcpListener) -> (Value, TcpStream) {
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    assert_eq!(line.trim_end(), "POST /v1/chat/completions HTTP/1.1");
    let mut length = None;
    loop {
        line.clear();
        assert!(socket.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.unwrap()];
    socket.read_exact(&mut body).await.unwrap();
    (serde_json::from_slice(&body).unwrap(), socket.into_inner())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ai_fallback_metrics_match_the_provider_calls_and_final_article() {
    tokio::time::timeout(Duration::from_secs(30), async {
        use super::{Mock, MockServer, ResponseTemplate, method, path};
        let feeds = MockServer::start().await;
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut site = Site::new(&feeds.uri());
        site.provider_url = format!("http://{}", provider.local_addr().unwrap());
        let config = site.path().join("configs/app.toml");
        let old = std::fs::read_to_string(&config).unwrap();
        std::fs::write(config, old.replace("fallback_models = []", "fallback_models = [\"standby\"]")).unwrap();
        Mock::given(method("GET")).and(path("/feed")).respond_with(ResponseTemplate::new(200)
            .set_body_string(rss(&feeds.uri(), 1))).expect(2).mount(&feeds).await;
        Mock::given(method("GET")).and(path("/item-1")).respond_with(ResponseTemplate::new(200)
            .set_body_string(include_str!("../../crates/extractor/tests/fixtures/simple_article.html"))).expect(1).mount(&feeds).await;
        site.json("ingest", &["ingest"], 0, true);
        let job = MonitoredCommand::start(&site, &["run", "--ai-batch-size", "1", "--publish-date", "2026-01-23"]).await;
        let (primary, socket) = ai_request(&provider).await;
        assert_eq!(primary["model"], "gpt-4o-mini");
        reply(socket, "503 Service Unavailable", "Content-Type: application/json", "{}").await;
        let (fallback, socket) = ai_request(&provider).await;
        assert_eq!(fallback["model"], "standby");
        let observed = get(job.address, "/metrics").await;
        assert_counter(&observed, r#"rss_ai_call_total{model="gpt-4o-mini",status="error"}"#, 1);
        assert_counter(&observed, r#"rss_ai_call_duration_seconds_count{model="gpt-4o-mini"}"#, 1);
        assert_counter(&observed, r#"rss_lease_reclaimed_total{table="article_ai_results"}"#, 0);
        assert!(!observed.contains("fixture-key"));
        let answer = serde_json::json!({"keep_decision":true,"summary":"Recovered via standby","tags":["fixture"],"importance_score":88});
        let body = serde_json::json!({"choices":[{"message":{"content":answer.to_string()}}]}).to_string();
        reply(socket, "200 OK", "Content-Type: application/json", &body).await;
        let receipt = job.finish().await;
        assert_eq!(receipt["summary"]["ai_run"]["process_succeeded"], 1, "{receipt}");
        let report = site.path().join(super::run_publication(&receipt, "ai")["local_path"].as_str().unwrap());
        assert!(std::fs::read_to_string(report).unwrap().contains("Recovered via standby"));
        feeds.verify().await;
    }).await.expect("timed out waiting for the provider or CLI");
}

#[tokio::test]
async fn occupied_metrics_address_reports_the_address_and_preserves_migration() {
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = occupied.local_addr().unwrap().to_string();
    let site = Site::new("http://127.0.0.1:1");
    let output = tokio::time::timeout(
        Duration::from_secs(20),
        Command::from(site.command())
            .args(["--metrics-bind", &address, "-o", "json", "migrate", "run"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("migration should finish even if the metrics address is busy")
    .unwrap();
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{diagnostic}");
    assert!(
        diagnostic.contains("--metrics-bind") && diagnostic.contains(&address),
        "{diagnostic}"
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["command"], "migrate");
    assert_eq!(receipt["status"], "success");
    assert!(
        !receipt["summary"]["applied_versions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let check = site.json("migrate", &["migrate", "check"], 0, false);
    assert_eq!(
        check["summary"]["applied_versions"],
        receipt["summary"]["applied_versions"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingest_and_run_report_live_feed_and_extract_progress() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = Site::new(&format!("http://{}", listener.local_addr().unwrap()));
        let app = site.path().join("configs/app.toml");
        let config = std::fs::read_to_string(&app)
            .unwrap()
            .replace("[ai]\nenabled = true", "[ai]\nenabled = false")
            .replace("concurrent_fetches = 5", "concurrent_fetches = 1")
            .replace("max_retries = 3", "max_retries = 0");
        std::fs::write(app, config).unwrap();
        super::ingest_window::configure(&site, Some(7));

        let source = "rss_feed_fetch_total{category=\"ai\",status=\"succeeded\"}";
        let discovered = "rss_entry_discovered_total{category=\"ai\"}";
        let inserted = "rss_entry_inserted_total{category=\"ai\"}";
        let outside = "rss_entry_out_of_window_total{category=\"ai\"}";
        let duplicates = "rss_entry_dedup_total{category=\"ai\",layer=\"uid\"}";
        let claimed = "rss_extract_claimed_total";
        let persisted = "rss_extract_entries_total{outcome=\"persisted\"}";
        let deferred = "rss_extract_entries_total{outcome=\"retryable_failed\"}";

        // The second command shares the DB but has a fresh process registry.
        // Its feed replays all existing entries and adds exactly one new one.
        for (command_name, batch_option, feed_count, new_entries) in [
            ("ingest", "--batch-size", 3, 3),
            ("run", "--ingest-batch-size", 4, 1),
        ] {
            let command = MonitoredCommand::start(&site, &[command_name, batch_option, "1"]).await;
            let (path, feed) = accept_request(&listener).await;
            assert_eq!(path, "/feed");
            let zero = get(command.address, "/metrics").await;
            for series in [source, discovered, inserted, outside] {
                assert_counter(&zero, series, 0);
            }
            reply(
                feed,
                "200 OK",
                "Content-Type: application/rss+xml",
                &rss(&site.provider_url, feed_count).replace("</channel>",
                    "<item><title>Archive</title><guid>archive</guid><link>https://example.test/archive</link><pubDate>Sat, 01 Jan 2000 12:00:00 GMT</pubDate></item></channel>"),
            )
            .await;

            // Serial one-item batches ensure the previous result has been
            // recorded by the time the next HTTP request reaches the fixture.
            let mut successful_replies = 0;
            let mut rate_limited_replies = 0;
            for attempt in 1..=new_entries {
                let (path, item) = accept_request(&listener).await;
                assert!(path.starts_with("/item-"), "{path}");
                let metrics = get(command.address, "/metrics").await;
                assert_counter(&metrics, source, 1);
                assert_counter(&metrics, discovered, feed_count + 1);
                assert_counter(&metrics, outside, 1);
                assert_counter(&metrics, inserted, new_entries);
                assert_counter(&metrics, duplicates, feed_count - new_entries);
                assert_counter(&metrics, claimed, attempt);
                assert_counter(&metrics, persisted, successful_replies);
                assert_counter(&metrics, deferred, rate_limited_replies);
                if attempt == 2 {
                    rate_limited_replies += 1;
                    reply(item, "429 Too Many Requests", "Retry-After: 600", "").await;
                } else {
                    successful_replies += 1;
                    let html =
                        include_str!("../../crates/extractor/tests/fixtures/simple_article.html")
                            .replace("Research news systems", &format!("Story for {path}"));
                    reply(item, "200 OK", "Content-Type: text/html", &html).await;
                }
            }
            let receipt = command.finish().await;
            assert_eq!(receipt["command"], command_name);
            let summary = if command_name == "run" {
                &receipt["summary"]["ingest"]
            } else {
                &receipt["summary"]
            };
            assert_eq!(summary["entries_discovered"], feed_count + 1);
            assert_eq!(summary["entries_out_of_window"], 1);
            assert_eq!(summary["entries_inserted"], new_entries);
            assert_eq!(summary["articles_persisted"], successful_replies);
            assert_eq!(summary["extract_work"]["claimed"], new_entries);
            assert_eq!(
                summary["extract_work"]["retries_deferred"],
                rate_limited_replies
            );
            let states = site.entry_states();
            assert_eq!(
                states
                    .iter()
                    .filter(|s| s.as_str() == "pending_fetch")
                    .count(),
                1
            );
            assert_eq!(
                states.iter().filter(|s| s.as_str() == "persisted").count(),
                (feed_count - 1) as usize
            );
            assert_eq!(states.len(), feed_count as usize);
        }
    })
    .await
    .expect("timed out waiting for the monitored workflow");
}
