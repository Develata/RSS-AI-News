use rss_ai_news_domain::dto::publish::RenderedReport;
use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_publish::{GitHubTarget, GitHubTargetConfig, PublishError, PublishTarget};
use serde_json::json;
use time::OffsetDateTime;
use wiremock::matchers::{any, body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CONTENT_BASE64: &str = "IyBoZWxsbwo=";
const GITHUB_PATH: &str = "/repos/owner/repo/contents/reports/tech/2026-04-29.md";

#[tokio::test]
async fn provider_error_does_not_expose_configured_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401).set_body_raw(
            r#"{"message":"bad credential: \u0072eview-private-token"}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    let target = GitHubTarget::with_base_uri(
        GitHubTargetConfig {
            token: "review-private-token".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            branch: "main".into(),
            path_prefix: "reports".into(),
            commit_message_prefix: "publish".into(),
        },
        &server.uri(),
    )
    .unwrap();
    let error = target
        .publish(&sample_report())
        .await
        .expect_err("401 fails");
    assert!(!format!("{error:?} {error}").contains("review-private-token"));
    // R1-P-B6: server text is summarized, so the escaped token never appears.
    assert!(error.display_user().contains("GET contents"));
}

#[tokio::test]
async fn create_new_file_returns_commit_sha() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(GITHUB_PATH))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(GITHUB_PATH))
        .and(body_json(json!({
            "message": "auto: publish tech/2026-04-29.md",
            "content": CONTENT_BASE64,
            "branch": "main"
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "content": { "sha": "file-sha" },
            "commit": { "sha": "deadbeef" }
        })))
        .mount(&server)
        .await;
    let target = target(&server);

    let artifact = target.publish(&sample_report()).await.unwrap();

    assert_eq!(artifact.commit_sha.as_deref(), Some("deadbeef"));
    assert_eq!(
        artifact.remote_target.as_deref(),
        Some("github://owner/repo/main/reports/tech/2026-04-29.md")
    );
    assert!(artifact.local_path.is_none());
}

#[tokio::test]
async fn update_existing_file_sends_existing_sha() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(GITHUB_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sha": "old-file-sha"})))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(GITHUB_PATH))
        .and(body_json(json!({
            "message": "auto: publish tech/2026-04-29.md",
            "content": CONTENT_BASE64,
            "branch": "main",
            "sha": "old-file-sha"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "content": { "sha": "new-file-sha" },
            "commit": { "sha": "cafebabe" }
        })))
        .mount(&server)
        .await;
    let target = target(&server);

    let artifact = target.publish(&sample_report()).await.unwrap();

    assert_eq!(artifact.commit_sha.as_deref(), Some("cafebabe"));
}

