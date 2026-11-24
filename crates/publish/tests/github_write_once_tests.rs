//! Raw-socket wire tests for what reaches GitHub during one publish attempt.
//!
//! R3F-B1: the publish client sends every request once. A transparent
//! client-side resend of a write that already landed (connection dropped
//! after the server applied it) would hit "file exists, sha missing" (422) or
//! a moved ref and hide the landed write from the HEAD verification; a resent
//! 429 would spend the rate-limit window inside one claim.

use std::sync::{Arc, Mutex};

use rss_ai_news_domain::dto::publish::RenderedReport;
use rss_ai_news_publish::{GitHubTarget, GitHubTargetConfig, PublishError, PublishTarget};

/// `(request line, request body)` of every request received, in order.
type Log = Arc<Mutex<Vec<(String, String)>>>;

/// What the server does with one request: answer `(status line, extra
/// headers, JSON body)`, or `None` = read the request, then drop the
/// connection without any response (the write was applied, the answer lost).
/// Extra headers that set `content-length` replace the computed one, so a
/// larger value cuts the body off when the connection closes; with the
/// extra header `x-test-hang: 1` the server then keeps the connection open
/// without sending the rest (a hanging body).
type Reply = Option<(&'static str, String, String)>;

/// Serves connections until the test ends. `route` sees the current request
/// line and body plus the log of every request so far (current included).
async fn router<F>(route: F) -> (String, Log)
where
    F: Fn(&str, &str, &[(String, String)]) -> Reply + Send + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let log: Log = Arc::default();
    let server_log = Arc::clone(&log);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&head).into_owned();
            let line = text.lines().next().unwrap_or_default().to_string();
            let length = text
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            let mut body = vec![0_u8; length];
            if socket.read_exact(&mut body).await.is_err() {
                continue;
            }
            let body = String::from_utf8_lossy(&body).into_owned();
            let reply = {
                let mut log = server_log.lock().unwrap();
                log.push((line.clone(), body.clone()));
                route(&line, &body, &log)
            };
            let Some((status, headers, reply)) = reply else {
                drop(socket);
                continue;
            };
            let length = if headers.to_ascii_lowercase().contains("content-length:") {
                String::new()
            } else {
                format!("content-length: {}\r\n", reply.len())
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{headers}{length}connection: close\r\n\r\n{reply}"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            if headers.contains("x-test-hang: 1") {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
            socket.shutdown().await.unwrap();
        }
    });
    (uri, log)
}

fn target(uri: &str) -> GitHubTarget {
    GitHubTarget::with_base_uri(
        GitHubTargetConfig {
            token: rss_ai_news_domain::SecretString::from("write-once-test-token"),
            owner: "owner".to_string(),
            repo: "repo".to_string(),
            branch: "main".to_string(),
            path_prefix: "reports".to_string(),
            commit_message_prefix: "auto: publish".to_string(),
        },
        uri,
    )
    .unwrap()
}

fn report() -> RenderedReport {
    RenderedReport {
        publish_record_id: 1,
        category_key: "tech".to_string(),
        report_date: "2026-11-22".to_string(),
        markdown_content: "# tech\n".to_string(),
        relative_path: "tech/2026-11-22.md".to_string(),
    }
}

/// `printf '# tech\n' | git hash-object --stdin`
const TECH_BLOB: &str = "06e96727937de1d434851eb8006ae650b3101c29";
const CONTENTS: &str = "/repos/owner/repo/contents/reports/tech/2026-11-22.md";

fn count(log: &[(String, String)], prefix: &str) -> usize {
    log.iter()
        .filter(|(line, _)| line.starts_with(prefix))
        .count()
}

fn json(status: &'static str, body: &str) -> Reply {
    Some((status, String::new(), body.to_string()))
}

