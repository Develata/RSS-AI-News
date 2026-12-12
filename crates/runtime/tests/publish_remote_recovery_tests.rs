//! R4-1: a record released as `remote_write_unverified` enters recovery on its
//! next claim. Before any write, a read-only fixed-HEAD content check decides:
//! the content is there → the receipt is recorded without a write; it is
//! confirmed absent → the normal write, charged normally; the check fails
//! again → the attempt is deferred (refunded, state and snapshot ownership
//! kept). Until that check gives an answer, no retryable failure of the
//! attempt may charge the stage budget or drop the recovery mark.

mod common;
#[path = "publish_remote_recovery/resume.rs"]
mod resume;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rss_ai_news_config::RetentionPolicy;
use rss_ai_news_domain::dto::publish::{RemoteBlob, RenderedReport};
use rss_ai_news_publish::{
    GitHubTarget, GitHubTargetConfig, LocalFsTarget, PublishError, PublishTarget,
    PublishedArtifact, PublishedBatchArtifact, WriteGuard,
};
use rss_ai_news_runtime::{
    PublishFlow, PublishRemoteBatchItemOptions, PublishRemoteBatchOptions, PublishRemoteOptions,
    PublishRemoteStatus,
};
use rss_ai_news_storage::{
    AuthorizeOutcome, ClaimRequest, ClaimedPublishRecord, ConfirmFoundOutcome, FailedUnknownRecord,
    LocalStoreCommit, LocalStoreOutcome, NewPublishRecord, PendingRename, PublishAdvanceExtras,
    PublishRecord, PublishRecordRepository, PublishState, PublishTimestampField,
    ReleaseFailureOutcome, SettleCandidate, SettleConfirmation, SettleScope, StorageError,
    TerminalAdvanceOutcome, UnverifiedWriteUpdate, WriteAuthorization,
};
use sqlx::SqlitePool;
use time::OffsetDateTime;
use wiremock::matchers::{method, path, path_regex, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{app_config, make_test_pool, publish_deps, seed_rendered_publish_record};

const UNVERIFIED: &str = "remote_write_unverified";

fn fixed_time() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(0).unwrap()
}

async fn seed_stored_local(pool: &SqlitePool) -> i64 {
    let rendered_at = fixed_time();
    let id = seed_rendered_publish_record(
        pool,
        Some("github://owner/repo/main/reports/ai.md".to_string()),
        rendered_at,
    )
    .await;
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', local_stored_at = ?, \
         local_path = 'local/report.md', remote_target = 'owner/repo:main', \
         lease_owner = NULL, lease_expires_at = NULL WHERE id = ?",
    )
    .bind(rendered_at)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// The state an earlier attempt's `release_deferred_retry` leaves behind.
async fn mark_unverified(pool: &SqlitePool, id: i64) {
    sqlx::query(
        "UPDATE publish_records SET last_error = 'github write outcome unknown', \
         last_error_kind = ? WHERE id = ?",
    )
    .bind(UNVERIFIED)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// `(state, attempt_count, stage_attempt_count, last_error_kind, lease_owner)`.
async fn record_row(
    pool: &SqlitePool,
    id: i64,
) -> (String, i64, i64, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT state, attempt_count, stage_attempt_count, last_error_kind, lease_owner \
         FROM publish_records WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn article_states(pool: &SqlitePool, id: i64) -> Vec<String> {
    let states: Vec<String> = sqlx::query_scalar(
        "SELECT a.state FROM articles a JOIN publish_items pi ON pi.article_id = a.id \
         WHERE pi.publish_record_id = ? ORDER BY a.id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(!states.is_empty());
    states
}

async fn assert_kept_and_refunded(pool: &SqlitePool, id: i64) {
    assert_eq!(
        record_row(pool, id).await,
        (
            "stored_local".to_string(),
            0,
            0,
            Some(UNVERIFIED.to_string()),
            None
        ),
        "state kept, claim refunded, recovery mark kept, lease cleared"
    );
    assert!(
        article_states(pool, id)
            .await
            .iter()
            .all(|state| state == "ready_for_publish"),
        "the snapshot keeps its articles"
    );
}

fn remote_opts() -> PublishRemoteOptions {
    PublishRemoteOptions {
        category_display_name: "AI".to_string(),
        report_title: "Daily AI".to_string(),
        generated_at: fixed_time(),
        path_template: None,
    }
}

fn batch_item(publish_record_id: i64, name: &str) -> PublishRemoteBatchItemOptions {
    PublishRemoteBatchItemOptions {
        publish_record_id,
        category_display_name: name.to_string(),
        report_title: format!("Daily {name}"),
        generated_at: fixed_time(),
        path_template: None,
    }
}

fn git_blob_sha(content: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", content.len()).as_bytes());
    hasher.update(content);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A real [`GitHubTarget`] that also remembers the last report it was given,
/// so a test can answer GitHub's blob lookup with the report's blob id.
struct Recording {
    inner: GitHubTarget,
    last_markdown: Mutex<Option<String>>,
}

impl Recording {
    fn new(uri: &str) -> Arc<Self> {
        Self::with_prefix(uri, "reports")
    }

    /// Same destination (`owner/repo:main`) under another `path_prefix`.
    fn with_prefix(uri: &str, path_prefix: &str) -> Arc<Self> {
        let inner = GitHubTarget::with_base_uri(
            GitHubTargetConfig {
                token: rss_ai_news_domain::SecretString::from("recovery-test-token"),
                owner: "owner".to_string(),
                repo: "repo".to_string(),
                branch: "main".to_string(),
                path_prefix: path_prefix.to_string(),
                commit_message_prefix: "auto: publish".to_string(),
            },
            uri,
        )
        .unwrap();
        Arc::new(Self {
            inner,
            last_markdown: Mutex::new(None),
        })
    }

    fn remember(&self, report: &RenderedReport) {
        *self.last_markdown.lock().unwrap() = Some(report.markdown_content.clone());
    }

    fn last_blob_sha(&self) -> String {
        let markdown = self
            .last_markdown
            .lock()
            .unwrap()
            .clone()
            .expect("a report");
        git_blob_sha(markdown.as_bytes())
    }
}

#[async_trait]
impl PublishTarget for Recording {
    fn batch_is_atomic(&self) -> bool {
        self.inner.batch_is_atomic()
    }

    async fn publish(&self, report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        self.remember(report);
        self.inner.publish(report).await
    }

    /// The real target's guarded write, so the guard is asked where GitHub
    /// asks it (after the reads, before the PUT).
    async fn publish_guarded(
        &self,
        report: &RenderedReport,
        guard: &dyn WriteGuard,
    ) -> Result<PublishedArtifact, PublishError> {
        self.remember(report);
        self.inner.publish_guarded(report, guard).await
    }

    async fn publish_many_guarded(
        &self,
        reports: &[RenderedReport],
        guard: &dyn WriteGuard,
    ) -> Result<PublishedBatchArtifact, PublishError> {
        if let Some(report) = reports.first() {
            self.remember(report);
        }
        self.inner.publish_many_guarded(reports, guard).await
    }

    fn target_identity(&self) -> Option<String> {
        self.inner.target_identity()
    }

    async fn find_published(
        &self,
        reports: &[RenderedReport],
    ) -> Result<Option<PublishedBatchArtifact>, PublishError> {
        if let Some(report) = reports.first() {
            self.remember(report);
        }
        self.inner.find_published(reports).await
    }

    fn remote_blob(&self, report: &RenderedReport) -> Option<RemoteBlob> {
        self.remember(report);
        self.inner.remote_blob(report)
    }

    fn receipt_target(&self, path: &str) -> Option<String> {
        self.inner.receipt_target(path)
    }

    async fn find_remote_blobs(
        &self,
        path: &str,
        candidates: &[String],
    ) -> Result<Option<(PublishedArtifact, String)>, PublishError> {
        self.inner.find_remote_blobs(path, candidates).await
    }
}

fn github_flow(pool: SqlitePool, target: Arc<dyn PublishTarget>) -> PublishFlow {
    let mut app = app_config(RetentionPolicy::Always, 1);
    app.retry.publish_max_attempts = 1;
    PublishFlow::new(Arc::new(publish_deps(
        pool,
        Arc::new(app),
        Arc::new(LocalFsTarget::new(std::env::temp_dir())),
        Some(target),
    )))
}

async fn non_get_requests(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|request| request.method.as_str() != "GET")
        .map(|request| format!("{} {}", request.method, request.url.path()))
        .collect()
}

/// Run 1 of the reviewer's sequence on the last budget: the PUT outcome is
/// unknown (502) and the HEAD check fails (GET ref 503), leaving
/// `(stored_local, 0, remote_write_unverified)`.
async fn first_attempt_left_unverified(server: &MockServer, flow: &PublishFlow, id: i64) {
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"})),
        )
        .mount(server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(502).set_body_json(serde_json::json!({"message": "Bad gateway"})),
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(
            ResponseTemplate::new(503).set_body_json(serde_json::json!({"message": "unavailable"})),
        )
        .mount(server)
        .await;
    let outcome = flow.publish_remote_record(id, remote_opts()).await;
    assert!(
        matches!(&outcome.status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        outcome.status
    );
}

/// The reviewer's sequence (R4-1): `(stored_local, 0, remote_write_unverified)`
/// → the next run's first GET answers 503 → the record must stay
/// `stored_local` with its articles and the claim refunded, sending no write;
/// once HEAD holds the report, the receipt is recorded without a write.
#[tokio::test]
async fn unverified_record_whose_recovery_check_fails_again_keeps_ownership_then_records_the_receipt()
 {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let target = Recording::new(&server.uri());
    let flow = github_flow(pool.clone(), target.clone());
    first_attempt_left_unverified(&server, &flow, id).await;
    assert_kept_and_refunded(&pool, id).await;

    // Next run: every read fails.
    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(503).set_body_json(serde_json::json!({"message": "unavailable"})),
        )
        .mount(&server)
        .await;
    let second = flow.publish_remote_record(id, remote_opts()).await;

    assert!(
        matches!(&second.status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        second.status
    );
    assert_kept_and_refunded(&pool, id).await;
    assert_eq!(
        non_get_requests(&server).await,
        Vec::<String>::new(),
        "no write before the check"
    );
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT context_json FROM run_events WHERE event_kind = 'publish_failed' ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let last: serde_json::Value = serde_json::from_str(events.last().unwrap()).unwrap();
    assert_eq!(last["error_kind"], UNVERIFIED);
    assert_eq!(last["attempt_refunded"], true);
    // The failed check's request, not an invented write status.
    assert_eq!(last["operation"], "GET ref");
    assert_eq!(last["http_status"], 503);

    // HEAD now holds the report: receipt at that commit, no write.
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "landed-commit" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .and(query_param("ref", "landed-commit"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "type": "file",
            "sha": target.last_blob_sha(),
        })))
        .mount(&server)
        .await;
    let third = flow.publish_remote_record(id, remote_opts()).await;

    assert_eq!(third.status, PublishRemoteStatus::PublishedRemote);
    assert_eq!(third.commit_sha.as_deref(), Some("landed-commit"));
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());
    let (state, _, stage, kind, _) = record_row(&pool, id).await;
    assert_eq!((state.as_str(), stage, kind), ("published_remote", 0, None));
    assert!(
        article_states(&pool, id)
            .await
            .iter()
            .all(|state| state == "published")
    );
}

/// The recovery check is itself rate limited: nothing is written, the claim
/// is refunded, the recovery mark kept, and GitHub's deadline is persisted
/// so the next run inside it does not claim (or call GitHub).
#[tokio::test]
async fn unverified_record_whose_recovery_check_is_rate_limited_waits_out_the_deadline() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let flow = github_flow(pool.clone(), Recording::new(&server.uri()));
    first_attempt_left_unverified(&server, &flow, id).await;

    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "600")
                .set_body_json(serde_json::json!({"message": "API rate limit exceeded"})),
        )
        .mount(&server)
        .await;
    let before = OffsetDateTime::now_utc();
    let outcome = flow.publish_remote_record(id, remote_opts()).await;

    assert!(
        matches!(&outcome.status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        outcome.status
    );
    assert_kept_and_refunded(&pool, id).await;
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());
    let wait: Option<OffsetDateTime> =
        sqlx::query_scalar("SELECT next_attempt_at FROM publish_records WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let wait = wait.expect("the check's deadline is persisted");
    assert!(wait >= before + time::Duration::seconds(599), "{wait}");
    let requests_before = server.received_requests().await.unwrap_or_default().len();
    assert_eq!(
        flow.publish_remote_record(id, remote_opts()).await.status,
        PublishRemoteStatus::NothingToClaim
    );
    assert_eq!(
        server.received_requests().await.unwrap_or_default().len(),
        requests_before,
        "no request inside the window"
    );
}

/// Recovery check confirms the report is absent at HEAD: the normal write
/// runs, and its failure is charged like any retryable failure (here the
/// last budget, so the record fails).
#[tokio::test]
async fn unverified_record_confirmed_absent_is_written_and_charged_normally() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let flow = github_flow(pool.clone(), Recording::new(&server.uri()));
    first_attempt_left_unverified(&server, &flow, id).await;

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "head-without-report" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"})),
        )
        .mount(&server)
        .await;
    // A refused write (409 is retryable and not ambiguous).
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(409).set_body_json(serde_json::json!({"message": "Conflict"})),
        )
        .mount(&server)
        .await;
    let outcome = flow.publish_remote_record(id, remote_opts()).await;

    assert!(
        matches!(&outcome.status, PublishRemoteStatus::Failed { error_kind } if error_kind == "github_api_error"),
        "{:?}",
        outcome.status
    );
    assert_eq!(non_get_requests(&server).await.len(), 1, "one normal PUT");
    let (state, _, stage, kind, _) = record_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), stage, kind.as_deref()),
        ("failed", 1, Some(UNVERIFIED)),
        "charged: confirmed absent means the normal budget applies; the earlier \
         write may still land, so the recovery kind is what stays on record (R5-6)"
    );
    let event = last_publish_failed(&pool).await;
    assert_eq!(event["error_kind"], "github_api_error");
    assert_eq!(event["recovery_mark_kept"], true);
}

/// Confirmed absent, then the normal write succeeds.
#[tokio::test]
async fn unverified_record_confirmed_absent_publishes_with_a_normal_write() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let flow = github_flow(pool.clone(), Recording::new(&server.uri()));
    first_attempt_left_unverified(&server, &flow, id).await;

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "head-without-report" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "content": { "sha": "file-sha" },
            "commit": { "sha": "written-commit" }
        })))
        .mount(&server)
        .await;
    let outcome = flow.publish_remote_record(id, remote_opts()).await;

    assert_eq!(outcome.status, PublishRemoteStatus::PublishedRemote);
    assert_eq!(outcome.commit_sha.as_deref(), Some("written-commit"));
    assert_eq!(non_get_requests(&server).await.len(), 1);
}

// === batch path ===

/// `find_published` answers per report path: `landed` paths are there,
/// `failing` paths make the lookup fail, everything else is absent.
/// `publish_many` records how many reports it was asked to write.
struct ScriptedTarget {
    landed: Vec<&'static str>,
    failing: Vec<&'static str>,
    written: AtomicUsize,
    batches: AtomicUsize,
}

impl ScriptedTarget {
    fn artifact(report: &RenderedReport, commit: &str) -> PublishedArtifact {
        PublishedArtifact {
            local_path: None,
            commit_sha: Some(commit.to_string()),
            remote_target: Some(format!(
                "github://owner/repo/main/dest/{}.md",
                report.category_key
            )),
        }
    }
}

/// The blob id every [`ScriptedTarget`] write records (its content is not
/// hashed); a recorded write lands only with this exact id.
const SCRIPTED_BLOB: &str = "a5ac64ef6022eb6d323dd6b2f136cc9846715ee9";
/// An earlier candidate of a recovering record (a git blob id).
const EARLIER_BLOB: &str = "301a58ae300f8f41e7e9d503b03bd92ccef14fb7";
/// A candidate no double ever lands (a git blob id).
const OTHER_BLOB: &str = "55f2cdeeaa569fd9d60941eadae28fff1d06bf6f";
/// The blob every [`MemberByMember`] write records (a git blob id).
const MEMBER_BLOB: &str = "3d2e0f1257e8eea95d6b89d56b2e0ecce0c29d6e";

#[async_trait]
impl PublishTarget for ScriptedTarget {
    fn batch_is_atomic(&self) -> bool {
        true
    }

    async fn publish(&self, report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        self.written.fetch_add(1, Ordering::SeqCst);
        Ok(Self::artifact(report, "single-commit"))
    }

    /// Final path `dest/<category>.md`, blob [`SCRIPTED_BLOB`].
    fn remote_blob(&self, report: &RenderedReport) -> Option<RemoteBlob> {
        Some(RemoteBlob {
            path: format!("dest/{}.md", report.category_key),
            blob_sha: SCRIPTED_BLOB.to_string(),
        })
    }

    fn receipt_target(&self, path: &str) -> Option<String> {
        Some(format!("github://owner/repo/main/{path}"))
    }

    /// Answers for recorded writes like `find_published` does for a
    /// report, by path name — but only a candidate set holding
    /// [`SCRIPTED_BLOB`] lands.
    async fn find_remote_blobs(
        &self,
        path: &str,
        candidates: &[String],
    ) -> Result<Option<(PublishedArtifact, String)>, PublishError> {
        let folded = path.to_lowercase();
        if self.failing.iter().any(|name| folded.contains(name)) {
            return Err(PublishError::api(503, "unavailable"));
        }
        if self.landed.iter().any(|name| folded.contains(name))
            && candidates.iter().any(|blob| blob == SCRIPTED_BLOB)
        {
            return Ok(Some((
                PublishedArtifact {
                    local_path: None,
                    commit_sha: Some("landed-commit".to_string()),
                    remote_target: self.receipt_target(path),
                },
                SCRIPTED_BLOB.to_string(),
            )));
        }
        Ok(None)
    }

    async fn find_published(
        &self,
        reports: &[RenderedReport],
    ) -> Result<Option<PublishedBatchArtifact>, PublishError> {
        let contains = |list: &[&str], report: &RenderedReport| {
            list.iter()
                .any(|name| report.relative_path.to_lowercase().contains(name))
        };
        if reports.iter().any(|report| contains(&self.failing, report)) {
            return Err(PublishError::api(503, "unavailable"));
        }
        if reports.iter().all(|report| contains(&self.landed, report)) {
            return Ok(Some(PublishedBatchArtifact {
                commit_sha: Some("landed-commit".to_string()),
                artifacts: reports
                    .iter()
                    .map(|report| Self::artifact(report, "landed-commit"))
                    .collect(),
            }));
        }
        Ok(None)
    }

    async fn publish_many(
        &self,
        reports: &[RenderedReport],
    ) -> Result<PublishedBatchArtifact, PublishError> {
        self.batches.fetch_add(1, Ordering::SeqCst);
        self.written.fetch_add(reports.len(), Ordering::SeqCst);
        Ok(PublishedBatchArtifact {
            commit_sha: Some("batch-commit".to_string()),
            artifacts: reports
                .iter()
                .map(|report| Self::artifact(report, "batch-commit"))
                .collect(),
        })
    }
}