#[tokio::test]
async fn publish_many_creates_one_commit_for_multiple_reports() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": { "sha": "head-sha" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/commits/head-sha"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tree": { "sha": "base-tree-sha" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/git/trees"))
        .and(body_json(json!({
            "base_tree": "base-tree-sha",
            "tree": [
                {
                    "path": "reports/tech/2026-04-29.md",
                    "mode": "100644",
                    "type": "blob",
                    "content": "# hello\n"
                },
                {
                    "path": "reports/ai/2026-04-29.md",
                    "mode": "100644",
                    "type": "blob",
                    "content": "# ai\n"
                }
            ]
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "sha": "new-tree-sha"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/git/commits"))
        .and(body_json(json!({
            "message": "auto: publish 2 reports",
            "tree": "new-tree-sha",
            "parents": ["head-sha"]
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "sha": "batch-commit-sha"
        })))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/owner/repo/git/refs/heads/main"))
        .and(body_json(json!({
            "sha": "batch-commit-sha",
            "force": false
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": { "sha": "batch-commit-sha" }
        })))
        .mount(&server)
        .await;
    let target = target(&server);

    let batch = target
        .publish_many(&[sample_report(), second_report()])
        .await
        .unwrap();

    assert_eq!(batch.commit_sha.as_deref(), Some("batch-commit-sha"));
    assert_eq!(batch.artifacts.len(), 2);
    assert!(
        batch
            .artifacts
            .iter()
            .all(|artifact| artifact.commit_sha.as_deref() == Some("batch-commit-sha"))
    );
    assert_eq!(
        batch.artifacts[1].remote_target.as_deref(),
        Some("github://owner/repo/main/reports/ai/2026-04-29.md")
    );
}

#[tokio::test]
async fn publish_many_retries_once_after_non_fast_forward_then_succeeds() {
    let server = MockServer::start().await;
    // GET ref / GET commit / POST tree / POST commit 在两次尝试里都正常返回。
    // GitHub 在 lost-update 时只有 PATCH refs 会以 422 失败；前面四步对每次
    // 重试都重新调用，因此响应需要支持多次匹配（wiremock 默认即可）。
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": { "sha": "head-sha" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/commits/head-sha"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tree": { "sha": "base-tree-sha" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/git/trees"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "sha": "new-tree-sha"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/git/commits"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "sha": "batch-commit-sha"
        })))
        .mount(&server)
        .await;
    // wiremock 按 mount 顺序逆序匹配；先 mount 200 fallback，再 mount up_to_1
    // 的 422，使第一次 PATCH 命中 422，第二次回落到 200。
    Mock::given(method("PATCH"))
        .and(path("/repos/owner/repo/git/refs/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": { "sha": "batch-commit-sha" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/owner/repo/git/refs/heads/main"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({
            "message": "Update is not a fast forward"
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let target = target(&server);

    let batch = target
        .publish_many(&[sample_report(), second_report()])
        .await
        .unwrap();

    assert_eq!(batch.commit_sha.as_deref(), Some("batch-commit-sha"));
    assert_eq!(batch.artifacts.len(), 2);
}

#[tokio::test]
async fn publish_many_surfaces_422_after_max_retries() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": { "sha": "head-sha" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/commits/head-sha"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tree": { "sha": "base-tree-sha" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/git/trees"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "sha": "new-tree-sha"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/owner/repo/git/commits"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "sha": "batch-commit-sha"
        })))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/owner/repo/git/refs/heads/main"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({
            "message": "Update is not a fast forward"
        })))
        .mount(&server)
        .await;
    let target = target(&server);

    let error = target
        .publish_many(&[sample_report(), second_report()])
        .await
        .unwrap_err();

    assert!(matches!(
        &error,
        PublishError::GitHubApiError { status: 422, message, .. }
            if message.contains("not a fast-forward")
    ));
    // 422 lost-update 在 PublishError::is_retryable 中不属于 retryable
    // (只有 409 / 5xx / rate-limit 才是)，因此一旦透传到上层，会触发
    // publish_record 的 fail-fast / lease 路径，而不是无限重试。
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn auth_failure_maps_to_github_auth_failed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(GITHUB_PATH))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "message": "Bad credentials"
        })))
        .mount(&server)
        .await;
    let target = target(&server);

    let error = target.publish(&sample_report()).await.unwrap_err();

    assert!(matches!(
        error,
        PublishError::GitHubAuthFailed { message, context }
            if message == "bad credentials"
                && context.operation == Some("GET contents")
                && context.http_status == Some(401)
    ));
}

#[tokio::test]
async fn rate_limit_maps_to_github_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(GITHUB_PATH))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("X-RateLimit-Reset", "1800")
                .set_body_json(json!({ "message": "rate limited" })),
        )
        .mount(&server)
        .await;
    let target = target(&server);

    let error = target.publish(&sample_report()).await.unwrap_err();

    assert!(matches!(
        error,
        PublishError::GitHubRateLimit { reset_at, .. }
            if reset_at == OffsetDateTime::from_unix_timestamp(1_800).unwrap()
    ));
}

/// GitHub answers an exhausted primary quota with 403 and
/// `x-ratelimit-remaining: 0`; that is a retryable rate limit, not bad auth.
#[tokio::test]
async fn forbidden_with_exhausted_quota_maps_to_retryable_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(GITHUB_PATH))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", "1800")
                .set_body_json(json!({ "message": "Forbidden" })),
        )
        .mount(&server)
        .await;
    let target = target(&server);

    let error = target.publish(&sample_report()).await.unwrap_err();

    assert!(matches!(
        error,
        PublishError::GitHubRateLimit { reset_at, .. }
            if reset_at == OffsetDateTime::from_unix_timestamp(1_800).unwrap()
    ));
    assert!(error.is_retryable());
}