/// R3F-B1: the create PUT lands and the connection drops. A resend would be
/// refused with 422 (the file now exists and the PUT carries no `sha`); the
/// single PUT is instead followed by the read-only HEAD check, which finds
/// the landed commit and records it.
#[tokio::test]
async fn landed_put_with_a_dropped_connection_is_sent_once_and_verified() {
    let (uri, log) = router(|line, _body, log| {
        let puts = count(log, "PUT ");
        if line.starts_with(&format!("GET {CONTENTS}?ref=main ")) {
            if puts == 0 {
                json("404 Not Found", r#"{"message":"Not Found"}"#)
            } else {
                json("200 OK", &format!(r#"{{"sha":"{TECH_BLOB}"}}"#))
            }
        } else if line.starts_with(&format!("PUT {CONTENTS} ")) {
            if puts == 1 {
                None
            } else {
                json(
                    "422 Unprocessable Entity",
                    r#"{"message":"Invalid request.\n\n\"sha\" wasn't supplied."}"#,
                )
            }
        } else if line.starts_with("GET /repos/owner/repo/git/ref/heads/main ") {
            json("200 OK", r#"{"object":{"sha":"landed-commit"}}"#)
        } else if line.starts_with(&format!("GET {CONTENTS}?ref=landed-commit ")) {
            json("200 OK", &format!(r#"{{"sha":"{TECH_BLOB}"}}"#))
        } else {
            json("500 Internal Server Error", r#"{"message":"unexpected"}"#)
        }
    })
    .await;

    let artifact = target(&uri)
        .publish(&report())
        .await
        .expect("the landed PUT is verified against HEAD");

    assert_eq!(artifact.commit_sha.as_deref(), Some("landed-commit"));
    let log = log.lock().unwrap().clone();
    assert_eq!(count(&log, "PUT "), 1, "exactly one write request: {log:?}");
}

/// R3F-B1: a 429 is returned to the publish layer at once (one request), so
/// the stage can persist GitHub's deadline instead of the client resending
/// inside the window.
#[tokio::test]
async fn rate_limited_request_is_not_resent_by_the_client() {
    let (uri, log) = router(|_line, _body, _log| {
        Some((
            "429 Too Many Requests",
            "retry-after: 120\r\n".to_string(),
            r#"{"message":"API rate limit exceeded"}"#.to_string(),
        ))
    })
    .await;

    let error = target(&uri).publish(&report()).await.unwrap_err();

    assert!(
        matches!(error, PublishError::GitHubRateLimit { .. }),
        "{error:?}"
    );
    assert_eq!(log.lock().unwrap().len(), 1, "one request in the window");
}

/// `status` with extra headers and a body cut off after its first bytes.
fn short_body(status: &'static str, headers: &str) -> Reply {
    Some((
        status,
        format!("{headers}content-length: 200\r\n"),
        r#"{"message":"#.to_string(),
    ))
}

/// One publish whose create PUT is answered by `put`; every other request
/// is answered as on an empty branch at `head-commit`.
async fn publish_with_put_answer(put: fn() -> Reply) -> (PublishError, Vec<(String, String)>) {
    let (uri, log) = router(move |line, _body, _log| {
        if line.starts_with(&format!("PUT {CONTENTS} ")) {
            put()
        } else if line.starts_with("GET /repos/owner/repo/git/ref/heads/main ") {
            json("200 OK", r#"{"object":{"sha":"head-commit"}}"#)
        } else {
            json("404 Not Found", r#"{"message":"Not Found"}"#)
        }
    })
    .await;
    let error = target(&uri).publish(&report()).await.unwrap_err();
    let log = log.lock().unwrap().clone();
    assert_eq!(count(&log, "PUT "), 1, "{log:?}");
    (error, log)
}

/// R6: the status of a refused PUT arrived but its body broke off. The
/// error is classified by that status, as for an oversized body: a 409
/// stays a definite refusal, a 429 a rate limit — not a synthesized 503
/// that reads as "may have landed".
#[tokio::test]
async fn unreadable_refusal_body_keeps_the_status() {
    use rss_ai_news_domain::error::ClassifiedError;

    let (error, log) = publish_with_put_answer(|| short_body("409 Conflict", "")).await;
    assert!(
        matches!(
            &error,
            PublishError::GitHubApiError { status: 409, message, .. }
                if message.contains("response body unreadable")
        ),
        "{error:?}"
    );
    assert!(error.is_definite_refusal());
    assert_eq!(
        count(&log, "GET /repos/owner/repo/git/ref/"),
        0,
        "no HEAD check"
    );

    let (error, _) =
        publish_with_put_answer(|| short_body("429 Too Many Requests", "retry-after: 120\r\n"))
            .await;
    // `retry-after: 120` sets the wait, read from the headers alone.
    assert!(
        matches!(
            error,
            PublishError::GitHubRateLimit { reset_at, .. }
                if reset_at > time::OffsetDateTime::now_utc() + time::Duration::seconds(60)
        ),
        "{error:?}"
    );
    assert_eq!(error.error_kind(), "github_rate_limit");
    assert!(error.is_definite_refusal());
}

/// R6 control: a 2xx whose body broke off may still have been applied, so
/// it stays ambiguous and the HEAD check decides (here: absent at HEAD).
#[tokio::test]
async fn unreadable_success_body_stays_ambiguous() {
    let (error, log) = publish_with_put_answer(|| short_body("201 Created", "")).await;
    assert!(!error.is_definite_refusal(), "{error:?}");
    assert!(
        count(&log, "GET /repos/owner/repo/git/ref/heads/main ") >= 1,
        "the HEAD check ran: {log:?}"
    );
}

/// `status` with extra headers and a body that never finishes (R7 S-a).
fn hanging_body(status: &'static str, headers: &str) -> Reply {
    short_body(status, &format!("{headers}x-test-hang: 1\r\n"))
}

/// R7 S-a, the reviewer's case: a refusal's status and headers arrive, the
/// body hangs. Within the caller's deadline the body read gives up and the
/// error is classified by the status — a 409 stays a definite refusal, a
/// 429 a rate limit with the wait its headers name — before the deadline
/// would drop the call.
#[tokio::test]
async fn hanging_error_body_keeps_the_status_within_the_deadline() {
    use rss_ai_news_domain::error::ClassifiedError;
    use rss_ai_news_publish::with_request_deadline;

    for (status, headers, kind) in [
        ("409 Conflict", "", "github_api_error"),
        (
            "429 Too Many Requests",
            "retry-after: 120\r\n",
            "github_rate_limit",
        ),
    ] {
        let (uri, log) = router(move |line, _body, _log| {
            if line.starts_with(&format!("PUT {CONTENTS} ")) {
                hanging_body(status, headers)
            } else {
                json("404 Not Found", r#"{"message":"Not Found"}"#)
            }
        })
        .await;
        let target = target(&uri);
        let started = tokio::time::Instant::now();
        let deadline = started + std::time::Duration::from_millis(1500);

        let error = with_request_deadline(deadline, target.publish(&report()))
            .await
            .unwrap_err();

        assert!(
            tokio::time::Instant::now() < deadline,
            "{status}: before the deadline"
        );
        assert_eq!(error.error_kind(), kind, "{error:?}");
        assert!(error.is_definite_refusal(), "{error:?}");
        if kind == "github_api_error" {
            assert!(
                format!("{error:?}").contains("response body unreadable (timeout)"),
                "{error:?}"
            );
        } else {
            assert!(
                matches!(
                    error,
                    PublishError::GitHubRateLimit { reset_at, .. }
                        if reset_at > time::OffsetDateTime::now_utc() + time::Duration::seconds(60)
                ),
                "{error:?}"
            );
        }
        assert_eq!(count(&log.lock().unwrap(), "PUT "), 1);
    }
}

/// R7 S-a: a batch's 422 whose body hangs is never read as a non-fast-
/// forward refusal (its message is unknown): exactly one PATCH, no rebuild.
#[tokio::test]
async fn hanging_422_body_is_not_a_non_fast_forward() {
    use rss_ai_news_publish::with_request_deadline;

    let (uri, log) = router(|line, _body, _log| {
        if line.starts_with("PATCH /repos/owner/repo/git/refs/heads/main ") {
            hanging_body("422 Unprocessable Entity", "")
        } else if line.starts_with("GET /repos/owner/repo/git/ref/heads/main ") {
            json("200 OK", r#"{"object":{"sha":"head"}}"#)
        } else if line.starts_with("GET /repos/owner/repo/git/commits/head ") {
            json("200 OK", r#"{"tree":{"sha":"tree"}}"#)
        } else if line.starts_with("POST /repos/owner/repo/git/") {
            json("201 Created", r#"{"sha":"new"}"#)
        } else {
            json("404 Not Found", r#"{"message":"Not Found"}"#)
        }
    })
    .await;
    let second = RenderedReport {
        category_key: "ml".to_string(),
        relative_path: "ml/2026-11-22.md".to_string(),
        markdown_content: "# ml\n".to_string(),
        ..report()
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(1500);

    let error = with_request_deadline(deadline, target(&uri).publish_many(&[report(), second]))
        .await
        .unwrap_err();

    assert!(
        matches!(error, PublishError::GitHubApiError { status: 422, .. }),
        "{error:?}"
    );
    assert_eq!(count(&log.lock().unwrap(), "PATCH "), 1, "no rebuild");
}