async fn set_category(pool: &SqlitePool, id: i64, category: &str) {
    sqlx::query("UPDATE publish_records SET category_key = ? WHERE id = ?")
        .bind(category)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

fn scripted_flow(pool: SqlitePool, target: Arc<ScriptedTarget>) -> PublishFlow {
    let mut app = app_config(RetentionPolicy::Always, 1);
    app.retry.publish_max_attempts = 1;
    PublishFlow::new(Arc::new(publish_deps(
        pool,
        Arc::new(app),
        Arc::new(LocalFsTarget::new(std::env::temp_dir())),
        Some(target),
    )))
}

/// In a batch every recovering record is checked on its own: a landed one is
/// recorded from its receipt, one whose check fails is deferred, and only
/// the records not recovering (or confirmed absent) are written.
#[tokio::test]
async fn batch_checks_each_unverified_record_on_its_own_before_writing() {
    let (_dir, pool) = make_test_pool().await;
    let landed = seed_stored_local(&pool).await;
    let failing = seed_stored_local(&pool).await;
    let absent = seed_stored_local(&pool).await;
    let fresh = seed_stored_local(&pool).await;
    for (id, category) in [
        (landed, "landedcat"),
        (failing, "failingcat"),
        (absent, "absentcat"),
        (fresh, "freshcat"),
    ] {
        set_category(&pool, id, category).await;
    }
    // Recorded at their own paths (rows marked before migration 0010, with
    // no recorded path, would hold every path of the target: R5-5).
    for (id, path) in [
        (landed, "dest/landedcat.md"),
        (failing, "dest/failingcat.md"),
        (absent, "dest/absentcat.md"),
    ] {
        record_unverified_write(&pool, id, path, SCRIPTED_BLOB).await;
    }
    let target = Arc::new(ScriptedTarget {
        landed: vec!["landedcat"],
        failing: vec!["failingcat"],
        written: AtomicUsize::new(0),
        batches: AtomicUsize::new(0),
    });
    let flow = scripted_flow(pool.clone(), target.clone());

    let outcome = flow
        .publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![
                batch_item(landed, "Landed"),
                batch_item(failing, "Failing"),
                batch_item(absent, "Absent"),
                batch_item(fresh, "Fresh"),
            ],
        })
        .await;

    let status = |id: i64| {
        outcome
            .items
            .iter()
            .find(|item| item.publish_record_id == id)
            .unwrap()
            .clone()
    };
    assert_eq!(status(landed).status, PublishRemoteStatus::PublishedRemote);
    assert_eq!(status(landed).commit_sha.as_deref(), Some("landed-commit"));
    assert!(
        matches!(&status(failing).status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        status(failing).status
    );
    assert_kept_and_refunded(&pool, failing).await;
    for id in [absent, fresh] {
        assert_eq!(status(id).status, PublishRemoteStatus::PublishedRemote);
        assert_eq!(status(id).commit_sha.as_deref(), Some("batch-commit"));
    }
    assert_eq!(target.batches.load(Ordering::SeqCst), 1);
    assert_eq!(
        target.written.load(Ordering::SeqCst),
        2,
        "only the absent and the fresh record are written"
    );
}

// === a retryable failure before the check also defers ===

struct StalledPublishStart;

#[async_trait]
impl rss_ai_news_storage::RunEventRepository for StalledPublishStart {
    async fn insert(
        &self,
        event: &rss_ai_news_storage::NewRunEvent,
    ) -> Result<i64, rss_ai_news_storage::StorageError> {
        if event.event_kind == "publish_started" {
            std::future::pending().await
        } else {
            Ok(1)
        }
    }
}

/// The preparation of a recovering record runs out of time before the check
/// could run: on the last budget this must not fold the record to `failed`
/// (nor drop its recovery mark), because its earlier write may have landed.
#[tokio::test]
async fn unverified_record_whose_preparation_times_out_is_deferred() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    mark_unverified(&pool, id).await;
    let target = Arc::new(ScriptedTarget {
        landed: vec![],
        failing: vec![],
        written: AtomicUsize::new(0),
        batches: AtomicUsize::new(0),
    });
    let mut app = app_config(RetentionPolicy::Always, 1);
    app.lease.publish_duration_seconds = 1;
    app.retry.publish_max_attempts = 1;
    let mut deps = publish_deps(
        pool.clone(),
        Arc::new(app),
        Arc::new(LocalFsTarget::new(std::env::temp_dir())),
        Some(target.clone()),
    );
    deps.event_repo = Arc::new(StalledPublishStart);
    let flow = PublishFlow::new(Arc::new(deps));

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        flow.publish_remote_record(id, remote_opts()),
    )
    .await
    .expect("bounded by the lease");

    assert!(
        matches!(&outcome.status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        outcome.status
    );
    assert_kept_and_refunded(&pool, id).await;
    assert_eq!(target.written.load(Ordering::SeqCst), 0);
}

// === R5-1: the destination holds the report, its receipt is not recorded ===

/// The real repository, except that the first `failures` terminal advances
/// fail with `error()` before touching the database — the receipt of a
/// report the destination already holds is not recorded.
struct UnrecordedReceipts {
    inner: rss_ai_news_storage::PublishRecordRepo,
    failures: AtomicUsize,
    error: fn() -> StorageError,
    /// Another worker takes this record over right before the send
    /// authorisation (its lease owner changes), which then finds the lease
    /// lost.
    lose_lease_of: Option<(SqlitePool, i64)>,
    /// R5: the send authorisation commits, then its outcome is lost (this
    /// storage error is returned).
    fail_after_authorize: Option<fn() -> StorageError>,
    /// B1: listing the settle candidates fails.
    fail_settle_list: bool,
}

impl UnrecordedReceipts {
    fn new(pool: &SqlitePool, failures: usize, error: fn() -> StorageError) -> Arc<Self> {
        Arc::new(Self {
            inner: rss_ai_news_storage::PublishRecordRepo::new(pool.clone()),
            failures: AtomicUsize::new(failures),
            error,
            lose_lease_of: None,
            fail_after_authorize: None,
            fail_settle_list: false,
        })
    }

    fn failing_after_authorize(pool: &SqlitePool, error: fn() -> StorageError) -> Arc<Self> {
        Arc::new(Self {
            inner: rss_ai_news_storage::PublishRecordRepo::new(pool.clone()),
            failures: AtomicUsize::new(0),
            error: db_unavailable,
            lose_lease_of: None,
            fail_after_authorize: Some(error),
            fail_settle_list: false,
        })
    }

    fn failing_settle_list(pool: &SqlitePool) -> Arc<Self> {
        Arc::new(Self {
            inner: rss_ai_news_storage::PublishRecordRepo::new(pool.clone()),
            failures: AtomicUsize::new(0),
            error: db_unavailable,
            lose_lease_of: None,
            fail_after_authorize: None,
            fail_settle_list: true,
        })
    }

    fn losing_lease_of(pool: &SqlitePool, id: i64) -> Arc<Self> {
        Arc::new(Self {
            inner: rss_ai_news_storage::PublishRecordRepo::new(pool.clone()),
            failures: AtomicUsize::new(0),
            error: db_unavailable,
            lose_lease_of: Some((pool.clone(), id)),
            fail_after_authorize: None,
            fail_settle_list: false,
        })
    }
}

fn db_unavailable() -> StorageError {
    StorageError::Unavailable("injected: receipt write lost".to_string())
}

fn db_corruption() -> StorageError {
    StorageError::Corruption("injected: receipt write rejected".to_string())
}

#[async_trait]
impl PublishRecordRepository for UnrecordedReceipts {
    async fn lock_local_install(
        &self,
        id: i64,
        temp: &str,
        path: &str,
    ) -> Result<rss_ai_news_storage::LocalInstallDecision, StorageError> {
        self.inner.lock_local_install(id, temp, path).await
    }
    async fn find_remote_destination_holder_exact(
        &self,
        member: &WriteAuthorization<'_>,
    ) -> Result<Option<i64>, StorageError> {
        self.inner
            .find_remote_destination_holder_exact(member)
            .await
    }
    async fn create_if_new_with_inputs(
        &self,
        item: &NewPublishRecord,
        inputs: &str,
    ) -> Result<Option<i64>, StorageError> {
        self.inner.create_if_new_with_inputs(item, inputs).await
    }
    async fn frozen_inputs(&self, id: i64) -> Result<Option<String>, StorageError> {
        self.inner.frozen_inputs(id).await
    }
    async fn rendered_artifact(
        &self,
        id: i64,
    ) -> Result<Option<rss_ai_news_storage::StoredRenderArtifact>, StorageError> {
        self.inner.rendered_artifact(id).await
    }
    async fn rendered_artifact_metadata(
        &self,
        id: i64,
    ) -> Result<Option<rss_ai_news_storage::StoredRenderArtifactMetadata>, StorageError> {
        self.inner.rendered_artifact_metadata(id).await
    }
    async fn commit_rendered_artifact(
        &self,
        id: i64,
        owner: &str,
        now: OffsetDateTime,
        artifact: &rss_ai_news_storage::NewRenderArtifact<'_>,
    ) -> Result<bool, StorageError> {
        self.inner
            .commit_rendered_artifact(id, owner, now, artifact)
            .await
    }
    async fn commit_local_store_exact(
        &self,
        commit: &LocalStoreCommit<'_>,
    ) -> Result<LocalStoreOutcome, StorageError> {
        self.inner.commit_local_store_exact(commit).await
    }
    async fn authorize_remote_write_exact(
        &self,
        owner: &str,
        members: &[WriteAuthorization<'_>],
        now: OffsetDateTime,
    ) -> Result<AuthorizeOutcome, StorageError> {
        self.inner
            .authorize_remote_write_exact(owner, members, now)
            .await
    }
    async fn create_if_new(&self, item: &NewPublishRecord) -> Result<Option<i64>, StorageError> {
        self.inner.create_if_new(item).await
    }
    async fn find_by_id(&self, id: i64) -> Result<Option<PublishRecord>, StorageError> {
        self.inner.find_by_id(id).await
    }
    async fn find_by_idempotency_key(
        &self,
        key: &str,
    ) -> Result<Option<PublishRecord>, StorageError> {
        self.inner.find_by_idempotency_key(key).await
    }
    async fn claim_pending_for_freeze(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        self.inner.claim_pending_for_freeze(request).await
    }
    async fn claim_pending_for_freeze_in_category(
        &self,
        request: &ClaimRequest,
        category_key: &str,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        self.inner
            .claim_pending_for_freeze_in_category(request, category_key)
            .await
    }
    async fn claim_frozen_for_render(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        self.inner.claim_frozen_for_render(request).await
    }
    async fn claim_rendered_for_local_store(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        self.inner.claim_rendered_for_local_store(request).await
    }
    async fn claim_local_for_remote_publish(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        self.inner.claim_local_for_remote_publish(request).await
    }
    async fn claim_publish_by_ids(
        &self,
        request: &ClaimRequest,
        state: PublishState,
        ids: &[i64],
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        self.inner.claim_publish_by_ids(request, state, ids).await
    }
    async fn claim_pending_for_freeze_by_id_in_category(
        &self,
        request: &ClaimRequest,
        id: i64,
        category_key: &str,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        self.inner
            .claim_pending_for_freeze_by_id_in_category(request, id, category_key)
            .await
    }
    async fn claim_local_for_remote_publish_by_ids(
        &self,
        request: &ClaimRequest,
        ids: &[i64],
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        self.inner
            .claim_local_for_remote_publish_by_ids(request, ids)
            .await
    }
    async fn release_advance(
        &self,
        id: i64,
        owner: &str,
        from: PublishState,
        to: PublishState,
        timestamp_field: PublishTimestampField,
        now: OffsetDateTime,
        extras: PublishAdvanceExtras,
    ) -> Result<bool, StorageError> {
        self.inner
            .release_advance(id, owner, from, to, timestamp_field, now, extras)
            .await
    }
    async fn release_retryable_failure_until(
        &self,
        id: i64,
        owner: &str,
        error: &str,
        kind: &str,
        max_attempts: u32,
        retry_not_before: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> Result<ReleaseFailureOutcome, StorageError> {
        self.inner
            .release_retryable_failure_until(
                id,
                owner,
                error,
                kind,
                max_attempts,
                retry_not_before,
                now,
            )
            .await
    }
    async fn release_empty_snapshot(
        &self,
        id: i64,
        owner: &str,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError> {
        self.inner.release_empty_snapshot(id, owner, now).await
    }
    async fn release_freeze_conflict(
        &self,
        id: i64,
        owner: &str,
        error: &str,
        kind: &str,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError> {
        self.inner
            .release_freeze_conflict(id, owner, error, kind, now)
            .await
    }
    async fn release_ownership_conflict(
        &self,
        id: i64,
        owner: &str,
        state: PublishState,
        error: &str,
        kind: &str,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError> {
        self.inner
            .release_ownership_conflict(id, owner, state, error, kind, now)
            .await
    }
    async fn release_deferred_retry(
        &self,
        id: i64,
        owner: &str,
        state: PublishState,
        error: &str,
        kind: &str,
        retry_not_before: Option<OffsetDateTime>,
        unverified_write: UnverifiedWriteUpdate<'_>,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError> {
        self.inner
            .release_deferred_retry(
                id,
                owner,
                state,
                error,
                kind,
                retry_not_before,
                unverified_write,
                now,
            )
            .await
    }
    async fn release_permanent_failure(
        &self,
        id: i64,
        owner: &str,
        error: &str,
        kind: &str,
        unverified_write: UnverifiedWriteUpdate<'_>,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError> {
        self.inner
            .release_permanent_failure(id, owner, error, kind, unverified_write, now)
            .await
    }
    async fn authorize_remote_write(
        &self,
        owner: &str,
        members: &[WriteAuthorization<'_>],
        now: OffsetDateTime,
    ) -> Result<AuthorizeOutcome, StorageError> {
        if let Some((pool, id)) = &self.lose_lease_of
            && members.iter().any(|member| member.id == *id)
        {
            sqlx::query("UPDATE publish_records SET lease_owner = 'another-worker' WHERE id = ?")
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
        }
        let outcome = self
            .inner
            .authorize_remote_write(owner, members, now)
            .await?;
        if let Some(error) = self.fail_after_authorize {
            return Err(error());
        }
        Ok(outcome)
    }
    async fn find_remote_destination_holder(
        &self,
        member: &WriteAuthorization<'_>,
    ) -> Result<Option<i64>, StorageError> {
        self.inner.find_remote_destination_holder(member).await
    }
    async fn list_settle_candidates(
        &self,
        scope: &SettleScope<'_>,
        limit: u32,
    ) -> Result<Vec<SettleCandidate>, StorageError> {
        if self.fail_settle_list {
            return Err(StorageError::Unavailable(
                "injected: settle list failed".to_string(),
            ));
        }
        self.inner.list_settle_candidates(scope, limit).await
    }
    async fn list_settle_legacy(
        &self,
        scope: &SettleScope<'_>,
        after_id: i64,
        limit: u32,
    ) -> Result<Vec<SettleCandidate>, StorageError> {
        self.inner.list_settle_legacy(scope, after_id, limit).await
    }
    async fn count_settle_legacy(
        &self,
        scope: &SettleScope<'_>,
        after_id: i64,
    ) -> Result<u64, StorageError> {
        self.inner.count_settle_legacy(scope, after_id).await
    }
    async fn list_settle_skipped(
        &self,
        scope: &SettleScope<'_>,
        limit: u32,
    ) -> Result<Vec<SettleCandidate>, StorageError> {
        self.inner.list_settle_skipped(scope, limit).await
    }
    async fn commit_local_store(
        &self,
        commit: &LocalStoreCommit<'_>,
    ) -> Result<LocalStoreOutcome, StorageError> {
        self.inner.commit_local_store(commit).await
    }
    async fn list_pending_renames(
        &self,
        committed_before: OffsetDateTime,
        limit: u32,
    ) -> Result<Vec<PendingRename>, StorageError> {
        self.inner
            .list_pending_renames(committed_before, limit)
            .await
    }
    async fn clear_pending_rename(&self, id: i64, temp_path: &str) -> Result<bool, StorageError> {
        self.inner.clear_pending_rename(id, temp_path).await
    }
    async fn list_all_pending_renames(
        &self,
    ) -> Result<Vec<rss_ai_news_storage::RecordedPendingRename>, StorageError> {
        self.inner.list_all_pending_renames().await
    }
    async fn count_pending_renames(
        &self,
        committed_before: OffsetDateTime,
    ) -> Result<u64, StorageError> {
        self.inner.count_pending_renames(committed_before).await
    }
    async fn list_failed_unknown(
        &self,
        category_key: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<Vec<FailedUnknownRecord>, StorageError> {
        self.inner.list_failed_unknown(category_key, now).await
    }
    async fn confirm_settle_found(
        &self,
        confirmation: &SettleConfirmation<'_>,
    ) -> Result<ConfirmFoundOutcome, StorageError> {
        self.inner.confirm_settle_found(confirmation).await
    }
    async fn settle_found(
        &self,
        id: i64,
        category_key: &str,
        receipt: &PublishAdvanceExtras,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError> {
        self.inner
            .settle_found(id, category_key, receipt, now)
            .await
    }
    async fn confirm_settle_absent(
        &self,
        absent: &rss_ai_news_storage::AbsentConfirmation<'_>,
    ) -> Result<bool, StorageError> {
        self.inner.confirm_settle_absent(absent).await
    }
    async fn touch_settle_attempt(
        &self,
        id: i64,
        now: OffsetDateTime,
        retry_not_before: Option<OffsetDateTime>,
    ) -> Result<bool, StorageError> {
        self.inner
            .touch_settle_attempt(id, now, retry_not_before)
            .await
    }
    async fn release_retryable_failure_keeping_mark(
        &self,
        id: i64,
        owner: &str,
        error: &str,
        kind: &str,
        max_attempts: u32,
        retry_not_before: Option<OffsetDateTime>,
        unverified_write: UnverifiedWriteUpdate<'_>,
        now: OffsetDateTime,
    ) -> Result<ReleaseFailureOutcome, StorageError> {
        self.inner
            .release_retryable_failure_keeping_mark(
                id,
                owner,
                error,
                kind,
                max_attempts,
                retry_not_before,
                unverified_write,
                now,
            )
            .await
    }
    async fn reclaim_expired_leases(&self, now: OffsetDateTime) -> Result<u64, StorageError> {
        self.inner.reclaim_expired_leases(now).await
    }
    async fn retire_stale_snapshots(
        &self,
        category: &str,
        timezone: &str,
        today: &str,
        cutoff: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Result<Vec<i64>, StorageError> {
        self.inner
            .retire_stale_snapshots(category, timezone, today, cutoff, now)
            .await
    }
    async fn terminalize_exhausted(
        &self,
        max_attempts: u32,
        now: OffsetDateTime,
    ) -> Result<u64, StorageError> {
        self.inner.terminalize_exhausted(max_attempts, now).await
    }
    async fn release_terminal_advance_with_articles(
        &self,
        id: i64,
        owner: &str,
        from: PublishState,
        to: PublishState,
        timestamp_field: PublishTimestampField,
        promote_article_ids: Vec<i64>,
        extras: PublishAdvanceExtras,
        now: OffsetDateTime,
    ) -> Result<TerminalAdvanceOutcome, StorageError> {
        if self
            .failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err((self.error)());
        }
        self.inner
            .release_terminal_advance_with_articles(
                id,
                owner,
                from,
                to,
                timestamp_field,
                promote_article_ids,
                extras,
                now,
            )
            .await
    }
}

fn flow_with_repo(
    pool: SqlitePool,
    target: Arc<dyn PublishTarget>,
    repo: Arc<UnrecordedReceipts>,
) -> PublishFlow {
    let mut app = app_config(RetentionPolicy::Always, 1);
    app.retry.publish_max_attempts = 1;
    let mut deps = publish_deps(
        pool,
        Arc::new(app),
        Arc::new(LocalFsTarget::new(std::env::temp_dir())),
        Some(target),
    );
    deps.publish_record_repo = repo;
    PublishFlow::new(Arc::new(deps))
}

/// Anything still leased is past its lease, so the next run's maintenance
/// reclaims it and sweeps it if its stage budget is spent — the reviewer's
/// path to `failed`.
async fn expire_leases(pool: &SqlitePool) {
    sqlx::query(
        "UPDATE publish_records SET lease_expires_at = '2000-01-01T00:00:00.000Z' \
         WHERE lease_owner IS NOT NULL",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// HEAD (`landed-commit`) holds `blob_sha` at every contents path.
async fn mount_head_holding(server: &MockServer, blob_sha: String) {
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "landed-commit" }
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "type": "file",
            "sha": blob_sha,
        })))
        .mount(server)
        .await;
}

async fn last_publish_failed(pool: &SqlitePool) -> serde_json::Value {
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT context_json FROM run_events WHERE event_kind = 'publish_failed' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    serde_json::from_str(events.last().expect("a publish_failed event")).unwrap()
}

async fn assert_published_without_a_write(
    server: &MockServer,
    pool: &SqlitePool,
    id: i64,
    outcome: &rss_ai_news_runtime::PublishRemoteOutcome,
) {
    assert_eq!(outcome.status, PublishRemoteStatus::PublishedRemote);
    assert_eq!(outcome.commit_sha.as_deref(), Some("landed-commit"));
    assert_eq!(non_get_requests(server).await, Vec::<String>::new());
    let (state, _, stage, kind, lease) = record_row(pool, id).await;
    assert_eq!(
        (state.as_str(), stage, kind, lease),
        ("published_remote", 0, None, None)
    );
    assert!(
        article_states(pool, id)
            .await
            .iter()
            .all(|state| state == "published")
    );
}

/// The reviewer's sequence (R5-1): a recovering record on its last budget
/// finds its report at HEAD, but recording the receipt hits a retryable
/// database error. It must not stay leased (to be reclaimed and swept to
/// `failed`, releasing articles GitHub already shows): it is deferred with
/// its recovery mark, and the next run records the receipt without a write.
#[tokio::test]
async fn recovered_receipt_not_recorded_is_deferred_and_recorded_next_run() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let target = Recording::new(&server.uri());
    let repo = UnrecordedReceipts::new(&pool, 1, db_unavailable);
    let flow = flow_with_repo(pool.clone(), target.clone(), repo.clone());
    first_attempt_left_unverified(&server, &flow, id).await;
    assert_kept_and_refunded(&pool, id).await;

    server.reset().await;
    mount_head_holding(&server, target.last_blob_sha()).await;
    let second = flow.publish_remote_record(id, remote_opts()).await;

    assert!(
        matches!(&second.status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        second.status
    );
    assert_eq!(repo.failures.load(Ordering::SeqCst), 0, "the advance ran");
    assert_kept_and_refunded(&pool, id).await;
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());
    let event = last_publish_failed(&pool).await;
    assert_eq!(event["error_kind"], UNVERIFIED);
    assert_eq!(event["cause_kind"], "db_unavailable");
    assert_eq!(event["attempt_refunded"], true);

    expire_leases(&pool).await;
    server.reset().await;
    mount_head_holding(&server, target.last_blob_sha()).await;
    let third = flow.publish_remote_record(id, remote_opts()).await;
    assert_published_without_a_write(&server, &pool, id, &third).await;
}

/// The same after a normal write that succeeded: GitHub holds the report,
/// the receipt write fails — retryable or not — and the record is deferred
/// for recovery instead of left leased; the next run records the receipt
/// from HEAD without writing again.
#[tokio::test]
async fn written_receipt_not_recorded_is_deferred_and_recorded_next_run() {
    type InjectedError = fn() -> StorageError;
    let cases: [(InjectedError, &str); 2] = [
        (db_unavailable, "db_unavailable"),
        (db_corruption, "corruption"),
    ];
    for (error, cause_kind) in cases {
        let (_dir, pool) = make_test_pool().await;
        let id = seed_stored_local(&pool).await;
        let server = MockServer::start().await;
        let target = Recording::new(&server.uri());
        let repo = UnrecordedReceipts::new(&pool, 1, error);
        let flow = flow_with_repo(pool.clone(), target.clone(), repo);
        Mock::given(method("GET"))
            .and(path_regex("^/repos/owner/repo/contents/"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(serde_json::json!({"message": "Not Found"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "content": { "sha": "file-sha" },
                "commit": { "sha": "written-commit" }
            })))
            .mount(&server)
            .await;
        let first = flow.publish_remote_record(id, remote_opts()).await;

        assert!(
            matches!(&first.status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
            "{cause_kind}: {:?}",
            first.status
        );
        assert_kept_and_refunded(&pool, id).await;
        assert_eq!(last_publish_failed(&pool).await["cause_kind"], cause_kind);

        expire_leases(&pool).await;
        server.reset().await;
        mount_head_holding(&server, target.last_blob_sha()).await;
        let second = flow.publish_remote_record(id, remote_opts()).await;
        assert_published_without_a_write(&server, &pool, id, &second).await;
    }
}

/// In a batch only the record whose receipt was not recorded is deferred;
/// the others are published, and the next batch records the deferred one
/// from HEAD without writing it again.
#[tokio::test]
async fn batch_receipt_not_recorded_defers_only_that_record() {
    let (_dir, pool) = make_test_pool().await;
    let first = seed_stored_local(&pool).await;
    let second = seed_stored_local(&pool).await;
    set_category(&pool, first, "firstcat").await;
    set_category(&pool, second, "secondcat").await;
    let repo = UnrecordedReceipts::new(&pool, 1, db_unavailable);
    let writer = Arc::new(ScriptedTarget {
        landed: vec![],
        failing: vec![],
        written: AtomicUsize::new(0),
        batches: AtomicUsize::new(0),
    });
    let flow = flow_with_repo(pool.clone(), writer.clone(), repo.clone());
    let items = || PublishRemoteBatchOptions {
        items: vec![batch_item(first, "First"), batch_item(second, "Second")],
    };
    let status = |outcome: &rss_ai_news_runtime::PublishRemoteBatchOutcome, id: i64| {
        outcome
            .items
            .iter()
            .find(|item| item.publish_record_id == id)
            .unwrap()
            .status
            .clone()
    };

    // R9 Q12: the full input id sequence, before any member is looked up.
    let ids = |outcome: &rss_ai_news_runtime::PublishRemoteBatchOutcome| {
        outcome
            .items
            .iter()
            .map(|item| item.publish_record_id)
            .collect::<Vec<_>>()
    };

    let outcome = flow.publish_remote_batch(items()).await;

    assert_eq!(ids(&outcome), vec![first, second]);
    assert!(
        matches!(&status(&outcome, first), PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        status(&outcome, first)
    );
    assert_kept_and_refunded(&pool, first).await;
    assert_eq!(
        status(&outcome, second),
        PublishRemoteStatus::PublishedRemote
    );
    assert_eq!(writer.written.load(Ordering::SeqCst), 2);

    expire_leases(&pool).await;
    let landed = Arc::new(ScriptedTarget {
        landed: vec!["firstcat"],
        failing: vec![],
        written: AtomicUsize::new(0),
        batches: AtomicUsize::new(0),
    });
    let flow = flow_with_repo(pool.clone(), landed.clone(), repo);
    let rerun = flow.publish_remote_batch(items()).await;

    assert_eq!(ids(&rerun), vec![first, second]);
    assert_eq!(status(&rerun, first), PublishRemoteStatus::PublishedRemote);
    assert_eq!(landed.written.load(Ordering::SeqCst), 0, "no write again");
    for id in [first, second] {
        let (state, _, _, kind, _) = record_row(&pool, id).await;
        assert_eq!((state.as_str(), kind), ("published_remote", None), "{id}");
    }
}

// === R5-2: recovery checks the recorded write, not the current paths ===

/// `(unverified_write_path, unverified_write_blob_shas)`.
async fn recorded_write(pool: &SqlitePool, id: i64) -> (Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT unverified_write_path, unverified_write_blob_shas FROM publish_records \
         WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// HEAD (`landed-commit`) holds `blob_sha` under `reports/` only; the same
/// report under `archive/` is absent.
async fn mount_head_holding_only_at(server: &MockServer, recorded_path: &str, blob_sha: String) {
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "landed-commit" }
        })))
        .mount(server)
        .await;
    // Exactly the recorded path at the fixed commit; every other path is
    // absent (another file name under `reports/` included).
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/repo/contents/{recorded_path}")))
        .and(query_param("ref", "landed-commit"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "type": "file",
            "sha": blob_sha,
        })))
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"})),
        )
        .with_priority(10)
        .mount(server)
        .await;
}