/// Secondary rate limits may carry only `retry-after`.
#[tokio::test]
async fn forbidden_with_retry_after_maps_to_retryable_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(GITHUB_PATH))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("retry-after", "120")
                .set_body_json(json!({ "message": "Forbidden" })),
        )
        .mount(&server)
        .await;
    let target = target(&server);
    let before = OffsetDateTime::now_utc();

    let error = target.publish(&sample_report()).await.unwrap_err();

    match &error {
        PublishError::GitHubRateLimit { reset_at, .. } => {
            assert!(*reset_at >= before + time::Duration::seconds(120));
        }
        other => panic!("expected rate limit, got {other:?}"),
    }
    assert!(error.is_retryable());
}

/// A plain permission refusal stays a permanent auth failure.
#[tokio::test]
async fn forbidden_without_rate_limit_signals_maps_to_auth_failed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(GITHUB_PATH))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "4999")
                .set_body_json(json!({ "message": "Resource not accessible by integration" })),
        )
        .mount(&server)
        .await;
    let target = target(&server);

    let error = target.publish(&sample_report()).await.unwrap_err();

    assert!(matches!(
        &error,
        PublishError::GitHubAuthFailed { message, context }
            if message == "resource not accessible by token"
                && context.http_status == Some(403)
    ));
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn server_error_maps_to_retryable_api_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(GITHUB_PATH))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "message": "server unavailable"
        })))
        .mount(&server)
        .await;
    let target = target(&server);

    let error = target.publish(&sample_report()).await.unwrap_err();

    assert!(matches!(
        error,
        PublishError::GitHubApiError { status: 500, .. }
    ));
    assert!(error.is_retryable());
}

#[tokio::test]
async fn rejects_invalid_relative_path_without_http_request() {
    let server = MockServer::start().await;
    let _guard = Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let target = target(&server);
    let mut report = sample_report();
    report.relative_path = "tech/../escape.md".to_string();

    let error = target.publish(&report).await.unwrap_err();

    assert!(matches!(
        error,
        PublishError::InvalidPath(path) if path == "tech/../escape.md"
    ));
}

fn target(server: &MockServer) -> GitHubTarget {
    GitHubTarget::with_base_uri(
        GitHubTargetConfig {
            token: rss_ai_news_domain::SecretString::from("token"),
            owner: "owner".to_string(),
            repo: "repo".to_string(),
            branch: "main".to_string(),
            path_prefix: "reports".to_string(),
            commit_message_prefix: "auto: publish".to_string(),
        },
        &server.uri(),
    )
    .unwrap()
}

fn sample_report() -> RenderedReport {
    RenderedReport {
        publish_record_id: 1,
        category_key: "tech".to_string(),
        report_date: "2026-04-29".to_string(),
        markdown_content: "# hello\n".to_string(),
        relative_path: "tech/2026-04-29.md".to_string(),
    }
}

fn second_report() -> RenderedReport {
    RenderedReport {
        publish_record_id: 2,
        category_key: "ai".to_string(),
        report_date: "2026-04-29".to_string(),
        markdown_content: "# ai\n".to_string(),
        relative_path: "ai/2026-04-29.md".to_string(),
    }
}

#[tokio::test]
async fn oversized_github_success_body_is_permanent() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(GITHUB_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_string(" ".repeat(16 * 1024 * 1024 + 1)))
        .mount(&server)
        .await;
    let error = match target(&server).publish(&sample_report()).await {
        Err(error) => error,
        Ok(_) => panic!("oversized response must be rejected"),
    };
    assert_eq!(error.error_kind(), "response_too_large");
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn github_error_diagnostics_are_bounded() {
    for structured in [false, true] {
        let server = MockServer::start().await;
        let message = "中文🦀".repeat(200_000);
        let body = if structured {
            json!({"message":message}).to_string()
        } else {
            message
        };
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401).set_body_string(body))
            .mount(&server)
            .await;
        let error = target(&server).publish(&sample_report()).await.unwrap_err();
        // R1-P-B6: the reason is a fixed-vocabulary summary, never the text.
        let shown = error.display_user();
        assert!(shown.len() <= 512, "{}", shown.len());
        assert!(
            shown.contains("unrecognized GitHub message omitted"),
            "{shown}"
        );
        assert!(!shown.contains("中文"));
        if !structured {
            assert!(shown.contains("unreadable error body"), "{shown}");
        }
    }
}

