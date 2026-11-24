//! R7 L3: `publish-audit` — the operator's view of failed-unknown records
//! with read-only evidence from GitHub, and the confirmations `--found` and
//! `--absent`, against a real [`GitHubTarget`] over a mock server.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use rss_ai_news_config::RetentionPolicy;
use rss_ai_news_publish::{GitHubTarget, GitHubTargetConfig, LocalFsTarget, PublishTarget};
use rss_ai_news_runtime::{AuditConfirm, AuditRefusal, PublishFlow};
use sqlx::SqlitePool;
use time::OffsetDateTime;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{app_config, make_test_pool, publish_deps, seed_rendered_publish_record};

const MARK: &str = "remote_write_unverified";
/// The report's final path under the test configuration (prefix `reports`,
/// template `{CATEGORY_KEY}/{YYYY}/{YYYYMMDD}.md`, date 2026-04-28).
const CURRENT_PATH: &str = "reports/AI/2026/20260428.md";
const RECEIPT: &str = "github://owner/repo/main/reports/AI/2026/20260428.md";
const CANDIDATE: &str = "5bd1e5c0a5e6b0f6d7f3c1aa7c84b25f7e5ef1c2";

fn github(server: &MockServer) -> Arc<dyn PublishTarget> {
    Arc::new(
        GitHubTarget::with_base_uri(
            GitHubTargetConfig {
                token: rss_ai_news_domain::SecretString::from("audit-token"),
                owner: "owner".to_string(),
                repo: "repo".to_string(),
                branch: "main".to_string(),
                path_prefix: "reports".to_string(),
                commit_message_prefix: "auto: publish".to_string(),
            },
            &server.uri(),
        )
        .unwrap(),
    )
}

fn flow(pool: &SqlitePool, target: Option<Arc<dyn PublishTarget>>) -> PublishFlow {
    let app = app_config(RetentionPolicy::Always, 1);
    PublishFlow::new(Arc::new(publish_deps(
        pool.clone(),
        Arc::new(app),
        Arc::new(LocalFsTarget::new(std::env::temp_dir())),
        target,
    )))
}

/// A failed-unknown record of `ai` initialised for `owner/repo:main`, with
/// the recorded write `(path, candidates)` (`None`: legacy).
async fn failed_unknown(pool: &SqlitePool, recorded: Option<(&str, &str)>) -> i64 {
    let id = seed_rendered_publish_record(pool, None, OffsetDateTime::now_utc()).await;
    sqlx::query(
        "UPDATE publish_records SET state = 'failed', last_error_kind = ?, \
         last_error = 'quarantined at upgrade (was stored_local/remote_timeout): timeout', \
         remote_target = 'owner/repo:main', local_stored_at = ?, \
         unverified_write_path = ?, unverified_write_blob_shas = ? WHERE id = ?",
    )
    .bind(MARK)
    .bind(OffsetDateTime::now_utc())
    .bind(recorded.map(|(path, _)| path))
    .bind(recorded.map(|(_, candidates)| candidates))
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// HEAD `head-1`; `path` holds blob `blob` there (`None`: no file).
async fn mount_path(server: &MockServer, path_at: &str, blob: Option<&str>) {
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"object": {"sha": "head-1"}})),
        )
        .mount(server)
        .await;
    let answer = match blob {
        Some(blob) => ResponseTemplate::new(200).set_body_json(serde_json::json!({"sha": blob})),
        None => {
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"}))
        }
    };
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/repo/contents/{path_at}")))
        .and(query_param("ref", "head-1"))
        .respond_with(answer)
        .mount(server)
        .await;
}

async fn mount_history(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/commits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{
            "sha": "c1",
            "commit": {"message": "auto: publish ai", "committer": {"date": "2026-04-28T08:00:00Z"}}
        }])))
        .mount(server)
        .await;
}