/// [`remote_opts`] with another title: the report renders to other bytes,
/// so only the recorded blob id — not this render's — can match.
fn retitled_opts() -> PublishRemoteOptions {
    PublishRemoteOptions {
        report_title: "Daily AI, retitled".to_string(),
        ..remote_opts()
    }
}

async fn contents_paths(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|request| request.url.path().to_string())
        .filter(|path| path.starts_with("/repos/owner/repo/contents/"))
        .collect()
}

/// The reviewer's sequence (R5-2): the write under `reports/` is ambiguous
/// and its check fails; `github_path_prefix` then changes to `archive`. The
/// recovery must look for the recorded blob under `reports/` — where the
/// write went — find it there and record that receipt, never confirm the
/// report "absent" under `archive/` and write it a second time.
#[tokio::test]
async fn recovery_after_a_prefix_change_checks_the_recorded_path_and_writes_nothing() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let before = Recording::new(&server.uri());
    first_attempt_left_unverified(&server, &github_flow(pool.clone(), before.clone()), id).await;
    assert_kept_and_refunded(&pool, id).await;
    let (path, blob_sha) = recorded_write(&pool, id).await;
    let path = path.expect("the ambiguous write's path is recorded");
    assert!(path.starts_with("reports/"), "{path}");
    assert_eq!(blob_sha.as_deref(), Some(before.last_blob_sha().as_str()));

    // The prefix changes; the next check fails again: the record keeps the
    // write it inherited.
    let after = Recording::with_prefix(&server.uri(), "archive");
    let flow = github_flow(pool.clone(), after.clone());
    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(503).set_body_json(serde_json::json!({"message": "unavailable"})),
        )
        .mount(&server)
        .await;
    let second = flow.publish_remote_record(id, remote_opts()).await;
    assert!(
        matches!(&second.status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        second.status
    );
    assert_kept_and_refunded(&pool, id).await;
    assert_eq!(
        recorded_write(&pool, id).await,
        (Some(path.clone()), blob_sha.clone()),
        "kept"
    );

    // HEAD holds the report under the old prefix only.
    server.reset().await;
    mount_head_holding_only_at(&server, &path, blob_sha.clone().unwrap()).await;
    let third = flow.publish_remote_record(id, retitled_opts()).await;

    assert_eq!(third.status, PublishRemoteStatus::PublishedRemote);
    assert_eq!(third.commit_sha.as_deref(), Some("landed-commit"));
    assert_eq!(
        third.remote_target,
        Some(format!("github://owner/repo/main/{path}"))
    );
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());
    let looked_up = contents_paths(&server).await;
    assert!(
        !looked_up.is_empty() && looked_up.iter().all(|p| p.contains("/contents/reports/")),
        "only the recorded path is looked up: {looked_up:?}"
    );
    let (state, _, _, kind, _) = record_row(&pool, id).await;
    assert_eq!((state.as_str(), kind), ("published_remote", None));
    assert_eq!(recorded_write(&pool, id).await, (None, None), "cleared");
}

/// R5-1 meets R5-2: a write under `reports/` succeeds but its receipt is not
/// recorded; after the prefix changes to `archive`, the next run finds the
/// recorded blob under `reports/` and records it without writing.
#[tokio::test]
async fn unrecorded_receipt_is_found_at_its_recorded_path_after_a_prefix_change() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let before = Recording::new(&server.uri());
    let repo = UnrecordedReceipts::new(&pool, 1, db_unavailable);
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "content": { "sha": "file-sha" },
            "commit": { "sha": "written-commit" }
        })))
        .mount(&server)
        .await;
    let first = flow_with_repo(pool.clone(), before.clone(), repo.clone())
        .publish_remote_record(id, remote_opts())
        .await;
    assert!(
        matches!(&first.status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        first.status
    );
    assert_kept_and_refunded(&pool, id).await;
    let (path, blob_sha) = recorded_write(&pool, id).await;
    let path = path.expect("the receipt's path is recorded");
    assert!(path.starts_with("reports/"), "{path}");
    assert_eq!(blob_sha.as_deref(), Some(before.last_blob_sha().as_str()));

    let after = Recording::with_prefix(&server.uri(), "archive");
    server.reset().await;
    mount_head_holding_only_at(&server, &path, blob_sha.unwrap()).await;
    let second = flow_with_repo(pool.clone(), after, repo)
        .publish_remote_record(id, retitled_opts())
        .await;

    assert_eq!(second.status, PublishRemoteStatus::PublishedRemote);
    assert_eq!(
        second.remote_target,
        Some(format!("github://owner/repo/main/{path}"))
    );
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());
}

/// Recorded write for `id`: recovery mark plus `(path, blob_sha)`.
async fn record_unverified_write(pool: &SqlitePool, id: i64, path: &str, blob_sha: &str) {
    mark_unverified(pool, id).await;
    sqlx::query(
        "UPDATE publish_records SET unverified_write_path = ?, unverified_write_blob_shas = ? \
         WHERE id = ?",
    )
    .bind(path)
    .bind(blob_sha)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

fn scripted(landed: Vec<&'static str>) -> Arc<ScriptedTarget> {
    Arc::new(ScriptedTarget {
        landed,
        failing: vec![],
        written: AtomicUsize::new(0),
        batches: AtomicUsize::new(0),
    })
}

/// In a batch each recovering record is checked against its own recorded
/// write (path and blob): the landed one is recorded at its recorded path
/// without a write; one confirmed absent at a path this batch would not
/// write is held (R5-4); one confirmed absent at the path it would write is
/// written with the batch, next to a fresh record. A recorded write under
/// the right path but with another blob id is not "landed".
#[tokio::test]
async fn batch_recovery_checks_each_recorded_write() {
    let (_dir, pool) = make_test_pool().await;
    let landed = seed_stored_local(&pool).await;
    let moved = seed_stored_local(&pool).await;
    let same = seed_stored_local(&pool).await;
    let fresh = seed_stored_local(&pool).await;
    for (id, category) in [
        (landed, "landedcat"),
        (moved, "movedcat"),
        (same, "samecat"),
        (fresh, "freshcat"),
    ] {
        set_category(&pool, id, category).await;
    }
    record_unverified_write(&pool, landed, "old-prefix/landedcat.md", SCRIPTED_BLOB).await;
    // Landed by name, but recorded with another blob: absent, and moved.
    record_unverified_write(&pool, moved, "old-prefix/landedcat-moved.md", OTHER_BLOB).await;
    record_unverified_write(&pool, same, "dest/samecat.md", SCRIPTED_BLOB).await;
    // `find_published` would find none of them (no name matches the current
    // paths): only the recorded writes can say "landed".
    let target = scripted(vec!["old-prefix/landedcat"]);
    let flow = scripted_flow(pool.clone(), target.clone());

    let outcome = flow
        .publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![
                batch_item(landed, "Landed"),
                batch_item(moved, "Moved"),
                batch_item(same, "Same"),
                batch_item(fresh, "Fresh"),
            ],
        })
        .await;

    let item = |id: i64| {
        outcome
            .items
            .iter()
            .find(|item| item.publish_record_id == id)
            .unwrap()
            .clone()
    };
    assert_eq!(item(landed).status, PublishRemoteStatus::PublishedRemote);
    assert_eq!(item(landed).commit_sha.as_deref(), Some("landed-commit"));
    assert_eq!(
        item(landed).remote_target.as_deref(),
        Some("github://owner/repo/main/old-prefix/landedcat.md")
    );
    assert!(
        matches!(&item(moved).status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        item(moved).status
    );
    assert_kept_and_refunded(&pool, moved).await;
    assert_eq!(
        recorded_write(&pool, moved).await,
        (
            Some("old-prefix/landedcat-moved.md".to_string()),
            Some(OTHER_BLOB.to_string())
        ),
        "held with the write it inherited"
    );
    for id in [same, fresh] {
        assert_eq!(item(id).status, PublishRemoteStatus::PublishedRemote);
        assert_eq!(item(id).commit_sha.as_deref(), Some("batch-commit"));
    }
    assert_eq!(target.batches.load(Ordering::SeqCst), 1);
    assert_eq!(
        target.written.load(Ordering::SeqCst),
        2,
        "same and fresh only"
    );
}

/// R5-4 (single): the recovery check finds the recorded blob absent under
/// `reports/`, and the prefix is now `archive`. A request of the earlier
/// attempt may still land under `reports/`, so nothing is written: the
/// record keeps its mark and recorded write, and the event names both paths.
/// Once the old prefix is restored the same check leads to a normal write
/// at the recorded path.
#[tokio::test]
async fn recovery_confirmed_absent_at_a_changed_destination_holds_until_restored() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let before = Recording::new(&server.uri());
    first_attempt_left_unverified(&server, &github_flow(pool.clone(), before.clone()), id).await;
    let recorded = recorded_write(&pool, id).await;
    let recorded_path = recorded.0.clone().unwrap();

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "head-without-report" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"})),
        )
        .mount(&server)
        .await;
    let after = Recording::with_prefix(&server.uri(), "archive");
    let held = github_flow(pool.clone(), after)
        .publish_remote_record(id, remote_opts())
        .await;

    assert!(
        matches!(&held.status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        held.status
    );
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());
    assert_kept_and_refunded(&pool, id).await;
    assert_eq!(recorded_write(&pool, id).await, recorded, "kept");
    let event = last_publish_failed(&pool).await;
    assert_eq!(event["recorded_path"], recorded_path.as_str());
    assert!(
        event["current_path"]
            .as_str()
            .is_some_and(|current| current.starts_with("archive/")),
        "{event}"
    );

    // The old prefix is back: same destination, so the write goes out.
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "content": { "sha": "file-sha" },
            "commit": { "sha": "written-commit" }
        })))
        .mount(&server)
        .await;
    let restored = github_flow(pool.clone(), Recording::new(&server.uri()))
        .publish_remote_record(id, remote_opts())
        .await;
    assert_eq!(restored.status, PublishRemoteStatus::PublishedRemote);
    assert_eq!(restored.commit_sha.as_deref(), Some("written-commit"));
    assert_eq!(
        non_get_requests(&server).await,
        vec![format!("PUT /repos/owner/repo/contents/{recorded_path}")]
    );
}

/// The real target, except that after its write went out the call never
/// returns: the process "dies" between the write and recording its outcome.
struct DiesAfterWrite(Arc<Recording>);

#[async_trait]
impl PublishTarget for DiesAfterWrite {
    fn batch_is_atomic(&self) -> bool {
        self.0.batch_is_atomic()
    }

    async fn publish(&self, report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        self.0.publish(report).await.expect("the write lands");
        std::future::pending().await
    }

    async fn publish_guarded(
        &self,
        report: &RenderedReport,
        guard: &dyn WriteGuard,
    ) -> Result<PublishedArtifact, PublishError> {
        self.0
            .publish_guarded(report, guard)
            .await
            .expect("the write lands");
        std::future::pending().await
    }

    fn target_identity(&self) -> Option<String> {
        self.0.target_identity()
    }

    fn remote_blob(&self, report: &RenderedReport) -> Option<RemoteBlob> {
        self.0.remote_blob(report)
    }

    fn receipt_target(&self, path: &str) -> Option<String> {
        self.0.receipt_target(path)
    }
}

/// R5-3, the reviewer's crash sequence: a fresh record's PUT under
/// `reports/` lands, then the process dies before recording anything about
/// it; the prefix changes to `archive`. Because the write was recorded
/// before it was sent, the next run recovers at the recorded path — receipt,
/// no second write — instead of writing the report again under `archive/`.
#[tokio::test]
async fn crash_after_a_landed_write_recovers_at_the_recorded_path_after_a_prefix_change() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let before = Recording::new(&server.uri());
    let mut app = app_config(RetentionPolicy::Always, 1);
    // The crashed attempt is charged (its lease simply expires); a second
    // claim needs a second budget.
    app.retry.publish_max_attempts = 2;
    let app = Arc::new(app);
    let flow_with = |target: Arc<dyn PublishTarget>| {
        PublishFlow::new(Arc::new(publish_deps(
            pool.clone(),
            app.clone(),
            Arc::new(LocalFsTarget::new(std::env::temp_dir())),
            Some(target),
        )))
    };
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "content": { "sha": "file-sha" },
            "commit": { "sha": "landed-commit" }
        })))
        .mount(&server)
        .await;
    let crashed = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        flow_with(Arc::new(DiesAfterWrite(before.clone())))
            .publish_remote_record(id, remote_opts()),
    )
    .await;
    assert!(crashed.is_err(), "the attempt never finished");
    assert_eq!(non_get_requests(&server).await.len(), 1, "the PUT went out");
    let (path, blob_sha) = recorded_write(&pool, id).await;
    let path = path.expect("recorded before the write was sent");
    assert!(path.starts_with("reports/"), "{path}");
    assert_eq!(blob_sha.as_deref(), Some(before.last_blob_sha().as_str()));

    expire_leases(&pool).await;
    server.reset().await;
    mount_head_holding_only_at(&server, &path, blob_sha.unwrap()).await;
    let next = flow_with(Recording::with_prefix(&server.uri(), "archive"))
        .publish_remote_record(id, retitled_opts())
        .await;

    assert_eq!(next.status, PublishRemoteStatus::PublishedRemote);
    assert_eq!(next.commit_sha.as_deref(), Some("landed-commit"));
    assert_eq!(
        next.remote_target,
        Some(format!("github://owner/repo/main/{path}"))
    );
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());
}