#[tokio::test]
async fn unusual_error_json_does_not_retain_escaped_credentials() {
    for body in [
        r#"{"message":{"detail":"\u0074oken"}}"#,
        r#"{"\u0074oken":"unexpected error shape"}"#,
        r#"["\u0074oken"]"#,
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
        let error = target(&server).publish(&sample_report()).await.unwrap_err();
        assert!(matches!(
            error,
            PublishError::GitHubApiError { status: 500, .. }
        ));
        assert!(error.is_retryable());
        for diagnostic in [
            format!("{error:?}"),
            error.to_string(),
            error.display_user(),
        ] {
            assert!(!diagnostic.contains("oken"), "credential retained");
        }
    }
}

#[tokio::test]
async fn unreadable_error_body_does_not_retain_escaped_credentials() {
    let nested = format!("{}\"\\u0074oken\"{}", "[".repeat(140), "]".repeat(140));
    for body in [nested.as_str(), r#"{"message":"\u0074oken""#] {
        for status in [401, 503] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
                .mount(&server)
                .await;
            let error = target(&server).publish(&sample_report()).await.unwrap_err();
            assert_eq!(error.is_retryable(), status == 503);
            for diagnostic in [
                format!("{error:?}"),
                error.to_string(),
                error.display_user(),
            ] {
                assert!(!diagnostic.contains("oken"), "credential retained");
            }
        }
    }
}
/// R6: the candidate lookup reads HEAD once, then the blob at the recorded
/// path at that commit (never re-joined with the prefix): a candidate there
/// is found with its own receipt; another blob or no file is "absent"; a
/// failed read is an error, never "absent".
#[tokio::test]
async fn find_remote_blobs_reads_one_head_then_the_recorded_path() {
    use wiremock::matchers::query_param;
    let candidates = vec!["blob-a".to_string(), "blob-b".to_string()];
    let lookup = |server: &MockServer| {
        let target = target(server);
        let candidates = candidates.clone();
        async move {
            target
                .find_remote_blobs("old-prefix/tech/2026-04-29.md", &candidates)
                .await
        }
    };
    async fn mount_head(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/git/ref/heads/main"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"object": {"sha": "head-1"}})),
            )
            .expect(1)
            .mount(server)
            .await;
    }
    let contents = "/repos/owner/repo/contents/old-prefix/tech/2026-04-29.md";

    // A candidate (not the last one) is there.
    let server = MockServer::start().await;
    mount_head(&server).await;
    Mock::given(method("GET"))
        .and(path(contents))
        .and(query_param("ref", "head-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sha": "blob-a"})))
        .expect(1)
        .mount(&server)
        .await;
    let (artifact, blob) = lookup(&server).await.unwrap().expect("found");
    assert_eq!(blob, "blob-a");
    assert_eq!(artifact.commit_sha.as_deref(), Some("head-1"));
    assert_eq!(
        artifact.remote_target.as_deref(),
        Some("github://owner/repo/main/old-prefix/tech/2026-04-29.md")
    );
    server.verify().await;

    // Another blob at the path, or no file: absent.
    for response in [
        ResponseTemplate::new(200).set_body_json(json!({"sha": "blob-c"})),
        ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})),
    ] {
        let server = MockServer::start().await;
        mount_head(&server).await;
        Mock::given(method("GET"))
            .and(path(contents))
            .and(query_param("ref", "head-1"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        assert!(lookup(&server).await.unwrap().is_none());
        server.verify().await;
    }

    // A failed read decides nothing.
    let server = MockServer::start().await;
    mount_head(&server).await;
    Mock::given(method("GET"))
        .and(path(contents))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({"message": "unavailable"})))
        .mount(&server)
        .await;
    assert!(matches!(
        lookup(&server).await,
        Err(PublishError::GitHubApiError { status: 503, .. })
    ));
}

