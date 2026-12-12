use super::{Mock, MockServer, ResponseTemplate, Site, json, method, path};
use wiremock::matchers::body_partial_json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ai_overrides_bound_each_run_and_reach_the_provider() {
    let server = MockServer::start().await;
    let uri = server.uri();
    let site = Site::new(&uri);
    let mut items = String::new();
    for id in 1..=2 {
        items.push_str(&format!(
            "<item><guid>{id}</guid><title>Article {id}</title><link>{uri}/{id}</link></item>"
        ));
        let html = include_str!("../../crates/extractor/tests/fixtures/simple_article.html")
            .replace("Research news systems", &format!("Topic {id}"));
        Mock::given(method("GET"))
            .and(path(format!("/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(html))
            .expect(1)
            .mount(&server)
            .await;
    }
    let feed = format!(
        "<rss version=\"2.0\"><channel><title>Local</title><link>{uri}</link><description>Test</description>{items}</channel></rss>"
    );
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed))
        .expect(1)
        .mount(&server)
        .await;
    let answer = json!({"keep_decision":true,"summary":"Summary","importance_score":88,"tags":[]});
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"model":"operator-model"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices":[{"message":{"content":answer.to_string()}}]
        })))
        .expect(2)
        .mount(&server)
        .await;
    let ingested = site.json("ingest", &["ingest"], 0, false);
    assert_eq!(ingested["summary"]["articles_persisted"], 2, "{ingested}");
    let args = [
        "-C",
        "ai",
        "ai-run",
        "--model",
        "operator-model",
        "--batch-size",
        "1",
        "--max-batches",
        "1",
    ];
    for expected in [1, 1, 0] {
        let receipt = site.json("ai-run", &args, 0, true);
        assert_eq!(receipt["summary"]["process_claimed"], expected, "{receipt}");
        assert_eq!(
            receipt["summary"]["process_succeeded"], expected,
            "{receipt}"
        );
    }
    server.verify().await;
}

#[test]
fn forced_local_publish_all_reports_the_new_render_version() {
    let site = Site::new("http://127.0.0.1:1");
    let base = ["publish-all", "--date", "2026-01-23", "--local-only"];
    let first = site.json("publish-all", &base, 0, false);
    let mut forced = base.to_vec();
    forced.push("--force");
    let next = site.json("publish-all", &forced, 0, false);
    let first = &first["summary"];
    let next = &next["summary"];
    assert_eq!(first["forced"], false);
    assert_eq!(next["forced"], true);
    assert!(next["render_version"].as_i64().unwrap() > first["render_version"].as_i64().unwrap());
    for receipt in [first, next] {
        assert_eq!(receipt["date"], "2026-01-23");
        assert!(receipt["commit_sha"].is_null());
        assert_eq!(receipt["categories"][0]["category"], "ai");
    }
}