/// Marks `id` published at `remote_target` (its snapshot's articles too).
async fn mark_published_at(pool: &SqlitePool, id: i64, remote_target: &str) {
    sqlx::query(
        "UPDATE publish_records SET state = 'published_remote', remote_target = ?, \
         commit_sha = 'other-commit' WHERE id = ?",
    )
    .bind(remote_target)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE articles SET state = 'published' WHERE id IN \
         (SELECT article_id FROM publish_items WHERE publish_record_id = ?)",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// R5-5, the reviewer's batch: after a prefix change one category's new
/// path is another category's old one. The recovering record is recorded
/// there; the other record's write to the same path is held — no write,
/// refunded, articles kept — in this batch and in every later run, while
/// the first record is published there. A record of the same category may
/// still write its own path.
#[tokio::test]
async fn write_to_a_path_another_category_holds_is_held() {
    let (_dir, pool) = make_test_pool().await;
    let old = seed_stored_local(&pool).await;
    let new = seed_stored_local(&pool).await;
    set_category(&pool, old, "oldcat").await;
    set_category(&pool, new, "newcat").await;
    // `old` went to `dest/newcat.md` — where `new` now writes.
    record_unverified_write(&pool, old, "dest/newcat.md", SCRIPTED_BLOB).await;
    let target = scripted(vec!["dest/newcat"]);
    let flow = scripted_flow(pool.clone(), target.clone());
    let items = |ids: &[(i64, &str)]| PublishRemoteBatchOptions {
        items: ids.iter().map(|(id, name)| batch_item(*id, name)).collect(),
    };

    let outcome = flow
        .publish_remote_batch(items(&[(new, "New"), (old, "Old")]))
        .await;

    let status = |outcome: &rss_ai_news_runtime::PublishRemoteBatchOutcome, id: i64| {
        outcome
            .items
            .iter()
            .find(|item| item.publish_record_id == id)
            .unwrap()
            .status
            .clone()
    };
    assert_eq!(status(&outcome, old), PublishRemoteStatus::PublishedRemote);
    assert!(
        matches!(&status(&outcome, new), PublishRemoteStatus::Failed { error_kind } if error_kind == "remote_path_conflict"),
        "{:?}",
        status(&outcome, new)
    );
    assert_eq!(
        target.written.load(Ordering::SeqCst),
        0,
        "nothing overwritten"
    );
    let (state, attempts, stage, kind, lease) = record_row(&pool, new).await;
    assert_eq!(
        (state.as_str(), attempts, stage, kind.as_deref(), lease),
        ("stored_local", 0, 0, Some("remote_path_conflict"), None)
    );
    let event = last_publish_failed(&pool).await;
    assert_eq!(event["holder_record_id"], old);
    assert_eq!(event["path"], "dest/newcat.md");

    // A later run, with only `new` in the batch: still held.
    let rerun = flow.publish_remote_batch(items(&[(new, "New")])).await;
    assert!(
        matches!(&status(&rerun, new), PublishRemoteStatus::Failed { error_kind } if error_kind == "remote_path_conflict"),
        "{:?}",
        status(&rerun, new)
    );
    assert_eq!(target.written.load(Ordering::SeqCst), 0);

    // The holder turns out to be of the same category (a rerun or `--force`
    // of the same report): the same final path is written over.
    set_category(&pool, old, "newcat").await;
    let same_category = flow.publish_remote_batch(items(&[(new, "New")])).await;
    assert_eq!(
        status(&same_category, new),
        PublishRemoteStatus::PublishedRemote
    );
    let written_at = same_category
        .items
        .iter()
        .find(|item| item.publish_record_id == new)
        .and_then(|item| item.remote_target.clone());
    assert_eq!(
        written_at.as_deref(),
        Some("github://owner/repo/main/dest/newcat.md"),
        "the held path itself"
    );
    assert_eq!(target.written.load(Ordering::SeqCst), 1);
}

/// R5-5 (single): a record published at the path this record would write,
/// in another category, holds the write; the real target names the path.
#[tokio::test]
async fn single_write_to_a_path_published_by_another_category_is_held() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let holder = seed_stored_local(&pool).await;
    set_category(&pool, holder, "othercat").await;
    let server = MockServer::start().await;
    let target = Recording::new(&server.uri());
    // Learn this record's final path from a write GitHub refuses (409).
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(409).set_body_json(serde_json::json!({"message": "Conflict"})),
        )
        .mount(&server)
        .await;
    let mut app = app_config(RetentionPolicy::Always, 1);
    app.retry.publish_max_attempts = 3;
    let flow = PublishFlow::new(Arc::new(publish_deps(
        pool.clone(),
        Arc::new(app),
        Arc::new(LocalFsTarget::new(std::env::temp_dir())),
        Some(target.clone()),
    )));
    let _ = flow.publish_remote_record(id, remote_opts()).await;
    let put = non_get_requests(&server).await;
    let final_path = put[0]
        .strip_prefix("PUT /repos/owner/repo/contents/")
        .unwrap()
        .to_string();
    mark_published_at(
        &pool,
        holder,
        &format!("github://owner/repo/main/{final_path}"),
    )
    .await;

    server.reset().await;
    let held = flow.publish_remote_record(id, remote_opts()).await;

    assert!(
        matches!(&held.status, PublishRemoteStatus::Failed { error_kind } if error_kind == "remote_path_conflict"),
        "{:?}",
        held.status
    );
    assert_eq!(
        server.received_requests().await.unwrap_or_default().len(),
        0,
        "no request at all"
    );
    let (state, _, stage, kind, lease) = record_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), stage, kind.as_deref(), lease),
        ("stored_local", 1, Some("remote_path_conflict"), None),
        "the 409 was charged, the hold refunded"
    );
}

/// A batch that repeats a record id is refused before any claim.
#[tokio::test]
async fn batch_with_a_repeated_record_id_claims_and_sends_nothing() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let target = scripted(vec![]);
    let flow = scripted_flow(pool.clone(), target.clone());

    let outcome = flow
        .publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![batch_item(id, "One"), batch_item(id, "Two")],
        })
        .await;

    assert_eq!(
        outcome
            .items
            .iter()
            .map(|item| item.publish_record_id)
            .collect::<Vec<_>>(),
        vec![id, id],
        "both inputs reported"
    );
    assert!(outcome.items.iter().all(|item| matches!(
        &item.status,
        PublishRemoteStatus::Failed { error_kind } if error_kind == "duplicate_publish_record"
    )));
    assert_eq!(target.written.load(Ordering::SeqCst), 0);
    let (state, attempts, _, _, lease) = record_row(&pool, id).await;
    assert_eq!((state.as_str(), attempts, lease), ("stored_local", 0, None));
}
// === R5-6 / R5-9: the mark survives; a takeover sends nothing ===

/// R5-6, the reviewer's sequence: a recovering record finds its recorded
/// write absent at the same path and goes to write again, but GitHub answers
/// the read before the PUT with a 429. The earlier request may still land, so
/// the mark and recorded path stay; after the prefix changes, the next run
/// holds instead of writing the report under `archive/`.
#[tokio::test]
async fn rate_limited_same_path_recovery_keeps_the_mark_and_later_holds() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let flow = github_flow(pool.clone(), Recording::new(&server.uri()));
    first_attempt_left_unverified(&server, &flow, id).await;
    let recorded = recorded_write(&pool, id).await;

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "head-without-report" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .and(query_param("ref", "head-without-report"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .and(query_param("ref", "main"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .set_body_json(serde_json::json!({"message": "API rate limit exceeded"})),
        )
        .mount(&server)
        .await;
    // This attempt renders other bytes (a template change): its own blob
    // differs from the one recorded at claim.
    let limited = flow.publish_remote_record(id, retitled_opts()).await;

    assert!(
        matches!(&limited.status, PublishRemoteStatus::Failed { error_kind } if error_kind == "github_rate_limit"),
        "{:?}",
        limited.status
    );
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());
    assert_kept_and_refunded(&pool, id).await;
    assert_eq!(
        recorded_write(&pool, id).await,
        recorded,
        "the write recorded at claim (path and blob) survives the rate limit"
    );
    let event = last_publish_failed(&pool).await;
    assert_eq!(event["error_kind"], "github_rate_limit");
    assert_eq!(event["recovery_mark_kept"], true);

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "head-without-report" }
        })))
        .mount(&server)
        .await;
    mount_absent_contents(&server).await;
    let held = github_flow(
        pool.clone(),
        Recording::with_prefix(&server.uri(), "archive"),
    )
    .publish_remote_record(id, remote_opts())
    .await;
    assert!(
        matches!(&held.status, PublishRemoteStatus::Failed { error_kind } if error_kind == UNVERIFIED),
        "{:?}",
        held.status
    );
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());

    // The earlier write lands late, with the bytes recorded at claim: it is
    // recognised at its recorded path and recorded, without a write.
    let (path, blob_sha) = recorded;
    let path = path.expect("recorded");
    server.reset().await;
    mount_head_holding_only_at(&server, &path, blob_sha.expect("recorded")).await;
    let landed = github_flow(
        pool.clone(),
        Recording::with_prefix(&server.uri(), "archive"),
    )
    .publish_remote_record(id, retitled_opts())
    .await;
    assert_eq!(landed.status, PublishRemoteStatus::PublishedRemote);
    assert_eq!(
        landed.remote_target,
        Some(format!("github://owner/repo/main/{path}"))
    );
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());
}

async fn mount_absent_contents(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"})),
        )
        .mount(server)
        .await;
}

/// The real target, except that another worker takes the record over (its
/// lease owner changes) after the read-only gate and before the target's own
/// reads — the reviewer's takeover window.
struct TakenOverBeforeWrite {
    inner: Arc<Recording>,
    pool: SqlitePool,
    id: i64,
}

#[async_trait]
impl PublishTarget for TakenOverBeforeWrite {
    fn batch_is_atomic(&self) -> bool {
        self.inner.batch_is_atomic()
    }

    async fn publish(&self, report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        self.inner.publish(report).await
    }

    async fn publish_guarded(
        &self,
        report: &RenderedReport,
        guard: &dyn WriteGuard,
    ) -> Result<PublishedArtifact, PublishError> {
        sqlx::query("UPDATE publish_records SET lease_owner = 'another-worker' WHERE id = ?")
            .bind(self.id)
            .execute(&self.pool)
            .await
            .unwrap();
        self.inner.publish_guarded(report, guard).await
    }

    fn target_identity(&self) -> Option<String> {
        self.inner.target_identity()
    }

    fn remote_blob(&self, report: &RenderedReport) -> Option<RemoteBlob> {
        self.inner.remote_blob(report)
    }

    fn receipt_target(&self, path: &str) -> Option<String> {
        self.inner.receipt_target(path)
    }
}

/// R5-9 / R6: the lease moved to another worker between the gate and the PUT
/// (e.g. this worker's clock ran behind the one that reclaimed it). The send
/// authorisation right before the PUT stops it: no PUT, nothing recorded and
/// nothing of the record — now the other worker's — released.
#[tokio::test]
async fn takeover_after_the_gate_sends_no_put() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    mount_absent_contents(&server).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "content": { "sha": "file-sha" },
            "commit": { "sha": "stale-commit" }
        })))
        .mount(&server)
        .await;
    let target = Arc::new(TakenOverBeforeWrite {
        inner: Recording::new(&server.uri()),
        pool: pool.clone(),
        id,
    });
    let taken = github_flow(pool.clone(), target)
        .publish_remote_record(id, remote_opts())
        .await;

    assert!(
        matches!(&taken.status, PublishRemoteStatus::Failed { error_kind } if error_kind == "write_not_confirmed"),
        "{:?}",
        taken.status
    );
    assert_eq!(
        non_get_requests(&server).await,
        Vec::<String>::new(),
        "no PUT"
    );
    let (state, _, _, kind, lease) = record_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), kind.as_deref(), lease.as_deref()),
        ("stored_local", None, Some("another-worker")),
        "left to the worker that holds it; the gate wrote nothing"
    );
    assert_eq!(
        recorded_write(&pool, id).await,
        (None, None),
        "the refused authorisation added no candidate"
    );
}

/// R5-9 / R6: one member of a batch is taken over right before the send
/// authorisation; the batch is one authorisation, so nothing is sent for any
/// member, the member another worker holds is left alone, and the members
/// still held are released unsent (refunded, nothing recorded).
#[tokio::test]
async fn batch_member_taken_over_before_the_write_sends_nothing() {
    let (_dir, pool) = make_test_pool().await;
    let kept = seed_stored_local(&pool).await;
    let lost = seed_stored_local(&pool).await;
    set_category(&pool, kept, "keptcat").await;
    set_category(&pool, lost, "lostcat").await;
    let target = scripted(vec![]);
    let flow = flow_with_repo(
        pool.clone(),
        target.clone(),
        UnrecordedReceipts::losing_lease_of(&pool, lost),
    );

    let outcome = flow
        .publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![batch_item(kept, "Kept"), batch_item(lost, "Lost")],
        })
        .await;

    let status = |id: i64| {
        outcome
            .items
            .iter()
            .find(|item| item.publish_record_id == id)
            .unwrap()
            .status
            .clone()
    };
    for id in [kept, lost] {
        assert!(
            matches!(&status(id), PublishRemoteStatus::Failed { error_kind } if error_kind == "write_not_confirmed"),
            "{:?}",
            status(id)
        );
    }
    let (_, _, _, _, lease) = record_row(&pool, lost).await;
    assert_eq!(lease.as_deref(), Some("another-worker"), "left alone");
    assert_eq!(recorded_write(&pool, lost).await, (None, None));
    assert_eq!(target.batches.load(Ordering::SeqCst), 0);
    assert_eq!(target.written.load(Ordering::SeqCst), 0);
    let (state, attempts, stage, _, lease) = record_row(&pool, kept).await;
    assert_eq!(
        (state.as_str(), attempts, stage, lease),
        ("stored_local", 0, 0, None)
    );
    assert_eq!(
        recorded_write(&pool, kept).await,
        (None, None),
        "nothing in flight"
    );
}

/// R5-6: a fresh record whose attempt failed before its write was sent
/// (GitHub answered the read before the PUT with a 503) leaves no recovery
/// mark: nothing is in flight, so it must not hold other categories (R5-5)
/// or a later path change (R5-4).
#[tokio::test]
async fn failure_before_the_put_leaves_no_recovery_mark() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex("^/repos/owner/repo/contents/"))
        .respond_with(
            ResponseTemplate::new(503).set_body_json(serde_json::json!({"message": "unavailable"})),
        )
        .mount(&server)
        .await;
    let outcome = github_flow(pool.clone(), Recording::new(&server.uri()))
        .publish_remote_record(id, remote_opts())
        .await;

    assert!(
        matches!(&outcome.status, PublishRemoteStatus::Failed { error_kind } if error_kind == "github_api_error"),
        "{:?}",
        outcome.status
    );
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());
    let (_, _, _, kind, _) = record_row(&pool, id).await;
    assert_eq!(kind.as_deref(), Some("github_api_error"));
    assert_eq!(
        recorded_write(&pool, id).await,
        (None, None),
        "nothing in flight"
    );
}
// === R6: the candidate set, authorised at the send ===

/// `dest/<category>.md`, blob `stalled-blob`; finds no earlier write, and
/// its post-timeout check fails. Its write never returns: before asking the
/// guard (`confirm: false`) or right after the guard authorised it
/// (`confirm: true`).
struct StallsAtWrite {
    confirm: bool,
}

const STALLED_BLOB: &str = "3484298e96d514e83df6d121d6c7556c164cd47d";

#[async_trait]
impl PublishTarget for StallsAtWrite {
    fn batch_is_atomic(&self) -> bool {
        true
    }

    async fn publish(&self, _report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        std::future::pending().await
    }

    async fn publish_guarded(
        &self,
        _report: &RenderedReport,
        guard: &dyn WriteGuard,
    ) -> Result<PublishedArtifact, PublishError> {
        if self.confirm {
            guard.confirm().await?;
        }
        std::future::pending().await
    }

    async fn publish_many_guarded(
        &self,
        _reports: &[RenderedReport],
        guard: &dyn WriteGuard,
    ) -> Result<PublishedBatchArtifact, PublishError> {
        if self.confirm {
            guard.confirm().await?;
        }
        std::future::pending().await
    }

    async fn find_published(
        &self,
        _reports: &[RenderedReport],
    ) -> Result<Option<PublishedBatchArtifact>, PublishError> {
        Err(PublishError::api(503, "unavailable"))
    }

    fn remote_blob(&self, report: &RenderedReport) -> Option<RemoteBlob> {
        Some(RemoteBlob {
            path: format!("dest/{}.md", report.category_key),
            blob_sha: STALLED_BLOB.to_string(),
        })
    }

    fn receipt_target(&self, path: &str) -> Option<String> {
        Some(format!("github://owner/repo/main/{path}"))
    }

    async fn find_remote_blobs(
        &self,
        _path: &str,
        _candidates: &[String],
    ) -> Result<Option<(PublishedArtifact, String)>, PublishError> {
        Ok(None)
    }
}

/// A flow over `target` with `repo` (the real one by default), a stage
/// budget of `max_attempts` and a publish lease of `lease_seconds`.
fn flow_for(
    pool: &SqlitePool,
    target: Arc<dyn PublishTarget>,
    repo: Option<Arc<dyn PublishRecordRepository>>,
    max_attempts: u32,
    lease_seconds: u64,
) -> PublishFlow {
    let mut app = app_config(RetentionPolicy::Always, 1);
    app.retry.publish_max_attempts = max_attempts;
    app.lease.publish_duration_seconds = lease_seconds;
    let mut deps = publish_deps(
        pool.clone(),
        Arc::new(app),
        Arc::new(LocalFsTarget::new(std::env::temp_dir())),
        Some(target),
    );
    if let Some(repo) = repo {
        deps.publish_record_repo = repo;
    }
    PublishFlow::new(Arc::new(deps))
}

fn failed_with(status: &PublishRemoteStatus, kind: &str) -> bool {
    matches!(status, PublishRemoteStatus::Failed { error_kind } if error_kind == kind)
}

/// R2: the write stalls before the guard is asked, so nothing was
/// authorised: the timeout is not verified (a failing verification must not
/// mark a record that sent nothing). Fresh → the plain timeout, no mark, no
/// candidates; recovering → its candidates of claim, unchanged.
#[tokio::test]
async fn timeout_before_the_authorisation_is_unsent() {
    let (_dir, pool) = make_test_pool().await;
    let fresh = seed_stored_local(&pool).await;
    let recovering = seed_stored_local(&pool).await;
    set_category(&pool, recovering, "reccat").await;
    record_unverified_write(&pool, recovering, "dest/reccat.md", EARLIER_BLOB).await;
    let flow = flow_for(
        &pool,
        Arc::new(StallsAtWrite { confirm: false }),
        None,
        3,
        1,
    );

    for id in [fresh, recovering] {
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            flow.publish_remote_record(id, remote_opts()),
        )
        .await
        .expect("bounded by the lease");
        assert!(
            failed_with(&outcome.status, "remote_timeout"),
            "{:?}",
            outcome.status
        );
    }
    let (state, _, _, kind, lease) = record_row(&pool, fresh).await;
    assert_eq!(
        (state.as_str(), kind.as_deref(), lease),
        ("stored_local", Some("remote_timeout"), None),
        "fresh: no mark"
    );
    assert_eq!(recorded_write(&pool, fresh).await, (None, None));
    let (_, _, _, kind, _) = record_row(&pool, recovering).await;
    assert_eq!(kind.as_deref(), Some(UNVERIFIED));
    assert_eq!(
        recorded_write(&pool, recovering).await,
        (
            Some("dest/reccat.md".to_string()),
            Some(EARLIER_BLOB.to_string())
        ),
        "recovering: C == C0"
    );
}