/// R8 P6: the audit's inspection of a path walks the git trees from the
/// pinned commit one component at a time and reports the entry by its
/// mode — a regular file (100644 / 100755) with its blob, a symlink, a
/// submodule or a directory — or nothing; a component that is not a
/// directory means nothing is there. A truncated listing without the entry
/// is an error, never "absent". The report path is the prefix joined.
#[tokio::test]
async fn inspect_remote_path_walks_the_trees_to_the_entry_mode() {
    use rss_ai_news_publish::RemoteEntry;
    let final_path = target(&MockServer::start().await)
        .remote_path("tech/2026-04-29.md")
        .unwrap();
    assert_eq!(final_path, "reports/tech/2026-04-29.md");
    async fn mount_tree(
        server: &MockServer,
        sha: &str,
        entries: serde_json::Value,
        truncated: bool,
    ) {
        Mock::given(method("GET"))
            .and(path(format!("/repos/owner/repo/git/trees/{sha}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"sha": sha, "tree": entries, "truncated": truncated})),
            )
            .mount(server)
            .await;
    }
    async fn server_with(leaf: serde_json::Value, truncated: bool) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/git/commits/c1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tree": {"sha": "t0"}})))
            .expect(1)
            .mount(&server)
            .await;
        mount_tree(
            &server,
            "t0",
            json!([{"path": "reports", "mode": "040000", "type": "tree", "sha": "t1"}]),
            false,
        )
        .await;
        mount_tree(
            &server,
            "t1",
            json!([
                {"path": "tech.md", "mode": "100644", "type": "blob", "sha": "x"},
                {"path": "tech", "mode": "040000", "type": "tree", "sha": "t2"}
            ]),
            false,
        )
        .await;
        mount_tree(&server, "t2", leaf, truncated).await;
        server
    }
    let leaf =
        |mode: &str| json!([{"path": "2026-04-29.md", "mode": mode, "type": "blob", "sha": "b1"}]);
    for (entries, truncated, expected) in [
        (
            leaf("100644"),
            false,
            RemoteEntry::File {
                blob_sha: "b1".to_string(),
            },
        ),
        (
            leaf("100755"),
            false,
            RemoteEntry::File {
                blob_sha: "b1".to_string(),
            },
        ),
        (
            leaf("120000"),
            false,
            RemoteEntry::NotAFile {
                kind: "symlink".to_string(),
            },
        ),
        (
            leaf("160000"),
            false,
            RemoteEntry::NotAFile {
                kind: "submodule".to_string(),
            },
        ),
        (
            leaf("040000"),
            false,
            RemoteEntry::NotAFile {
                kind: "directory".to_string(),
            },
        ),
        (
            json!([{"path": "other.md", "mode": "100644", "type": "blob", "sha": "b2"}]),
            false,
            RemoteEntry::Absent,
        ),
    ] {
        let server = server_with(entries, truncated).await;
        let state = target(&server)
            .inspect_remote_path(&final_path, "c1")
            .await
            .unwrap();
        assert_eq!(state.commit, "c1");
        assert_eq!(state.entry, expected);
        assert_eq!(
            state.file_blob(),
            match &expected {
                RemoteEntry::File { blob_sha } => Some(blob_sha.as_str()),
                _ => None,
            }
        );
        assert_eq!(
            state.receipt_target,
            "github://owner/repo/main/reports/tech/2026-04-29.md"
        );
        server.verify().await;
    }
    let server = server_with(json!([]), true).await;
    assert!(matches!(
        target(&server).inspect_remote_path(&final_path, "c1").await,
        Err(PublishError::GitHubApiError { status: 502, .. })
    ));
    // A file where a directory would be: nothing at the path.
    let server = server_with(json!([]), false).await;
    assert_eq!(
        target(&server)
            .inspect_remote_path("reports/tech.md/2026-04-29.md", "c1")
            .await
            .unwrap()
            .entry,
        RemoteEntry::Absent
    );
}

/// R9 Q2: a path with an empty, `.` or `..` segment, or a leading or
/// trailing `/`, is refused before anything is read (a walk that skipped
/// the empty segment would read the canonical spelling's entry), and the
/// final path of a report is never built that way.
#[tokio::test]
async fn a_path_that_is_not_canonical_is_refused_before_any_read() {
    let server = MockServer::start().await;
    for bad in [
        "reports//tech/2026-04-29.md",
        "reports/./tech/2026-04-29.md",
        "reports/../tech/2026-04-29.md",
        "/reports/tech/2026-04-29.md",
        "reports/tech/2026-04-29.md/",
        "",
    ] {
        assert!(
            matches!(
                target(&server).inspect_remote_path(bad, "c1").await,
                Err(PublishError::InvalidPath(_))
            ),
            "{bad}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(target(&server).remote_path("tech/./2026-04-29.md"), None);
    assert_eq!(target(&server).remote_path("tech//2026-04-29.md"), None);
    assert_eq!(
        target(&server).remote_path("tech/2026-04-29.md").as_deref(),
        Some("reports/tech/2026-04-29.md")
    );
}

/// R8 P6 / D1: the head is one ref read; the blob of a path is read at the
/// commit given, a 404 is "nothing there", any other failure an error.
#[tokio::test]
async fn head_commit_and_blob_at_a_commit_are_single_reads() {
    use wiremock::matchers::query_param;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"object": {"sha": "head-1"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(GITHUB_PATH))
        .and(query_param("ref", "c1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sha": "b1"})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(GITHUB_PATH))
        .and(query_param("ref", "c0"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})))
        .expect(1)
        .mount(&server)
        .await;
    let target = target(&server);
    assert_eq!(target.head_commit().await.unwrap(), "head-1");
    let final_path = target.remote_path("tech/2026-04-29.md").unwrap();
    assert_eq!(
        target
            .remote_blob_at(&final_path, "c1")
            .await
            .unwrap()
            .as_deref(),
        Some("b1")
    );
    assert_eq!(
        target.remote_blob_at(&final_path, "c0").await.unwrap(),
        None
    );
    server.verify().await;
}