async fn row(pool: &SqlitePool, id: i64) -> (String, Option<String>, Option<String>) {
    sqlx::query_as("SELECT state, last_error_kind, remote_target FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn article_states(pool: &SqlitePool, id: i64) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT a.state FROM articles a JOIN publish_items pi ON pi.article_id = a.id \
         WHERE pi.publish_record_id = ?",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The audit lists legacy and recorded records with their evidence: the
/// current path and what HEAD holds there, the recorded path and whether a
/// candidate is there, and the commits that touched the path. Read-only.
#[tokio::test]
async fn audit_lists_failed_unknown_records_with_read_only_evidence() {
    let (_dir, pool) = make_test_pool().await;
    let legacy = failed_unknown(&pool, None).await;
    let recorded = failed_unknown(&pool, Some(("reports/old/ai.md", CANDIDATE))).await;
    let server = MockServer::start().await;
    mount_path(
        &server,
        CURRENT_PATH,
        Some("0123456789abcdef0123456789abcdef01234567"),
    )
    .await;
    mount_path(&server, "reports/old/ai.md", Some(CANDIDATE)).await;
    mount_history(&server).await;

    let records = flow(&pool, Some(github(&server)))
        .audit(None, &HashMap::new())
        .await
        .unwrap();

    assert_eq!(
        records.iter().map(|record| record.id).collect::<Vec<_>>(),
        vec![legacy, recorded]
    );
    let first = &records[0];
    assert!(first.is_legacy());
    assert_eq!(first.current_path.as_deref(), Some(CURRENT_PATH));
    assert_eq!(first.evidence.head_commit.as_deref(), Some("head-1"));
    assert_eq!(first.evidence.current_path_exists, Some(true));
    assert_eq!(
        first.evidence.current_path_blob.as_deref(),
        Some("0123456789abcdef0123456789abcdef01234567")
    );
    assert_eq!(first.evidence.commits.len(), 1);
    assert!(
        first.evidence.errors.is_empty(),
        "{:?}",
        first.evidence.errors
    );
    let second = &records[1];
    assert!(!second.is_legacy());
    assert_eq!(second.candidates, vec![CANDIDATE.to_string()]);
    assert_eq!(second.evidence.candidate_at_recorded_path, Some(true));
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method.as_str() == "GET"),
        "read-only"
    );
    assert_eq!(
        row(&pool, legacy).await.1.as_deref(),
        Some(MARK),
        "untouched"
    );
}

/// Without a remote target the audit still lists the records; the missing
/// evidence is named per record, never fatal.
#[tokio::test]
async fn audit_without_a_remote_target_names_the_missing_evidence() {
    let (_dir, pool) = make_test_pool().await;
    let legacy = failed_unknown(&pool, None).await;

    let records = flow(&pool, None)
        .audit(None, &HashMap::new())
        .await
        .unwrap();

    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, legacy);
    assert_eq!(
        records[0].current_path.as_deref(),
        Some("AI/2026/20260428.md"),
        "the relative path, no prefix known"
    );
    assert!(
        records[0].evidence.errors[0].contains("no remote target"),
        "{:?}",
        records[0].evidence.errors
    );
}

/// `--found`: a file at the current path at HEAD. The record is published
/// there with the HEAD commit as its receipt, its articles promoted.
#[tokio::test]
async fn confirm_found_records_the_receipt_and_promotes_the_articles() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, None).await;
    let server = MockServer::start().await;
    mount_path(&server, CURRENT_PATH, Some(CANDIDATE)).await;
    mount_history(&server).await;

    let confirmed = flow(&pool, Some(github(&server)))
        .audit_confirm_found(id, None, &HashMap::new())
        .await
        .unwrap();

    let AuditConfirm::Confirmed(confirmation) = confirmed else {
        panic!("{confirmed:?}");
    };
    assert_eq!(confirmation.path.as_deref(), Some(CURRENT_PATH));
    assert_eq!(confirmation.commit_sha.as_deref(), Some("head-1"));
    assert_eq!(
        row(&pool, id).await,
        (
            "published_remote".to_string(),
            None,
            Some(RECEIPT.to_string())
        )
    );
    assert!(
        article_states(&pool, id)
            .await
            .iter()
            .all(|state| state == "published")
    );
}