/// R2, batch exit: the batch's write stalls before the guard is asked; the
/// members are released unsent, without a verification — the fresh ones
/// with no mark and no candidates, the recovering one with exactly its
/// candidates of claim (R7 S-g).
#[tokio::test]
async fn batch_timeout_before_the_authorisation_is_unsent() {
    let (_dir, pool) = make_test_pool().await;
    let first = seed_stored_local(&pool).await;
    let second = seed_stored_local(&pool).await;
    let recovering = seed_stored_local(&pool).await;
    set_category(&pool, first, "firstcat").await;
    set_category(&pool, second, "secondcat").await;
    set_category(&pool, recovering, "reccat").await;
    record_unverified_write(&pool, recovering, "dest/reccat.md", EARLIER_BLOB).await;
    let flow = flow_for(
        &pool,
        Arc::new(StallsAtWrite { confirm: false }),
        None,
        3,
        1,
    );

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        flow.publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![
                batch_item(first, "First"),
                batch_item(second, "Second"),
                batch_item(recovering, "Recovering"),
            ],
        }),
    )
    .await
    .expect("bounded by the lease");

    assert_eq!(
        outcome
            .items
            .iter()
            .map(|item| item.publish_record_id)
            .collect::<Vec<_>>(),
        vec![first, second, recovering],
        "every member reported"
    );
    for item in &outcome.items {
        assert!(
            failed_with(&item.status, "remote_timeout"),
            "{:?}",
            item.status
        );
    }
    for fresh in [first, second] {
        let (_, _, _, kind, _) = record_row(&pool, fresh).await;
        assert_eq!(kind.as_deref(), Some("remote_timeout"));
        assert_eq!(recorded_write(&pool, fresh).await, (None, None));
    }
    let (_, _, _, kind, _) = record_row(&pool, recovering).await;
    assert_eq!(kind.as_deref(), Some(UNVERIFIED));
    assert_eq!(
        recorded_write(&pool, recovering).await,
        (
            Some("dest/reccat.md".to_string()),
            Some(EARLIER_BLOB.to_string())
        ),
        "exactly C0"
    );
}

/// R4: the process dies during the write. Before the authorisation, a
/// takeover claim sees exactly the candidates of claim; after it, those
/// plus this attempt's blob.
#[tokio::test]
async fn crash_around_the_authorisation_leaves_exactly_the_authorised_candidates() {
    for (confirm, recovering) in [(false, false), (true, false), (false, true), (true, true)] {
        let (_dir, pool) = make_test_pool().await;
        let id = seed_stored_local(&pool).await;
        if recovering {
            record_unverified_write(&pool, id, "dest/ai.md", EARLIER_BLOB).await;
        }
        let flow = flow_for(&pool, Arc::new(StallsAtWrite { confirm }), None, 5, 30);
        let crashed = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            flow.publish_remote_record(id, remote_opts()),
        )
        .await;
        assert!(crashed.is_err(), "the attempt never finished");

        expire_leases(&pool).await;
        let now = OffsetDateTime::now_utc();
        let taken = rss_ai_news_storage::PublishRecordRepo::new(pool.clone())
            .claim_local_for_remote_publish_by_ids(
                &ClaimRequest {
                    owner: "takeover".to_string(),
                    now,
                    lease_expires_at: now + time::Duration::seconds(30),
                    batch_size: 1,
                    max_attempts: 5,
                },
                &[id],
            )
            .await
            .unwrap();
        assert_eq!(taken.len(), 1);
        let mut expected = Vec::new();
        if recovering {
            expected.push(EARLIER_BLOB.to_string());
        }
        if confirm {
            expected.push(STALLED_BLOB.to_string());
        }
        assert_eq!(
            taken[0].unverified_candidates(),
            expected,
            "confirm={confirm} recovering={recovering}"
        );
        if confirm || recovering {
            assert_eq!(taken[0].last_error_kind.as_deref(), Some(UNVERIFIED));
            assert_eq!(
                taken[0].unverified_write_path.as_deref(),
                Some("dest/ai.md")
            );
        }
    }
}

/// R5: the authorisation commits, then its outcome is lost (a storage
/// error). Nothing is sent. Fresh → its committed blob is cleared; recovering
/// → its candidates are kept (here with the committed one) and the record
/// recovers on the next run.
#[tokio::test]
async fn storage_error_at_the_authorisation_is_unsent() {
    // Fresh.
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    mount_absent_contents(&server).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "content": { "sha": "file-sha" },
            "commit": { "sha": "never" }
        })))
        .mount(&server)
        .await;
    let failing = UnrecordedReceipts::failing_after_authorize(&pool, db_unavailable);
    let outcome = flow_for(&pool, Recording::new(&server.uri()), Some(failing), 3, 30)
        .publish_remote_record(id, remote_opts())
        .await;
    assert!(
        failed_with(&outcome.status, "write_not_confirmed"),
        "{:?}",
        outcome.status
    );
    assert_eq!(
        non_get_requests(&server).await,
        Vec::<String>::new(),
        "no PUT"
    );
    assert_eq!(recorded_write(&pool, id).await, (None, None), "cleared");
    let (state, attempts, stage, kind, lease) = record_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), attempts, stage, kind.as_deref(), lease),
        ("stored_local", 0, 0, Some("write_not_confirmed"), None),
        "unsent: refunded, no mark"
    );

    // Recovering: C0 = {A}; this attempt renders B.
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let target = Recording::new(&server.uri());
    first_attempt_left_unverified(&server, &github_flow(pool.clone(), target.clone()), id).await;
    let (recorded_at, claimed) = recorded_write(&pool, id).await;
    let (recorded_at, earlier) = (recorded_at.unwrap(), claimed.unwrap());
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "head-without-report" }
        })))
        .mount(&server)
        .await;
    mount_absent_contents(&server).await;
    let failing = UnrecordedReceipts::failing_after_authorize(&pool, db_unavailable);
    let outcome = flow_for(&pool, target.clone(), Some(failing), 3, 30)
        .publish_remote_record(id, retitled_opts())
        .await;
    assert!(
        failed_with(&outcome.status, "write_not_confirmed"),
        "{:?}",
        outcome.status
    );
    assert_eq!(
        non_get_requests(&server).await,
        Vec::<String>::new(),
        "no PUT"
    );
    let written = target.last_blob_sha();
    assert_ne!(written, earlier);
    assert_eq!(
        recorded_write(&pool, id).await,
        (
            Some(recorded_at.clone()),
            Some(format!("{earlier},{written}"))
        ),
        "C0 kept; the committed blob is an extra, unsent candidate"
    );
    assert_kept_and_refunded(&pool, id).await;

    // Still recoverable: the earlier write lands late and is recorded.
    server.reset().await;
    mount_head_holding_only_at(&server, &recorded_at, earlier).await;
    let landed = github_flow(pool.clone(), target)
        .publish_remote_record(id, retitled_opts())
        .await;
    assert_published_without_a_write(&server, &pool, id, &landed).await;
}

/// R6: the record holds C = {A, B}; HEAD holds A (an earlier request landed
/// late, after a later one was authorised). The recovery finds A among the
/// candidates and records A's receipt at the recorded path, without a write.
#[tokio::test]
async fn an_earlier_candidate_that_lands_late_settles_the_record() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let target = Recording::new(&server.uri());
    first_attempt_left_unverified(&server, &github_flow(pool.clone(), target.clone()), id).await;
    let (path, earlier) = recorded_write(&pool, id).await;
    let (path, earlier) = (path.unwrap(), earlier.unwrap());
    sqlx::query(
        "UPDATE publish_records SET unverified_write_blob_shas = \
         unverified_write_blob_shas || ',later-blob' WHERE id = ?",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();

    server.reset().await;
    mount_head_holding_only_at(&server, &path, earlier).await;
    let outcome = github_flow(pool.clone(), target)
        .publish_remote_record(id, retitled_opts())
        .await;

    assert_eq!(
        outcome.remote_target,
        Some(format!("github://owner/repo/main/{path}"))
    );
    assert_published_without_a_write(&server, &pool, id, &outcome).await;
    assert_eq!(recorded_write(&pool, id).await, (None, None));
}

/// R6: a recovering record's PUT is refused for good (401) with candidates
/// still unsettled: it ends failed-unknown — `failed`, marked, C0 kept (its
/// own refused blob removed) — and its articles stay out of the next freeze's
/// selection until the settle finds the report or an operator confirms it.
#[tokio::test]
async fn permanent_failure_with_candidates_is_failed_unknown_and_keeps_its_articles() {
    use rss_ai_news_storage::{PublishItemRepo, PublishItemRepository};
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let target = Recording::new(&server.uri());
    first_attempt_left_unverified(&server, &github_flow(pool.clone(), target.clone()), id).await;
    let claimed = recorded_write(&pool, id).await;

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "head-without-report" }
        })))
        .mount(&server)
        .await;
    mount_absent_contents(&server).await;
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(serde_json::json!({"message": "Bad credentials"})),
        )
        .mount(&server)
        .await;
    let outcome = flow_for(&pool, target, None, 3, 30)
        .publish_remote_record(id, retitled_opts())
        .await;

    assert!(
        failed_with(&outcome.status, "github_auth_failed"),
        "{:?}",
        outcome.status
    );
    assert_eq!(non_get_requests(&server).await.len(), 1, "the one PUT");
    let (state, _, _, kind, _) = record_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), kind.as_deref()),
        ("failed", Some(UNVERIFIED))
    );
    assert_eq!(recorded_write(&pool, id).await, claimed, "C0, B removed");
    let articles: Vec<i64> =
        sqlx::query_scalar("SELECT article_id FROM publish_items WHERE publish_record_id = ?")
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap();
    let items = PublishItemRepo::new(pool.clone());
    let selected = || async {
        items
            .select_ai_path_candidates(
                "ai",
                0,
                OffsetDateTime::UNIX_EPOCH,
                OffsetDateTime::now_utc() + time::Duration::days(365),
                std::num::NonZeroU32::new(50).unwrap(),
            )
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.article_id)
            .collect::<Vec<_>>()
    };
    let held = selected().await;
    assert!(
        articles.iter().all(|article| !held.contains(article)),
        "{articles:?} must not be selectable: {held:?}"
    );

    // Positive control: once the settle rules the earlier write out, the
    // same query selects them.
    assert!(
        rss_ai_news_storage::PublishRecordRepo::new(pool.clone())
            .settle_absent(id, None, OffsetDateTime::now_utc())
            .await
            .unwrap()
    );
    let released = selected().await;
    assert!(
        articles.iter().all(|article| released.contains(article)),
        "{articles:?} must be selectable once absent: {released:?}"
    );
}

/// R6: the single-report path's one authorised PUT is refused outright
/// (409). Fresh → its blob is removed again: the real kind, no candidates.
/// Recovering with another blob → that blob removed, C0 kept with the mark.
#[tokio::test]
async fn refused_single_put_removes_its_own_blob() {
    // Fresh.
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    mount_absent_contents(&server).await;
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(409).set_body_json(serde_json::json!({"message": "Conflict"})),
        )
        .mount(&server)
        .await;
    let outcome = flow_for(&pool, Recording::new(&server.uri()), None, 3, 30)
        .publish_remote_record(id, remote_opts())
        .await;
    assert!(
        failed_with(&outcome.status, "github_api_error"),
        "{:?}",
        outcome.status
    );
    assert_eq!(non_get_requests(&server).await.len(), 1);
    let (state, _, stage, kind, _) = record_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), stage, kind.as_deref()),
        ("stored_local", 1, Some("github_api_error")),
        "charged, the real kind"
    );
    assert_eq!(recorded_write(&pool, id).await, (None, None));

    // Recovering, this attempt's blob not in C0.
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let target = Recording::new(&server.uri());
    first_attempt_left_unverified(&server, &github_flow(pool.clone(), target.clone()), id).await;
    let claimed = recorded_write(&pool, id).await;
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "head-without-report" }
        })))
        .mount(&server)
        .await;
    mount_absent_contents(&server).await;
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(409).set_body_json(serde_json::json!({"message": "Conflict"})),
        )
        .mount(&server)
        .await;
    let outcome = flow_for(&pool, target, None, 3, 30)
        .publish_remote_record(id, retitled_opts())
        .await;
    assert!(
        failed_with(&outcome.status, "github_api_error"),
        "{:?}",
        outcome.status
    );
    let (_, _, _, kind, _) = record_row(&pool, id).await;
    assert_eq!(kind.as_deref(), Some(UNVERIFIED));
    assert_eq!(recorded_write(&pool, id).await, claimed, "C0 kept");
}

/// R6 / R3: a batch's first PATCH is refused (422 non-fast-forward) and
/// the rebuild's HEAD read fails (503). Exactly one PATCH was sent, the
/// batch was authorised: every member keeps its blob (a batch never
/// removes) — the recovering one next to its candidate of claim, the fresh
/// one its own (the documented conservative outcome).
#[tokio::test]
async fn refused_batch_patch_then_failed_rebuild_keeps_every_candidate() {
    let (_dir, pool) = make_test_pool().await;
    let recovering = seed_stored_local(&pool).await;
    let fresh = seed_stored_local(&pool).await;
    set_category(&pool, fresh, "freshcat").await;
    let server = MockServer::start().await;
    let target = Recording::new(&server.uri());
    first_attempt_left_unverified(
        &server,
        &github_flow(pool.clone(), target.clone()),
        recovering,
    )
    .await;
    let (recorded_at, earlier) = recorded_write(&pool, recovering).await;
    let earlier = earlier.unwrap();

    server.reset().await;
    // The recovery check and the batch's first HEAD read succeed; the
    // rebuild's HEAD read fails.
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": { "sha": "head" }
        })))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(
            ResponseTemplate::new(503).set_body_json(serde_json::json!({"message": "unavailable"})),
        )
        .with_priority(5)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/commits/head"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"tree": {"sha": "tree"}})),
        )
        .mount(&server)
        .await;
    mount_absent_contents(&server).await;
    Mock::given(method("POST"))
        .and(path_regex("^/repos/owner/repo/git/(trees|commits)$"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"sha": "new"})))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .respond_with(
            ResponseTemplate::new(422)
                .set_body_json(serde_json::json!({"message": "Update is not a fast forward"})),
        )
        .mount(&server)
        .await;
    let outcome = github_flow(pool.clone(), target.clone())
        .publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![
                batch_item(recovering, "Recovering"),
                batch_item(fresh, "Fresh"),
            ],
        })
        .await;

    let patches = non_get_requests(&server)
        .await
        .into_iter()
        .filter(|request| request.starts_with("PATCH"))
        .count();
    assert_eq!(patches, 1, "exactly one PATCH");
    assert_eq!(
        outcome
            .items
            .iter()
            .map(|item| item.publish_record_id)
            .collect::<Vec<_>>(),
        vec![recovering, fresh],
        "every member reported"
    );
    // The blob of each report this batch sent, from its one tree request.
    let sent_blobs = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path().ends_with("/git/trees"))
        .flat_map(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            body["tree"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| {
                    (
                        entry["path"].as_str().unwrap().to_string(),
                        git_blob_sha(entry["content"].as_str().unwrap().as_bytes()),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect::<std::collections::HashMap<_, _>>();
    for item in &outcome.items {
        assert!(
            failed_with(&item.status, "github_api_error"),
            "{:?}",
            item.status
        );
        let (_, _, _, kind, _) = record_row(&pool, item.publish_record_id).await;
        assert_eq!(
            kind.as_deref(),
            Some(UNVERIFIED),
            "{}",
            item.publish_record_id
        );
    }
    let (kept_path, kept) = recorded_write(&pool, recovering).await;
    assert_eq!(kept_path, recorded_at);
    let recovering_blob = &sent_blobs[recorded_at.as_deref().unwrap()];
    assert_eq!(
        kept.as_deref(),
        Some(format!("{earlier},{recovering_blob}").as_str()),
        "C0 kept, this batch's blob added"
    );
    let (fresh_path, fresh_kept) = recorded_write(&pool, fresh).await;
    let fresh_path = fresh_path.expect("the fresh member's path");
    assert!(
        fresh_path.to_lowercase().contains("freshcat"),
        "{fresh_path}"
    );
    assert_eq!(
        fresh_kept.as_deref(),
        Some(sent_blobs[&fresh_path].as_str()),
        "the fresh member keeps exactly its own blob"
    );
}

/// R6: two members of one batch aimed at one path (here the same path in
/// another ASCII case). The lower id is sent; the other is released as held
/// by it (refunded, `remote_path_conflict`, nothing recorded) instead of the
/// batch's authorisation holding one by the other on every run.
#[tokio::test]
async fn batch_members_aimed_at_one_path_send_the_lowest_id() {
    let (_dir, pool) = make_test_pool().await;
    let lower = seed_stored_local(&pool).await;
    let higher = seed_stored_local(&pool).await;
    set_category(&pool, lower, "samecat").await;
    set_category(&pool, higher, "SAMECAT").await;
    let target = scripted(vec![]);
    let flow = scripted_flow(pool.clone(), target.clone());

    let outcome = flow
        .publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![batch_item(higher, "Higher"), batch_item(lower, "Lower")],
        })
        .await;

    let status = |id: i64| {
        outcome
            .items
            .iter()
            .find(|item| item.publish_record_id == id)
            .unwrap()
            .status
            .clone()
    };
    assert_eq!(status(lower), PublishRemoteStatus::PublishedRemote);
    assert!(
        failed_with(&status(higher), REMOTE_PATH_CONFLICT),
        "{:?}",
        status(higher)
    );
    assert_eq!(
        target.written.load(Ordering::SeqCst),
        1,
        "the lower one only"
    );
    let (state, attempts, stage, kind, lease) = record_row(&pool, higher).await;
    assert_eq!(
        (state.as_str(), attempts, stage, kind.as_deref(), lease),
        ("stored_local", 0, 0, Some(REMOTE_PATH_CONFLICT), None)
    );
    assert_eq!(recorded_write(&pool, higher).await, (None, None));
    let event = last_publish_failed(&pool).await;
    assert_eq!(event["holder_record_id"], lower);
}

const REMOTE_PATH_CONFLICT: &str = "remote_path_conflict";

/// [`ScriptedTarget`], except that another category's record (`holder`) is
/// published at `holder_receipt` right before the batch write — after the
/// read-only gate, so only the send authorisation can see it.
struct HolderAppearsAtWrite {
    inner: Arc<ScriptedTarget>,
    pool: SqlitePool,
    holder: i64,
    holder_receipt: String,
}

#[async_trait]
impl PublishTarget for HolderAppearsAtWrite {
    fn batch_is_atomic(&self) -> bool {
        self.inner.batch_is_atomic()
    }

    async fn publish(&self, report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        self.inner.publish(report).await
    }

    async fn publish_many_guarded(
        &self,
        reports: &[RenderedReport],
        guard: &dyn WriteGuard,
    ) -> Result<PublishedBatchArtifact, PublishError> {
        sqlx::query(
            "UPDATE publish_records SET state = 'published_remote', category_key = 'holdercat', \
             remote_target = ? WHERE id = ?",
        )
        .bind(&self.holder_receipt)
        .bind(self.holder)
        .execute(&self.pool)
        .await
        .unwrap();
        self.inner.publish_many_guarded(reports, guard).await
    }

    async fn publish_many(
        &self,
        reports: &[RenderedReport],
    ) -> Result<PublishedBatchArtifact, PublishError> {
        self.inner.publish_many(reports).await
    }

    fn remote_blob(&self, report: &RenderedReport) -> Option<RemoteBlob> {
        self.inner.remote_blob(report)
    }

    fn receipt_target(&self, path: &str) -> Option<String> {
        self.inner.receipt_target(path)
    }
}

/// R6: a hold that appears only at the authorisation aborts the batch for
/// this attempt: the held member gets the path-conflict release, the other
/// an unsent deferred one; nothing is written or recorded.
#[tokio::test]
async fn hold_found_at_the_authorisation_aborts_the_batch() {
    let (_dir, pool) = make_test_pool().await;
    let first = seed_stored_local(&pool).await;
    let held = seed_stored_local(&pool).await;
    let holder = seed_stored_local(&pool).await;
    set_category(&pool, first, "firstcat").await;
    set_category(&pool, held, "heldcat").await;
    let inner = scripted(vec![]);
    let target = Arc::new(HolderAppearsAtWrite {
        inner: inner.clone(),
        pool: pool.clone(),
        holder,
        holder_receipt: "github://owner/repo/main/dest/heldcat.md".to_string(),
    });
    let flow = flow_for(&pool, target, None, 1, 30);

    let outcome = flow
        .publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![batch_item(first, "First"), batch_item(held, "Held")],
        })
        .await;

    let status = |id: i64| {
        outcome
            .items
            .iter()
            .find(|item| item.publish_record_id == id)
            .unwrap()
            .status
            .clone()
    };
    assert!(
        failed_with(&status(held), REMOTE_PATH_CONFLICT),
        "{:?}",
        status(held)
    );
    assert!(
        failed_with(&status(first), "write_not_confirmed"),
        "{:?}",
        status(first)
    );
    assert_eq!(inner.written.load(Ordering::SeqCst), 0, "nothing written");
    for (id, kind) in [(held, REMOTE_PATH_CONFLICT), (first, "write_not_confirmed")] {
        let (state, attempts, stage, row_kind, lease) = record_row(&pool, id).await;
        assert_eq!(
            (state.as_str(), attempts, stage, row_kind.as_deref(), lease),
            ("stored_local", 0, 0, Some(kind), None),
            "{id}: refunded, unsent"
        );
        assert_eq!(recorded_write(&pool, id).await, (None, None), "{id}");
    }
    assert_eq!(last_publish_failed(&pool).await["holder_record_id"], holder);
}