/// R7 L3 / R8 D1: the history of a path lists the commits reachable from
/// the pinned commit that touched it since a time, asking for one more than
/// the limit to tell a complete list from a truncated one, and keeps sha,
/// date and the first line of each message.
#[tokio::test]
async fn path_history_lists_the_commits_of_a_path_from_a_pinned_commit() {
    use wiremock::matchers::query_param;
    let commit = |sha: &str, message: &str| json!({"sha": sha, "commit": {"message": message, "committer": {"date": "2026-04-29T08:00:00Z"}}});
    for (listed, truncated) in [
        (
            json!([
                commit("c2", "auto: publish tech 2026-04-29\n\nbody"),
                commit("c1", "earlier")
            ]),
            false,
        ),
        (
            json!([
                commit("c3", "edit"),
                commit("c2", "auto: publish tech 2026-04-29"),
                commit("c1", "earlier")
            ]),
            true,
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/commits"))
            .and(query_param("sha", "head-1"))
            .and(query_param("path", "reports/tech/2026-04-29.md"))
            .and(query_param("per_page", "3"))
            .and(query_param("since", "2026-04-28T00:00:00Z"))
            .respond_with(ResponseTemplate::new(200).set_body_json(listed))
            .expect(1)
            .mount(&server)
            .await;

        let history = target(&server)
            .path_history(
                "reports/tech/2026-04-29.md",
                "head-1",
                Some(
                    time::OffsetDateTime::parse(
                        "2026-04-28T00:00:00Z",
                        &time::format_description::well_known::Rfc3339,
                    )
                    .unwrap(),
                ),
                2,
            )
            .await
            .unwrap();

        assert_eq!(history.truncated, truncated);
        assert_eq!(history.commits.len(), 2);
        let first = if truncated { "c3" } else { "c2" };
        assert_eq!(history.commits[0].sha, first);
        if !truncated {
            assert_eq!(
                history.commits[0],
                rss_ai_news_publish::RemoteCommit {
                    sha: "c2".to_string(),
                    date: Some("2026-04-29T08:00:00Z".to_string()),
                    message: "auto: publish tech 2026-04-29".to_string(),
                }
            );
        }
        server.verify().await;
    }
}

/// R8 P5: a target for another destination keeps the credentials and the
/// prefix, names the new destination, and refuses a malformed identity.
#[tokio::test]
async fn for_destination_targets_another_repository_and_branch() {
    let base = target(&MockServer::start().await);
    let other = base.for_destination("Other/archive:release").unwrap();
    assert_eq!(
        other.target_identity().as_deref(),
        Some("Other/archive:release")
    );
    assert_eq!(
        other.receipt_target("old/ai.md").as_deref(),
        Some("github://Other/archive/release/old/ai.md")
    );
    for malformed in [
        "owner/repo",
        "repo:main",
        "/repo:main",
        "owner/:main",
        "owner/repo:",
        "a/b/c:main",
    ] {
        assert!(base.for_destination(malformed).is_none(), "{malformed}");
    }
}