/// `--found` with no file at the path: refused, nothing written.
#[tokio::test]
async fn confirm_found_without_a_file_is_refused() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, None).await;
    let server = MockServer::start().await;
    mount_path(&server, CURRENT_PATH, None).await;
    mount_history(&server).await;

    let refused = flow(&pool, Some(github(&server)))
        .audit_confirm_found(id, None, &HashMap::new())
        .await
        .unwrap();

    assert!(
        matches!(
            &refused,
            AuditConfirm::Refused {
                refusal: AuditRefusal::NoFile { path, .. },
                ..
            } if path == CURRENT_PATH
        ),
        "{refused:?}"
    );
    assert_eq!(row(&pool, id).await.1.as_deref(), Some(MARK));
}

/// `--found` at a destination another category's record holds (review #5:
/// it is published there): refused, naming the holder, nothing written.
#[tokio::test]
async fn confirm_found_at_a_held_destination_is_refused() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, None).await;
    let holder = seed_rendered_publish_record(&pool, None, OffsetDateTime::now_utc()).await;
    sqlx::query(
        "UPDATE publish_records SET state = 'published_remote', category_key = 'ml', \
         remote_target = ? WHERE id = ?",
    )
    .bind(RECEIPT)
    .bind(holder)
    .execute(&pool)
    .await
    .unwrap();
    let server = MockServer::start().await;
    mount_path(&server, CURRENT_PATH, Some(CANDIDATE)).await;
    mount_history(&server).await;

    let refused = flow(&pool, Some(github(&server)))
        .audit_confirm_found(id, None, &HashMap::new())
        .await
        .unwrap();

    assert!(
        matches!(
            &refused,
            AuditConfirm::Refused {
                refusal: AuditRefusal::HeldBy { holder_id, .. },
                ..
            } if *holder_id == holder
        ),
        "{refused:?}"
    );
    assert_eq!(row(&pool, id).await.1.as_deref(), Some(MARK));
}

/// `--found` for a record initialised for another destination: refused.
#[tokio::test]
async fn confirm_found_for_another_destination_is_refused() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, None).await;
    sqlx::query("UPDATE publish_records SET remote_target = 'other/repo:main' WHERE id = ?")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let server = MockServer::start().await;

    let refused = flow(&pool, Some(github(&server)))
        .audit_confirm_found(id, None, &HashMap::new())
        .await
        .unwrap();

    assert!(
        matches!(
            &refused,
            AuditConfirm::Refused {
                refusal: AuditRefusal::NoDestination { .. },
                ..
            }
        ),
        "{refused:?}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// `--absent`: the evidence is gathered (here GitHub fails, which does not
/// stop it), then the record is ruled absent and its articles released; a
/// record that is not failed-unknown is refused.
#[tokio::test]
async fn confirm_absent_releases_the_articles_whatever_the_evidence() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some(("reports/old/ai.md", CANDIDATE))).await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"message": "x"})))
        .mount(&server)
        .await;
    let flow = flow(&pool, Some(github(&server)));

    let confirmed = flow
        .audit_confirm_absent(id, &HashMap::new())
        .await
        .unwrap();

    let AuditConfirm::Confirmed(confirmation) = confirmed else {
        panic!("{confirmed:?}");
    };
    assert!(!confirmation.record.evidence.errors.is_empty());
    assert_eq!(
        row(&pool, id).await.1.as_deref(),
        Some("remote_write_absent")
    );
    let recorded: (Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT unverified_write_path, unverified_write_blob_shas, unverified_write_authorized_at \
         FROM publish_records WHERE id = ?",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(recorded, (None, None, None));
    assert!(matches!(
        flow.audit_confirm_absent(id, &HashMap::new())
            .await
            .unwrap(),
        AuditConfirm::Refused {
            refusal: AuditRefusal::NotFailedUnknown { .. },
            ..
        }
    ));
}