/// R6 (A5): a recovering record whose candidate set is full is refused at
/// the authorisation: nothing is sent, the release is charged (here the last
/// budget, so the record ends failed-unknown) and every candidate stays.
#[tokio::test]
async fn full_candidate_set_is_refused_and_charged() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let full = (1..=8)
        .map(|n| format!("c{n}"))
        .collect::<Vec<_>>()
        .join(",");
    record_unverified_write(&pool, id, "dest/ai.md", &full).await;
    let target = scripted(vec![]);

    let outcome = scripted_flow(pool.clone(), target.clone())
        .publish_remote_record(id, remote_opts())
        .await;

    assert!(
        failed_with(&outcome.status, "remote_candidates_full"),
        "{:?}",
        outcome.status
    );
    assert_eq!(target.written.load(Ordering::SeqCst), 0, "nothing sent");
    let (state, _, stage, kind, _) = record_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), stage, kind.as_deref()),
        ("failed", 1, Some(UNVERIFIED)),
        "charged; the full set keeps the mark"
    );
    assert_eq!(
        recorded_write(&pool, id).await,
        (Some("dest/ai.md".to_string()), Some(full))
    );
}

/// R6: GitHub already holds this report's exact blob, so the target reports
/// the receipt without a PUT — after the authorisation took that blob as the
/// record's write. Recording the receipt then fails: the record is deferred
/// with that blob at that path, and after the prefix changes the next run
/// finds it there instead of writing the report again under the new prefix.
#[tokio::test]
async fn receipt_for_content_already_there_is_authorised_before_it_is_reported() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    let target = Recording::new(&server.uri());
    let repo = UnrecordedReceipts::new(&pool, 1, db_unavailable);
    // Learn the report's path and blob from a refused write (409: removed).
    mount_absent_contents(&server).await;
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(409).set_body_json(serde_json::json!({"message": "Conflict"})),
        )
        .mount(&server)
        .await;
    let flow = flow_for(&pool, target.clone(), Some(repo.clone()), 3, 30);
    let _ = flow.publish_remote_record(id, remote_opts()).await;
    let put = non_get_requests(&server).await;
    let final_path = put[0]
        .strip_prefix("PUT /repos/owner/repo/contents/")
        .unwrap()
        .to_string();
    let blob = target.last_blob_sha();

    // The branch and HEAD now hold exactly that blob.
    server.reset().await;
    mount_head_holding(&server, blob.clone()).await;
    let deferred = flow.publish_remote_record(id, remote_opts()).await;
    assert!(
        failed_with(&deferred.status, UNVERIFIED),
        "{:?}",
        deferred.status
    );
    assert_eq!(non_get_requests(&server).await, Vec::<String>::new());
    assert_eq!(
        recorded_write(&pool, id).await,
        (Some(final_path.clone()), Some(blob.clone())),
        "the reported blob is a candidate at its path"
    );

    server.reset().await;
    mount_head_holding_only_at(&server, &final_path, blob).await;
    let landed = flow_for(
        &pool,
        Recording::with_prefix(&server.uri(), "archive"),
        Some(repo),
        3,
        30,
    )
    .publish_remote_record(id, retitled_opts())
    .await;
    assert_eq!(
        landed.remote_target,
        Some(format!("github://owner/repo/main/{final_path}"))
    );
    assert_published_without_a_write(&server, &pool, id, &landed).await;
}
fn db_corruption_at_authorize() -> StorageError {
    StorageError::Corruption("injected: authorization outcome unreadable".to_string())
}

/// R6 (stage 3, point 0): a storage error at the authorisation that is not
/// retryable is still unsent (nothing sent, the fresh record's committed
/// blob cleared) but charged, so it cannot repeat uncharged on every run.
#[tokio::test]
async fn non_retryable_storage_error_at_the_authorisation_is_charged() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let server = MockServer::start().await;
    mount_absent_contents(&server).await;
    let failing = UnrecordedReceipts::failing_after_authorize(&pool, db_corruption_at_authorize);
    let outcome = flow_for(&pool, Recording::new(&server.uri()), Some(failing), 3, 30)
        .publish_remote_record(id, remote_opts())
        .await;

    assert!(
        failed_with(&outcome.status, "write_not_confirmed"),
        "{:?}",
        outcome.status
    );
    assert_eq!(
        non_get_requests(&server).await,
        Vec::<String>::new(),
        "no PUT"
    );
    assert_eq!(recorded_write(&pool, id).await, (None, None), "cleared");
    let (state, attempts, stage, kind, lease) = record_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), attempts, stage, kind.as_deref(), lease),
        ("stored_local", 1, 1, Some("write_not_confirmed"), None),
        "charged, no mark"
    );
    let event = last_publish_failed(&pool).await;
    assert_eq!(event["attempt_refunded"], false);
}

// === B1 settle (R6, A2, A4) ===

/// The `report_date` today (UTC), inside every settle floor.
fn today() -> String {
    let date = OffsetDateTime::now_utc().date();
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

/// Makes `id` failed-unknown for today: `failed`, marked, with the recorded
/// write `(path, candidates)` (both `None`: a legacy row), released. A
/// recorded write was authorised two days ago, past its quiet period (R7 N2).
async fn make_failed_unknown(
    pool: &SqlitePool,
    id: i64,
    path: Option<&str>,
    candidates: Option<&str>,
) {
    sqlx::query(
        "UPDATE publish_records SET state = 'failed', last_error_kind = ?, \
         last_error = 'outcome unknown', report_date = ?, unverified_write_path = ?, \
         unverified_write_blob_shas = ?, unverified_write_authorized_at = ?, \
         lease_owner = NULL, lease_expires_at = NULL WHERE id = ?",
    )
    .bind(UNVERIFIED)
    .bind(today())
    .bind(path)
    .bind(candidates)
    .bind(candidates.map(|_| OffsetDateTime::now_utc() - time::Duration::days(2)))
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// Moves the entry time of every article of `id`'s snapshot `days` back.
async fn age_snapshot(pool: &SqlitePool, id: i64, days: i64) {
    sqlx::query(
        "UPDATE feed_entries SET discovered_at = ?, published_at = NULL WHERE id IN \
         (SELECT a.origin_feed_entry_id FROM articles a JOIN publish_items pi \
          ON pi.article_id = a.id WHERE pi.publish_record_id = ?)",
    )
    .bind(OffsetDateTime::now_utc() - time::Duration::days(days))
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// A `pending` record of category `ai` for today, initialised for
/// `owner/repo:main`, with the rule versions of record `like`.
async fn pending_record(pool: &SqlitePool, like: i64) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO publish_records (idempotency_key, category_key, report_date, \
         target_timezone, render_version, selection_policy_version, state, remote_target) \
         SELECT 'settle-pending-' || id, 'ai', ?, 'UTC', render_version, \
         selection_policy_version, 'pending', 'owner/repo:main' \
         FROM publish_records WHERE id = ? RETURNING id",
    )
    .bind(today())
    .bind(like)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn settle_freeze_opts() -> rss_ai_news_runtime::PublishFreezeOptions {
    rss_ai_news_runtime::PublishFreezeOptions {
        category_key: "ai".to_string(),
        max_items: std::num::NonZeroU32::new(50).unwrap(),
        min_importance_score: rss_ai_news_domain::Score0To100::try_new(0).unwrap(),
        include_unscored: true,
        ai_enabled: true,
        candidate_window_hours: 48,
        excerpt_max_chars: 240,
        path_template: None,
    }
}

/// `owner/repo:main`. A recorded write is found iff its path contains one of
/// `found`; lookups at
/// paths containing one of `failing` fail, at paths containing one of
/// `rate_limited` are rate limited for an hour. Every lookup is remembered.
struct SettleTarget {
    found: Vec<&'static str>,
    failing: Vec<&'static str>,
    rate_limited: Vec<&'static str>,
    lookups: Mutex<Vec<String>>,
}

impl SettleTarget {
    fn new(found: Vec<&'static str>, failing: Vec<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            found,
            failing,
            rate_limited: Vec::new(),
            lookups: Mutex::new(Vec::new()),
        })
    }

    fn rate_limited(rate_limited: Vec<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            found: Vec::new(),
            failing: Vec::new(),
            rate_limited,
            lookups: Mutex::new(Vec::new()),
        })
    }

    fn answer(&self, path: &str) -> Result<bool, PublishError> {
        self.lookups.lock().unwrap().push(path.to_string());
        if self.failing.iter().any(|name| path.contains(name)) {
            return Err(PublishError::api(503, "unavailable"));
        }
        if self.rate_limited.iter().any(|name| path.contains(name)) {
            return Err(PublishError::rate_limit(
                OffsetDateTime::now_utc() + time::Duration::hours(1),
            ));
        }
        Ok(self.found.iter().any(|name| path.contains(name)))
    }

    fn lookups(&self) -> Vec<String> {
        self.lookups.lock().unwrap().clone()
    }
}

#[async_trait]
impl PublishTarget for SettleTarget {
    fn batch_is_atomic(&self) -> bool {
        true
    }

    async fn publish(&self, report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        Ok(PublishedArtifact {
            local_path: None,
            commit_sha: Some("written".to_string()),
            remote_target: Some(format!("github://owner/repo/main/{}", report.relative_path)),
        })
    }

    fn target_identity(&self) -> Option<String> {
        Some("owner/repo:main".to_string())
    }

    fn receipt_target(&self, path: &str) -> Option<String> {
        Some(format!("github://owner/repo/main/{path}"))
    }

    /// The head is `settle-commit`.
    async fn head_commit(&self) -> Result<String, PublishError> {
        Ok("settle-commit".to_string())
    }

    /// A found path holds [`EARLIER_BLOB`]; every lookup is remembered.
    async fn remote_blob_at(
        &self,
        path: &str,
        _commit: &str,
    ) -> Result<Option<String>, PublishError> {
        Ok(self.answer(path)?.then(|| EARLIER_BLOB.to_string()))
    }

    /// R9 Q3: the Trees check of the receipt commit: a found path is a
    /// regular file holding [`EARLIER_BLOB`] (not counted as a lookup).
    async fn inspect_remote_path(
        &self,
        path: &str,
        commit: &str,
    ) -> Result<rss_ai_news_publish::RemotePathState, PublishError> {
        let entry = match self.found.iter().any(|name| path.contains(name)) {
            true => rss_ai_news_publish::RemoteEntry::File {
                blob_sha: EARLIER_BLOB.to_string(),
            },
            false => rss_ai_news_publish::RemoteEntry::Absent,
        };
        Ok(rss_ai_news_publish::RemotePathState {
            commit: commit.to_string(),
            entry,
            receipt_target: format!("github://owner/repo/main/{path}"),
        })
    }

    /// No history: only the head counts.
    async fn path_history(
        &self,
        _path: &str,
        _at_commit: &str,
        _since: Option<OffsetDateTime>,
        _limit: u32,
    ) -> Result<rss_ai_news_publish::PathHistory, PublishError> {
        Ok(rss_ai_news_publish::PathHistory::default())
    }
}

/// `(state, last_error_kind, remote_target, commit_sha)` of `id`.
async fn settled_row(
    pool: &SqlitePool,
    id: i64,
) -> (String, Option<String>, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT state, last_error_kind, remote_target, commit_sha FROM publish_records \
         WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn settle_events(pool: &SqlitePool) -> Vec<serde_json::Value> {
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT context_json FROM run_events WHERE event_kind = 'publish_settle' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    events
        .iter()
        .map(|event| serde_json::from_str(event).unwrap())
        .collect()
}

async fn snapshot_articles(pool: &SqlitePool, id: i64) -> Vec<i64> {
    sqlx::query_scalar(
        "SELECT article_id FROM publish_items WHERE publish_record_id = ? ORDER BY article_id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// B1: a failed-unknown record whose recorded write the destination holds is
/// settled before the selection: `published_remote` with the receipt, mark
/// and candidates cleared, its articles `published`.
#[tokio::test]
async fn settle_finds_a_recorded_write_and_publishes_the_record() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(
        &pool,
        id,
        Some("dest/ai.md"),
        Some(&format!("{EARLIER_BLOB},{OTHER_BLOB}")),
    )
    .await;
    let target = SettleTarget::new(vec!["dest/ai.md"], vec![]);

    let frozen = flow_for(&pool, target.clone(), None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;

    assert_eq!(
        frozen.status,
        rss_ai_news_runtime::PublishFreezeStatus::NothingToClaim
    );
    assert_eq!(
        settled_row(&pool, id).await,
        (
            "published_remote".to_string(),
            None,
            Some("github://owner/repo/main/dest/ai.md".to_string()),
            Some("settle-commit".to_string())
        )
    );
    assert_eq!(recorded_write(&pool, id).await, (None, None));
    assert!(
        article_states(&pool, id)
            .await
            .iter()
            .all(|state| state == "published")
    );
    assert_eq!(target.lookups(), vec!["dest/ai.md".to_string()]);
    let events = settle_events(&pool).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["outcome"], "found");
}

/// R8 D1: a recorded write the destination does not hold (not at the head,
/// not in the path's history) is not ruled absent by the settle: the record
/// stays failed-unknown with its recorded write, touched, its articles held
/// (the same run's freeze does not select them), and the event says
/// `operator_required`, naming `publish-audit`.
#[tokio::test]
async fn settle_leaves_a_write_it_does_not_find_to_the_operator() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, id, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
    let held = snapshot_articles(&pool, id).await;
    let next = pending_record(&pool, id).await;
    let target = SettleTarget::new(vec![], vec![]);

    let frozen = flow_for(&pool, target.clone(), None, 3, 30)
        .freeze_record(next, settle_freeze_opts())
        .await;

    assert_ne!(
        frozen.status,
        rss_ai_news_runtime::PublishFreezeStatus::Frozen,
        "its articles are the only candidates and stay held"
    );
    assert_eq!(target.lookups(), vec!["dest/ai.md".to_string()]);
    let (state, kind, _, _) = settled_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), kind.as_deref()),
        ("failed", Some(UNVERIFIED))
    );
    assert_eq!(
        recorded_write(&pool, id).await,
        (
            Some("dest/ai.md".to_string()),
            Some(EARLIER_BLOB.to_string())
        )
    );
    let selected = snapshot_articles(&pool, next).await;
    assert!(held.iter().all(|article| !selected.contains(article)));
    let events = settle_events(&pool).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["outcome"], "operator_required");
    assert!(
        events[0]["reason"].as_str().is_some_and(
            |reason| reason.contains("publish-audit") && reason.contains("settle-commit")
        ),
        "{}",
        events[0]
    );
}

/// B1: a lookup error leaves the record as it is, touched; ten such records
/// cannot starve another one: the next run tries it first.
#[tokio::test]
async fn settle_error_touches_the_record_and_others_get_their_turn() {
    let (_dir, pool) = make_test_pool().await;
    let mut failing = Vec::new();
    for n in 0..10 {
        let id = seed_stored_local(&pool).await;
        make_failed_unknown(&pool, id, Some(&format!("bad/{n}.md")), Some(OTHER_BLOB)).await;
        failing.push(id);
    }
    let good = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, good, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
    // The failing ones were tried longest ago, the good one after them.
    for (n, id) in failing.iter().enumerate() {
        sqlx::query("UPDATE publish_records SET updated_at = ? WHERE id = ?")
            .bind(OffsetDateTime::from_unix_timestamp(1_000_000 + n as i64).unwrap())
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE publish_records SET updated_at = ? WHERE id = ?")
        .bind(OffsetDateTime::from_unix_timestamp(2_000_000).unwrap())
        .bind(good)
        .execute(&pool)
        .await
        .unwrap();
    let target = SettleTarget::new(vec![], vec!["bad/"]);
    let flow = flow_for(&pool, target.clone(), None, 3, 30);

    flow.freeze(settle_freeze_opts()).await;
    for id in &failing {
        let (state, kind, _, _) = settled_row(&pool, *id).await;
        assert_eq!(
            (state.as_str(), kind.as_deref()),
            ("failed", Some(UNVERIFIED))
        );
        assert!(recorded_write(&pool, *id).await.0.is_some(), "unchanged");
        let touched: OffsetDateTime =
            sqlx::query_scalar("SELECT updated_at FROM publish_records WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(touched.unix_timestamp() > 2_000_000, "touched");
    }
    assert_eq!(
        settled_row(&pool, good).await.1.as_deref(),
        Some(UNVERIFIED),
        "not reached"
    );
    assert_eq!(
        settle_events(&pool)
            .await
            .iter()
            .filter(|event| event["outcome"] == "unsettled")
            .count(),
        10
    );

    flow.freeze(settle_freeze_opts()).await;
    assert_eq!(
        settled_row(&pool, good).await.1.as_deref(),
        Some(UNVERIFIED),
        "R8 D1: never ruled absent by the settle"
    );
    let good_events = settle_events(&pool)
        .await
        .into_iter()
        .filter(|event| event["recorded_path"] == "dest/ai.md")
        .map(|event| event["outcome"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(good_events, vec!["operator_required"], "its turn came");
}

/// B1: a failed-unknown record initialised for another destination is not
/// settled by this target (it keeps its articles until an operator decides):
/// nothing is looked up or written for it, and the event says it was skipped
/// and why.
#[tokio::test]
async fn settle_skips_a_record_of_another_target_identity() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, id, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
    sqlx::query("UPDATE publish_records SET remote_target = 'other/repo:main' WHERE id = ?")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let before: String = sqlx::query_scalar("SELECT updated_at FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let target = SettleTarget::new(vec!["dest/ai.md"], vec![]);

    flow_for(&pool, target.clone(), None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;

    assert_eq!(settled_row(&pool, id).await.1.as_deref(), Some(UNVERIFIED));
    let after: String = sqlx::query_scalar("SELECT updated_at FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(after, before, "not touched");
    assert!(target.lookups().is_empty());
    let events = settle_events(&pool).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["outcome"], "skipped");
    assert!(
        events[0]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("other/repo:main")),
        "{}",
        events[0]
    );
}

/// R7 N4: a failed-unknown record whose snapshot holds no article of this
/// run's selection window is outside the settle: not looked up, not
/// touched, not reported (it holds no article this freeze could select).
#[tokio::test]
async fn settle_leaves_records_before_the_window_alone() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, id, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
    age_snapshot(&pool, id, 10).await;
    let target = SettleTarget::new(vec!["dest/ai.md"], vec![]);

    flow_for(&pool, target.clone(), None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;

    assert!(target.lookups().is_empty());
    assert_eq!(settled_row(&pool, id).await.1.as_deref(), Some(UNVERIFIED));
    assert!(settle_events(&pool).await.is_empty());
}

/// `owner/repo:main`; its candidate lookups never return.
struct HangingLookups;

#[async_trait]
impl PublishTarget for HangingLookups {
    fn batch_is_atomic(&self) -> bool {
        true
    }

    async fn publish(&self, _report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        std::future::pending().await
    }

    fn target_identity(&self) -> Option<String> {
        Some("owner/repo:main".to_string())
    }

    async fn find_remote_blobs(
        &self,
        _path: &str,
        _candidates: &[String],
    ) -> Result<Option<(PublishedArtifact, String)>, PublishError> {
        std::future::pending().await
    }

    async fn head_commit(&self) -> Result<String, PublishError> {
        std::future::pending().await
    }
}

/// B1: the settle's lookups run within the remote budget of the publish
/// lease. A lookup that never returns is cut off (the record left unsettled,
/// touched), the records after it are skipped untouched, and the freeze goes
/// on.
#[tokio::test]
async fn settle_is_bounded_by_the_lease_budget() {
    let (_dir, pool) = make_test_pool().await;
    let first = seed_stored_local(&pool).await;
    let second = seed_stored_local(&pool).await;
    for (id, at) in [(first, 1_000_000), (second, 2_000_000)] {
        make_failed_unknown(&pool, id, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
        sqlx::query("UPDATE publish_records SET updated_at = ? WHERE id = ?")
            .bind(OffsetDateTime::from_unix_timestamp(at).unwrap())
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    let flow = flow_for(&pool, Arc::new(HangingLookups), None, 3, 1);

    let frozen = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        flow.freeze(settle_freeze_opts()),
    )
    .await
    .expect("the settle is bounded by the lease");

    assert_eq!(
        frozen.status,
        rss_ai_news_runtime::PublishFreezeStatus::NothingToClaim
    );
    let updated = |id: i64| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, OffsetDateTime>(
                "SELECT updated_at FROM publish_records WHERE id = ?",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .unix_timestamp()
        }
    };
    assert!(
        updated(first).await > 2_000_000,
        "the cut-off one is touched"
    );
    assert_eq!(updated(second).await, 2_000_000, "the skipped one is not");
    let events = settle_events(&pool).await;
    let outcomes = events
        .iter()
        .map(|event| event["outcome"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(outcomes, vec!["unsettled", "skipped"]);
}

/// R7 L2: a failed-unknown record without a recorded write (a legacy row
/// quarantined by migration 0011) is never settled automatically: nothing is
/// looked up, the record is not touched and keeps its articles, and the
/// event says `operator_required`, naming `publish-audit` and the path the
/// report would have under the current configuration.
#[tokio::test]
async fn settle_reports_a_legacy_record_as_operator_required() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, id, None, None).await;
    let before: String = sqlx::query_scalar("SELECT updated_at FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let held = snapshot_articles(&pool, id).await;
    let next = pending_record(&pool, id).await;
    let target = SettleTarget::new(vec!["reports/AI/"], vec![]);

    let frozen = flow_for(&pool, target.clone(), None, 3, 30)
        .freeze_record(next, settle_freeze_opts())
        .await;

    assert!(target.lookups().is_empty(), "{:?}", target.lookups());
    assert_eq!(settled_row(&pool, id).await.1.as_deref(), Some(UNVERIFIED));
    let after: String = sqlx::query_scalar("SELECT updated_at FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(after, before, "not touched");
    assert_ne!(
        frozen.status,
        rss_ai_news_runtime::PublishFreezeStatus::Frozen,
        "its articles are the only candidates and stay held"
    );
    let selected = snapshot_articles(&pool, next).await;
    assert!(held.iter().all(|article| !selected.contains(article)));
    let events = settle_events(&pool).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["outcome"], "operator_required");
    assert!(
        events[0]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("publish-audit")),
        "{}",
        events[0]
    );
    let compact = today().replace('-', "");
    assert_eq!(
        events[0]["current_path"],
        format!("AI/{}/{compact}.md", &compact[..4])
    );
}

/// R8 P10: every in-scope legacy record is reported, page after page (more
/// than one page of 50 here), up to 500 per settle; the rest are counted in
/// one more `operator_required` event.
#[tokio::test]
async fn settle_reports_every_legacy_record_and_counts_what_it_caps() {
    let (_dir, pool) = make_test_pool().await;
    let first = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, first, None, None).await;
    let copy = |range: std::ops::Range<i64>| {
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            for n in range {
                let id: i64 = sqlx::query_scalar(
                    "INSERT INTO publish_records (idempotency_key, category_key, report_date, \
                 target_timezone, render_version, selection_policy_version, state, remote_target, \
                 last_error_kind, local_stored_at) SELECT 'legacy-copy-' || ?, category_key, \
                 report_date, target_timezone, render_version, selection_policy_version, 'failed', \
                 remote_target, last_error_kind, local_stored_at FROM publish_records WHERE id = ? \
                 RETURNING id",
                )
                .bind(n)
                .bind(first)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
                sqlx::query(
                "INSERT INTO publish_items (publish_record_id, position, article_id, \
                 article_ai_result_id, frozen_title, frozen_summary, frozen_tags_json, frozen_score, \
                 frozen_canonical_link, frozen_source_display_name) SELECT ?, position, article_id, \
                 article_ai_result_id, frozen_title, frozen_summary, frozen_tags_json, frozen_score, \
                 frozen_canonical_link, frozen_source_display_name FROM publish_items \
                 WHERE publish_record_id = ?",
            )
            .bind(id)
            .bind(first)
            .execute(&mut *tx)
            .await
            .unwrap();
            }
            tx.commit().await.unwrap();
        }
    };
    copy(0..60).await;
    let target = SettleTarget::new(vec![], vec![]);

    flow_for(&pool, target.clone(), None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;

    let events = settle_events(&pool).await;
    assert_eq!(events.len(), 61, "every one of the 61, past the first page");
    assert!(
        events
            .iter()
            .all(|event| event["outcome"] == "operator_required")
    );
    assert!(target.lookups().is_empty());

    copy(60..520).await;
    sqlx::query("DELETE FROM run_events")
        .execute(&pool)
        .await
        .unwrap();
    flow_for(&pool, target, None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;
    let events = settle_events(&pool).await;
    assert_eq!(events.len(), 501, "500 reported, one count");
    let last = events.last().unwrap();
    assert_eq!(last["outcome"], "operator_required");
    assert_eq!(last["not_reported"], 21, "{last}");
}

/// R7 L2: when the current path of a legacy record cannot be rendered, the
/// `operator_required` event says why in its reason instead of silently
/// leaving the path out.
#[tokio::test]
async fn settle_reports_why_a_legacy_current_path_is_missing() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, id, None, None).await;
    sqlx::query("UPDATE publish_records SET report_date = 'not-a-date' WHERE id = ?")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let next = pending_record(&pool, id).await;
    let target = SettleTarget::new(vec!["reports/AI/"], vec![]);

    flow_for(&pool, target, None, 3, 30)
        .freeze_record(next, settle_freeze_opts())
        .await;

    let events = settle_events(&pool).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["outcome"], "operator_required");
    assert!(events[0]["current_path"].is_null(), "{}", events[0]);
    assert!(
        events[0]["reason"].as_str().is_some_and(
            |reason| reason.contains("publish-audit") && reason.contains("; current path: ")
        ),
        "{}",
        events[0]
    );
}

/// A blob no record wrote: a maintainer's edit of a landed report.
const EDITED_BLOB: &str = "e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0";

/// A GitHub destination over `server` (`owner/repo:main`, prefix `reports`)
/// whose head `h0` holds `head_blob` at `dest/ai.md` (`None`: nothing),
/// and whose commits touching that path (newest first, from `h0`) held the
/// blobs of `history` there (`None`: deleted), each a regular file: its
/// Contents and its git trees (R9 Q3: the receipt commit is checked there).
async fn history_github(
    server: &MockServer,
    head_blob: Option<&str>,
    history: &[(&str, Option<&str>)],
) -> Arc<dyn PublishTarget> {
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"object": {"sha": "h0"}})),
        )
        .mount(server)
        .await;
    let contents = |blob: Option<&str>| match blob {
        Some(blob) => ResponseTemplate::new(200).set_body_json(serde_json::json!({"sha": blob})),
        None => {
            ResponseTemplate::new(404).set_body_json(serde_json::json!({"message": "Not Found"}))
        }
    };
    for (commit, blob) in std::iter::once(("h0", head_blob)).chain(history.iter().copied()) {
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/contents/dest/ai.md"))
            .and(query_param("ref", commit))
            .respond_with(contents(blob))
            .mount(server)
            .await;
        let tree = |listing: serde_json::Value| {
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"tree": listing, "truncated": false}))
        };
        Mock::given(method("GET"))
            .and(path(format!("/repos/owner/repo/git/commits/{commit}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"tree": {"sha": format!("t-{commit}")}})),
            )
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/owner/repo/git/trees/t-{commit}")))
            .respond_with(tree(serde_json::json!([
                {"path": "dest", "mode": "040000", "type": "tree", "sha": format!("t-{commit}-dest")}
            ])))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/owner/repo/git/trees/t-{commit}-dest")))
            .respond_with(tree(match blob {
                Some(blob) => serde_json::json!([
                    {"path": "ai.md", "mode": "100644", "type": "blob", "sha": blob}
                ]),
                None => serde_json::json!([]),
            }))
            .mount(server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/commits"))
        .and(query_param("sha", "h0"))
        .and(query_param("path", "dest/ai.md"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Array(
            history
                .iter()
                .map(|(commit, _)| {
                    serde_json::json!({"sha": commit, "commit": {"message": "touch", "committer": {"date": null}}})
                })
                .collect(),
        )))
        .mount(server)
        .await;
    Arc::new(
        GitHubTarget::with_base_uri(
            GitHubTargetConfig {
                token: rss_ai_news_domain::SecretString::from("settle-history-token"),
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

/// R8 D1, the dry run's case: the last remote attempt's report landed, the
/// receipt was lost, then a maintainer fixed a typo in it. The head holds an
/// edited blob, none of the candidates; the path's history since the first
/// authorisation shows the landed one: found, with that commit's receipt,
/// the articles published — not released to be published again.
#[tokio::test]
async fn settle_finds_a_landed_report_that_was_edited_since() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, id, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
    let server = MockServer::start().await;
    let target = history_github(
        &server,
        Some(EDITED_BLOB),
        &[("c2", Some(EDITED_BLOB)), ("c1", Some(EARLIER_BLOB))],
    )
    .await;

    flow_for(&pool, target, None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;

    assert_eq!(
        settled_row(&pool, id).await,
        (
            "published_remote".to_string(),
            None,
            Some("github://owner/repo/main/dest/ai.md".to_string()),
            Some("c1".to_string())
        )
    );
    assert!(
        article_states(&pool, id)
            .await
            .iter()
            .all(|state| state == "published")
    );
    let events = settle_events(&pool).await;
    assert_eq!(events[0]["outcome"], "found");
    assert!(
        events[0]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("in commit c1")),
        "{}",
        events[0]
    );
}

/// R8 D1: a landed report that was deleted since is found the same way (the
/// head has nothing, a commit of the history held a candidate).
#[tokio::test]
async fn settle_finds_a_landed_report_that_was_deleted_since() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, id, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
    let server = MockServer::start().await;
    let target = history_github(&server, None, &[("c2", None), ("c1", Some(EARLIER_BLOB))]).await;

    flow_for(&pool, target, None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;

    assert_eq!(settled_row(&pool, id).await.3.as_deref(), Some("c1"));
    assert_eq!(settled_row(&pool, id).await.0, "published_remote");
}

/// R8 D1: more commits than the history limit touched the path and none of
/// those read held a candidate: the record is the operator's, held, and the
/// event says the history was cut.
#[tokio::test]
async fn settle_leaves_a_record_with_a_long_history_to_the_operator() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, id, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
    let server = MockServer::start().await;
    let names = (0..11).map(|n| format!("e{n}")).collect::<Vec<_>>();
    let history = names
        .iter()
        .map(|name| (name.as_str(), Some(EDITED_BLOB)))
        .collect::<Vec<_>>();
    let target = history_github(&server, Some(EDITED_BLOB), &history).await;

    flow_for(&pool, target, None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;

    assert_eq!(settled_row(&pool, id).await.1.as_deref(), Some(UNVERIFIED));
    let events = settle_events(&pool).await;
    assert_eq!(events[0]["outcome"], "operator_required");
    assert!(
        events[0]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("more than 10 commits")),
        "{}",
        events[0]
    );
    let read = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/repos/owner/repo/contents/dest/ai.md")
        .count();
    assert_eq!(read, 11, "the head and the 10 commits within the limit");
}

/// R8 P4: a marked stored_local record whose lease expired (an attempt that
/// died, or an old `--force` record no claim picks again) is settled
/// read-only: found → published with the receipt; not found → left as it is
/// for its remote stage or the operator (never released, never sent).
#[tokio::test]
async fn settle_advances_a_dead_stored_local_record_it_finds_and_leaves_the_rest() {
    let (_dir, pool) = make_test_pool().await;
    let found = seed_stored_local(&pool).await;
    let missing = seed_stored_local(&pool).await;
    for (id, path) in [(found, "dest/ai.md"), (missing, "lost/ai.md")] {
        sqlx::query(
            "UPDATE publish_records SET last_error_kind = ?, report_date = ?, \
             unverified_write_path = ?, unverified_write_blob_shas = ?, \
             unverified_write_authorized_at = ?, lease_owner = 'gone', lease_expires_at = ? \
             WHERE id = ?",
        )
        .bind(UNVERIFIED)
        .bind(today())
        .bind(path)
        .bind(EARLIER_BLOB)
        .bind(OffsetDateTime::now_utc() - time::Duration::hours(3))
        .bind(OffsetDateTime::now_utc() - time::Duration::hours(2))
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    }
    let target = SettleTarget::new(vec!["dest/ai.md"], vec![]);

    flow_for(&pool, target.clone(), None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;

    assert_eq!(
        settled_row(&pool, found).await,
        (
            "published_remote".to_string(),
            None,
            Some("github://owner/repo/main/dest/ai.md".to_string()),
            Some("settle-commit".to_string())
        )
    );
    assert!(
        article_states(&pool, found)
            .await
            .iter()
            .all(|state| state == "published")
    );
    let (state, kind, _, _) = settled_row(&pool, missing).await;
    assert_eq!(
        (state.as_str(), kind.as_deref()),
        ("stored_local", Some(UNVERIFIED))
    );
    assert!(
        article_states(&pool, missing)
            .await
            .iter()
            .all(|state| state == "ready_for_publish")
    );
    let outcomes = settle_events(&pool)
        .await
        .iter()
        .map(|event| {
            (
                event["recorded_path"].as_str().unwrap().to_string(),
                event["outcome"].as_str().unwrap().to_string(),
            )
        })
        .collect::<Vec<_>>();
    assert!(
        outcomes.contains(&("dest/ai.md".to_string(), "found".to_string())),
        "{outcomes:?}"
    );
    assert!(
        outcomes.contains(&("lost/ai.md".to_string(), "unsettled".to_string())),
        "{outcomes:?}"
    );
    // A live lease: its worker decides, the settle does not look.
    let live = seed_stored_local(&pool).await;
    sqlx::query(
        "UPDATE publish_records SET last_error_kind = ?, report_date = ?, \
         unverified_write_path = 'dest/ai.md', unverified_write_blob_shas = ?, \
         lease_owner = 'w', lease_expires_at = ? WHERE id = ?",
    )
    .bind(UNVERIFIED)
    .bind(today())
    .bind(EARLIER_BLOB)
    .bind(OffsetDateTime::now_utc() + time::Duration::minutes(5))
    .bind(live)
    .execute(&pool)
    .await
    .unwrap();
    let lookups = target.lookups().len();
    flow_for(&pool, target.clone(), None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;
    assert_eq!(settled_row(&pool, live).await.0, "stored_local");
    assert!(
        target.lookups()[lookups..]
            .iter()
            .all(|path| path == "lost/ai.md"),
        "{:?}",
        target.lookups()
    );
}

/// R7 S-b: a rate limit during the settle stops it for this run — the
/// records after it are not looked up — and the touched record waits for
/// the reset (`next_attempt_at`), so the next run does not ask again.
#[tokio::test]
async fn rate_limited_settle_stops_and_waits_for_the_reset() {
    let (_dir, pool) = make_test_pool().await;
    let first = seed_stored_local(&pool).await;
    let second = seed_stored_local(&pool).await;
    for (id, path, at) in [
        (first, "limited/ai.md", 1_000_000),
        (second, "dest/ai.md", 2_000_000),
    ] {
        make_failed_unknown(&pool, id, Some(path), Some(EARLIER_BLOB)).await;
        sqlx::query("UPDATE publish_records SET updated_at = ? WHERE id = ?")
            .bind(OffsetDateTime::from_unix_timestamp(at).unwrap())
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    let target = SettleTarget::rate_limited(vec!["limited/"]);
    let flow = flow_for(&pool, target.clone(), None, 3, 30);

    flow.freeze(settle_freeze_opts()).await;

    assert_eq!(target.lookups(), vec!["limited/ai.md".to_string()]);
    let wait: Option<OffsetDateTime> =
        sqlx::query_scalar("SELECT next_attempt_at FROM publish_records WHERE id = ?")
            .bind(first)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        wait.is_some_and(|wait| wait > OffsetDateTime::now_utc() + time::Duration::minutes(50)),
        "{wait:?}"
    );
    let outcomes = settle_events(&pool)
        .await
        .iter()
        .map(|event| event["outcome"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(outcomes, vec!["unsettled", "skipped"]);

    // The next run skips the waiting record and asks about the other one.
    flow_for(&pool, target.clone(), None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;
    assert_eq!(
        target.lookups(),
        vec!["limited/ai.md".to_string(), "dest/ai.md".to_string()]
    );
    assert_eq!(
        settled_row(&pool, first).await.1.as_deref(),
        Some(UNVERIFIED)
    );
}

/// R8 P9, the reviewers' case: within one top-level run (one flow), a rate
/// limit met by one category's settle stops the settle of that target in
/// every later category too; the next run asks again.
#[tokio::test]
async fn rate_limit_stops_the_settle_of_every_category_in_the_run() {
    let (_dir, pool) = make_test_pool().await;
    let limited = seed_stored_local(&pool).await;
    let other = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, limited, Some("limited/ai.md"), Some(EARLIER_BLOB)).await;
    make_failed_unknown(&pool, other, Some("dest/ml.md"), Some(EARLIER_BLOB)).await;
    sqlx::query("UPDATE publish_records SET category_key = 'ml' WHERE id = ?")
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    let ml = || rss_ai_news_runtime::PublishFreezeOptions {
        category_key: "ml".to_string(),
        ..settle_freeze_opts()
    };
    let target = SettleTarget {
        found: vec!["dest/"],
        failing: Vec::new(),
        rate_limited: vec!["limited/"],
        lookups: Mutex::new(Vec::new()),
    };
    let target = Arc::new(target);
    let flow = flow_for(&pool, target.clone(), None, 3, 30);

    flow.freeze(settle_freeze_opts()).await;
    flow.freeze(ml()).await;

    assert_eq!(target.lookups(), vec!["limited/ai.md".to_string()]);
    let events = settle_events(&pool).await;
    let last = events.last().unwrap();
    assert_eq!(
        (last["category"].as_str(), last["outcome"].as_str()),
        (Some("ml"), Some("skipped"))
    );
    assert!(
        last["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("rate limited until")),
        "{last}"
    );
    assert_eq!(
        settled_row(&pool, other).await.1.as_deref(),
        Some(UNVERIFIED)
    );

    flow_for(&pool, target.clone(), None, 3, 30)
        .freeze(ml())
        .await;
    assert_eq!(
        settled_row(&pool, other).await.0,
        "published_remote",
        "the next run"
    );
}

/// R7 N4, the reviewer's case: `publish --date` ten days back froze today's
/// article into an old report date; the settle covers the record because its
/// article is in today's selection window, whatever its report date.
#[tokio::test]
async fn settle_covers_an_old_report_date_holding_a_new_article() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, id, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
    let old_date = (OffsetDateTime::now_utc() - time::Duration::days(10)).date();
    sqlx::query("UPDATE publish_records SET report_date = ? WHERE id = ?")
        .bind(format!(
            "{:04}-{:02}-{:02}",
            old_date.year(),
            u8::from(old_date.month()),
            old_date.day()
        ))
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let target = SettleTarget::new(vec!["dest/ai.md"], vec![]);

    flow_for(&pool, target.clone(), None, 3, 30)
        .freeze(settle_freeze_opts())
        .await;

    assert_eq!(target.lookups(), vec!["dest/ai.md".to_string()]);
    assert_eq!(settled_row(&pool, id).await.0, "published_remote");
}

/// B1: a local-only run (no remote target) settles nothing.
#[tokio::test]
async fn local_only_run_settles_nothing() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, id, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
    let mut app = app_config(RetentionPolicy::Always, 1);
    app.retry.publish_max_attempts = 3;
    let flow = PublishFlow::new(Arc::new(publish_deps(
        pool.clone(),
        Arc::new(app),
        Arc::new(LocalFsTarget::new(std::env::temp_dir())),
        None,
    )));

    flow.freeze(settle_freeze_opts()).await;

    assert_eq!(settled_row(&pool, id).await.1.as_deref(), Some(UNVERIFIED));
    assert!(settle_events(&pool).await.is_empty());
}

/// B1: a settle that fails (here the candidates cannot be listed) never
/// fails the category's publish: the event says so and the freeze goes on.
#[tokio::test]
async fn settle_failure_does_not_block_the_freeze() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, id, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
    let next = pending_record(&pool, id).await;
    // A fresh article for today's snapshot.
    common::seed_ai_succeeded_article(
        &pool,
        "ai",
        "settle-fresh",
        "Fresh",
        "body",
        "summary",
        90,
        1,
    )
    .await;
    let repo = UnrecordedReceipts::failing_settle_list(&pool);

    let frozen = flow_for(
        &pool,
        SettleTarget::new(vec!["dest/ai.md"], vec![]),
        Some(repo),
        3,
        30,
    )
    .freeze_record(next, settle_freeze_opts())
    .await;

    assert_eq!(
        frozen.status,
        rss_ai_news_runtime::PublishFreezeStatus::Frozen
    );
    assert_eq!(settled_row(&pool, id).await.1.as_deref(), Some(UNVERIFIED));
    let events = settle_events(&pool).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["outcome"], "unsettled");
}

// === stage 4: batch atomicity, unreadable refusal body ===

/// R6: a target that lands each report on its own (no atomic batch). The
/// first `publish` succeeds, every later one is refused with a 409.
#[derive(Default)]
struct MemberByMember {
    written: Mutex<Vec<String>>,
    batches: AtomicUsize,
}

#[async_trait]
impl PublishTarget for MemberByMember {
    async fn publish(&self, report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        let mut written = self.written.lock().unwrap();
        written.push(report.category_key.clone());
        if written.len() > 1 {
            return Err(PublishError::api(409, "Conflict"));
        }
        Ok(ScriptedTarget::artifact(report, "member-commit"))
    }

    fn remote_blob(&self, report: &RenderedReport) -> Option<RemoteBlob> {
        Some(RemoteBlob {
            path: format!("dest/{}.md", report.category_key),
            blob_sha: MEMBER_BLOB.to_string(),
        })
    }

    fn receipt_target(&self, path: &str) -> Option<String> {
        Some(format!("github://owner/repo/main/{path}"))
    }

    async fn publish_many(
        &self,
        reports: &[RenderedReport],
    ) -> Result<PublishedBatchArtifact, PublishError> {
        self.batches.fetch_add(1, Ordering::SeqCst);
        Ok(PublishedBatchArtifact {
            commit_sha: Some("batch-commit".to_string()),
            artifacts: reports
                .iter()
                .map(|report| ScriptedTarget::artifact(report, "batch-commit"))
                .collect(),
        })
    }
}

/// R6: a batch for a target that cannot land it atomically is published
/// member by member on the single-report path. The first member lands and
/// advances; the second's PUT is refused (409), so — the single path's rule —
/// its blob is removed again; a member not in `stored_local` is reported
/// under its own id. There is no batch commit.
#[tokio::test]
async fn non_atomic_target_publishes_a_batch_member_by_member() {
    let (_dir, pool) = make_test_pool().await;
    let first = seed_stored_local(&pool).await;
    let second = seed_stored_local(&pool).await;
    set_category(&pool, first, "firstcat").await;
    set_category(&pool, second, "secondcat").await;
    let unclaimable = seed_rendered_publish_record(&pool, None, fixed_time()).await;
    let target = Arc::new(MemberByMember::default());

    let outcome = flow_for(&pool, target.clone(), None, 3, 30)
        .publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![
                batch_item(first, "First"),
                batch_item(second, "Second"),
                batch_item(unclaimable, "Rendered"),
            ],
        })
        .await;

    assert_eq!(outcome.commit_sha, None, "no batch commit");
    assert_eq!(target.batches.load(Ordering::SeqCst), 0, "no batch write");
    assert_eq!(
        *target.written.lock().unwrap(),
        vec!["firstcat".to_string(), "secondcat".to_string()]
    );
    let ids = outcome
        .items
        .iter()
        .map(|item| item.publish_record_id)
        .collect::<Vec<_>>();
    assert_eq!(ids, vec![first, second, unclaimable]);
    assert_eq!(outcome.items[2].status, PublishRemoteStatus::NothingToClaim);
    assert_eq!(
        outcome.items[0].status,
        PublishRemoteStatus::PublishedRemote
    );
    assert_eq!(
        outcome.items[0].commit_sha.as_deref(),
        Some("member-commit")
    );
    assert!(
        failed_with(&outcome.items[1].status, "github_api_error"),
        "{:?}",
        outcome.items[1].status
    );
    let (state, _, _, kind, _) = record_row(&pool, first).await;
    assert_eq!((state.as_str(), kind), ("published_remote", None));
    let (state, _, stage, kind, _) = record_row(&pool, second).await;
    assert_eq!(
        (state.as_str(), stage, kind.as_deref()),
        ("stored_local", 1, Some("github_api_error")),
        "charged, the real kind"
    );
    assert_eq!(recorded_write(&pool, second).await, (None, None), "removed");
}

/// A raw HTTP/1.1 server for an answer wiremock cannot give: every GET is
/// a 404, every PUT gets `status` with its body cut off (Content-Length
/// promises more than is sent before the connection closes). One request
/// per connection. Returns the base URI and the PUT count.
async fn short_body_server(status: &'static str) -> (String, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let puts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&puts);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&head).into_owned();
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
            let response = if text.starts_with("PUT ") {
                counter.fetch_add(1, Ordering::SeqCst);
                format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                     content-length: 200\r\nconnection: close\r\n\r\n{{\"message\":"
                )
            } else {
                let body = r#"{"message":"Not Found"}"#;
                format!(
                    "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });
    (uri, puts)
}

/// R6: the PUT's 409 arrived but its body broke off. The refusal keeps its
/// status instead of reading as a 503 that may have landed, so the single
/// path removes its own blob: the real kind, no candidates, no HEAD check.
#[tokio::test]
async fn refused_put_with_an_unreadable_body_removes_its_own_blob() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let (uri, puts) = short_body_server("409 Conflict").await;

    let outcome = flow_for(&pool, Recording::new(&uri), None, 3, 30)
        .publish_remote_record(id, remote_opts())
        .await;

    assert!(
        failed_with(&outcome.status, "github_api_error"),
        "{:?}",
        outcome.status
    );
    assert_eq!(puts.load(Ordering::SeqCst), 1);
    let (state, _, stage, kind, _) = record_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), stage, kind.as_deref()),
        ("stored_local", 1, Some("github_api_error")),
        "charged, the real kind"
    );
    assert_eq!(recorded_write(&pool, id).await, (None, None), "removed");
}

// === R7: same-path holder in a batch, two authorisations, a hanging error
// body, a pre-upgrade snapshot ===

/// R7 S-c: two members of one batch aimed at one path, the higher id
/// already holding candidates there (its earlier write unsettled at that
/// path). It keeps the path; the lower id is released as held by it —
/// otherwise the authorisation would hold the lower one by the holder on
/// every run while the holder itself never got its turn.
#[tokio::test]
async fn batch_member_already_holding_the_path_keeps_it() {
    let (_dir, pool) = make_test_pool().await;
    let lower = seed_stored_local(&pool).await;
    let holder = seed_stored_local(&pool).await;
    set_category(&pool, lower, "samecat").await;
    set_category(&pool, holder, "SameCat").await;
    record_unverified_write(&pool, holder, "dest/SameCat.md", EARLIER_BLOB).await;
    let target = Arc::new(ScriptedTarget {
        landed: vec![],
        failing: vec![],
        written: AtomicUsize::new(0),
        batches: AtomicUsize::new(0),
    });

    let outcome = scripted_flow(pool.clone(), target.clone())
        .publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![batch_item(lower, "Lower"), batch_item(holder, "Holder")],
        })
        .await;

    assert_eq!(
        outcome
            .items
            .iter()
            .map(|item| item.publish_record_id)
            .collect::<Vec<_>>()
            .len(),
        2
    );
    let status = |id: i64| {
        outcome
            .items
            .iter()
            .find(|item| item.publish_record_id == id)
            .unwrap()
            .status
            .clone()
    };
    assert_eq!(status(holder), PublishRemoteStatus::PublishedRemote);
    assert!(
        failed_with(&status(lower), "remote_path_conflict"),
        "{:?}",
        status(lower)
    );
    assert_eq!(target.batches.load(Ordering::SeqCst), 1);
    assert_eq!(recorded_write(&pool, lower).await, (None, None));
}

/// R7 S-d: a target that asks the guard twice for one report (two
/// requests) and then reports a refusal. The first request may have landed,
/// so its blob is not removed: the candidate stays and so does the mark.
struct AsksTwice;

#[async_trait]
impl PublishTarget for AsksTwice {
    async fn publish(&self, _report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        unreachable!("only the guarded write is used")
    }

    async fn publish_guarded(
        &self,
        _report: &RenderedReport,
        guard: &dyn WriteGuard,
    ) -> Result<PublishedArtifact, PublishError> {
        guard.confirm().await?;
        guard.confirm().await?;
        Err(PublishError::api(409, "Conflict"))
    }

    fn remote_blob(&self, report: &RenderedReport) -> Option<RemoteBlob> {
        Some(RemoteBlob {
            path: format!("dest/{}.md", report.category_key),
            blob_sha: SCRIPTED_BLOB.to_string(),
        })
    }
}

#[tokio::test]
async fn a_refusal_after_two_authorisations_keeps_the_blob() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;

    let outcome = flow_for(&pool, Arc::new(AsksTwice), None, 3, 30)
        .publish_remote_record(id, remote_opts())
        .await;

    assert!(
        failed_with(&outcome.status, "github_api_error"),
        "{:?}",
        outcome.status
    );
    let (_, _, _, kind, _) = record_row(&pool, id).await;
    assert_eq!(kind.as_deref(), Some(UNVERIFIED));
    assert_eq!(
        recorded_write(&pool, id).await,
        (
            Some("dest/ai.md".to_string()),
            Some(SCRIPTED_BLOB.to_string())
        )
    );
}

/// A raw HTTP/1.1 server whose GETs are 404s and whose PUT answers `status`
/// with `headers`, then never finishes the body (it holds the connection
/// open). Returns the base URI and the PUT count.
async fn hanging_body_server(
    status: &'static str,
    headers: &'static str,
) -> (String, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let puts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&puts);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(byte[0]);
                }
                let text = String::from_utf8_lossy(&head).into_owned();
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
                    return;
                }
                if text.starts_with("PUT ") {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{headers}\
                         content-length: 200\r\n\r\n{{\"message\":"
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                } else {
                    let body = r#"{"message":"Not Found"}"#;
                    let response = format!(
                        "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.shutdown().await.unwrap();
                }
            });
        }
    });
    (uri, puts)
}

/// R7 S-a, the reviewer's case: the PUT's 409 status and headers arrive but
/// the body never finishes. The status is classified within the error-body
/// budget, which ends before the stage deadline drops the call: a definite
/// refusal, so the single path removes its blob (no HEAD check, the real
/// kind).
#[tokio::test]
async fn refused_put_with_a_hanging_body_is_still_a_refusal() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let (uri, puts) = hanging_body_server("409 Conflict", "").await;
    let started = std::time::Instant::now();

    // A 6 s lease: the stage deadline (4.8 s) is nearer than the 5 s body
    // budget, so the budget ends just before the deadline instead.
    let outcome = flow_for(&pool, Recording::new(&uri), None, 3, 6)
        .publish_remote_record(id, remote_opts())
        .await;

    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert!(
        failed_with(&outcome.status, "github_api_error"),
        "{:?}",
        outcome.status
    );
    assert_eq!(puts.load(Ordering::SeqCst), 1);
    let (state, _, stage, kind, _) = record_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), stage, kind.as_deref()),
        ("stored_local", 1, Some("github_api_error"))
    );
    assert_eq!(recorded_write(&pool, id).await, (None, None), "removed");
}

/// R7 S-a: a 429 whose body hangs keeps its rate limit — read from the
/// headers before the body — so the stage persists GitHub's wait and does
/// not charge the attempt.
#[tokio::test]
async fn rate_limit_with_a_hanging_body_keeps_its_wait() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_stored_local(&pool).await;
    let (uri, _) = hanging_body_server("429 Too Many Requests", "retry-after: 600\r\n").await;

    let outcome = flow_for(&pool, Recording::new(&uri), None, 3, 30)
        .publish_remote_record(id, remote_opts())
        .await;

    assert!(
        failed_with(&outcome.status, "github_rate_limit"),
        "{:?}",
        outcome.status
    );
    let (state, attempts, stage, _, _) = record_row(&pool, id).await;
    assert_eq!(
        (state.as_str(), attempts, stage),
        ("stored_local", 0, 0),
        "refunded"
    );
    let wait: Option<OffsetDateTime> =
        sqlx::query_scalar("SELECT next_attempt_at FROM publish_records WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        wait.is_some_and(|wait| wait > OffsetDateTime::now_utc() + time::Duration::minutes(9)),
        "{wait:?}"
    );
}

/// R7 L4 / DR2 #4 in the runtime: a snapshot frozen before the upgrade
/// shares an article with a record the upgrade quarantined. Before it
/// sends, the stage ownership check holds it — no request, the claim
/// refunded (uncharged), the event naming the owner — until the owner is
/// settled; once the owner is ruled absent it is sent.
#[tokio::test]
async fn snapshot_sharing_an_article_with_a_quarantined_record_waits() {
    let (_dir, pool) = make_test_pool().await;
    let frozen = seed_stored_local(&pool).await;
    let quarantined = seed_stored_local(&pool).await;
    let shared: i64 = sqlx::query_scalar(
        "SELECT article_id FROM publish_items WHERE publish_record_id = ? LIMIT 1",
    )
    .bind(frozen)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO publish_items (publish_record_id, position, article_id, frozen_title, \
         frozen_summary, frozen_tags_json, frozen_canonical_link, frozen_source_display_name) \
         VALUES (?, 2, ?, 't', 's', '[]', 'https://example.com', 'src')",
    )
    .bind(quarantined)
    .bind(shared)
    .execute(&pool)
    .await
    .unwrap();
    make_failed_unknown(&pool, quarantined, None, None).await;
    let target = Arc::new(ScriptedTarget {
        landed: vec![],
        failing: vec![],
        written: AtomicUsize::new(0),
        batches: AtomicUsize::new(0),
    });
    let flow = flow_for(&pool, target.clone(), None, 3, 30);

    let held = flow.publish_remote_record(frozen, remote_opts()).await;

    assert_eq!(
        held.status,
        PublishRemoteStatus::ArticleConflict { article_id: shared }
    );
    assert_eq!(target.written.load(Ordering::SeqCst), 0, "nothing sent");
    let (state, attempts, stage, _, lease) = record_row(&pool, frozen).await;
    assert_eq!(
        (state.as_str(), attempts, stage, lease),
        ("stored_local", 0, 0, None),
        "refunded, the stage kept"
    );
    let event = last_publish_failed(&pool).await;
    assert!(
        event.to_string().contains(&quarantined.to_string()),
        "the event names the owner: {event}"
    );

    assert!(
        rss_ai_news_storage::PublishRecordRepo::new(pool.clone())
            .settle_absent(quarantined, None, OffsetDateTime::now_utc())
            .await
            .unwrap()
    );
    let sent = flow.publish_remote_record(frozen, remote_opts()).await;
    assert_eq!(sent.status, PublishRemoteStatus::PublishedRemote);
}

/// `owner/repo:main`; its settle lookups are rate limited for an hour, its
/// writes are counted.
struct RateLimitedSettleThenSend {
    writes: AtomicUsize,
}

#[async_trait]
impl PublishTarget for RateLimitedSettleThenSend {
    fn batch_is_atomic(&self) -> bool {
        true
    }

    async fn publish(&self, report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(PublishedArtifact {
            local_path: None,
            commit_sha: Some("sent".to_string()),
            remote_target: Some(format!("github://owner/repo/main/{}", report.relative_path)),
        })
    }

    async fn publish_many(
        &self,
        reports: &[RenderedReport],
    ) -> Result<PublishedBatchArtifact, PublishError> {
        let mut artifacts = Vec::new();
        for report in reports {
            artifacts.push(self.publish(report).await?);
        }
        Ok(PublishedBatchArtifact {
            artifacts,
            commit_sha: Some("sent".to_string()),
        })
    }

    fn target_identity(&self) -> Option<String> {
        Some("owner/repo:main".to_string())
    }

    fn remote_blob(&self, report: &RenderedReport) -> Option<RemoteBlob> {
        Some(RemoteBlob {
            path: format!("dest/{}.md", report.category_key),
            blob_sha: SCRIPTED_BLOB.to_string(),
        })
    }

    fn receipt_target(&self, path: &str) -> Option<String> {
        Some(format!("github://owner/repo/main/{path}"))
    }

    async fn head_commit(&self) -> Result<String, PublishError> {
        Err(PublishError::rate_limit(
            OffsetDateTime::now_utc() + time::Duration::hours(1),
        ))
    }
}

/// R9 Q11, both reports: the settle of this run met a rate limit of the
/// target; the run's final send stage leaves its records pending instead of
/// sending to the rate-limited target (nothing claimed, nothing sent).
#[tokio::test]
async fn the_send_stage_honours_the_settle_rate_limit_of_the_run() {
    let (_dir, pool) = make_test_pool().await;
    let unsettled = seed_stored_local(&pool).await;
    make_failed_unknown(&pool, unsettled, Some("dest/ai.md"), Some(EARLIER_BLOB)).await;
    let ready = seed_stored_local(&pool).await;
    // Another category: its own path, nothing holds it.
    sqlx::query("UPDATE publish_records SET category_key = 'ml' WHERE id = ?")
        .bind(ready)
        .execute(&pool)
        .await
        .unwrap();
    let target = Arc::new(RateLimitedSettleThenSend {
        writes: AtomicUsize::new(0),
    });
    let flow = flow_for(&pool, target.clone(), None, 3, 30);
    flow.freeze(settle_freeze_opts()).await;

    let outcome = flow
        .publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![batch_item(ready, "Ready")],
        })
        .await;

    assert_eq!(target.writes.load(Ordering::SeqCst), 0, "nothing sent");
    assert_eq!(
        outcome
            .items
            .iter()
            .map(|item| item.publish_record_id)
            .collect::<Vec<_>>(),
        vec![ready]
    );
    let (state, attempts, _, _, lease) = record_row(&pool, ready).await;
    assert_eq!(
        (state.as_str(), attempts, lease),
        ("stored_local", 0, None),
        "left pending, not claimed"
    );

    // The single-record send stage likewise.
    let single = flow.publish_remote_record(ready, remote_opts()).await;
    assert!(
        matches!(&single.status, PublishRemoteStatus::Failed { error_kind } if error_kind == "github_rate_limit"),
        "{:?}",
        single.status
    );
    assert_eq!(target.writes.load(Ordering::SeqCst), 0, "nothing sent");
    let (state, attempts, _, _, lease) = record_row(&pool, ready).await;
    assert_eq!((state.as_str(), attempts, lease), ("stored_local", 0, None));
}
